//! Custom EQ presets: the slider record and the DSP coefficient record.
//!
//! Each of the four custom presets is stored in two NVKEY records:
//!
//! * `0xEF00 + slot`: the sliders, in Airoha's `PeqUiDataStru` layout (what apps read back);
//! * `0xE42C + slot`: biquad coefficients for each sample rate (what the DSP plays).
//!
//! Only the coefficients change the sound. Airoha computes them in a native library
//! (`NativePeq.generateCofe` / `changeRescaleCofe`); [`coefficients`] reproduces its output.
//! It matches, byte for byte, a custom preset read from a Maxwell (gains 3 5 7 4 -4 -2 3 0 5 0,
//! maxwell-peq `PROOF.md`), two records read by audezeforlinux, and eleven outputs of Audeze's
//! `AirohaPeqLibrary.dll` (maxwell-peq `tests/golden/compile.json`).

use crate::device::Maxwell;
use crate::error::{Error, Result};
use crate::hid::Transport;
use crate::race;
use crate::settings::{Preset, key};

pub const BAND_FREQS: [u32; 10] = [32, 64, 125, 250, 500, 1000, 2000, 4000, 8000, 16000];
pub const MAX_GAIN_DB: i8 = 12;
pub const UI_KEY_BASE: u16 = 0xEF00;
pub const COEF_KEY_BASE: u16 = 0xE42C;
pub const COEF_LEN: usize = 844;
pub const UI_LEN: usize = 5 + 10 * 18;

/// `AirohaPeqMgr.NVKEY_AUDIO_PATH` and `NVKEY_AUDIO_GROUP_BASE` on the AB158x family.
const NVKEY_AUDIO_PATH: u16 = 0xE401;

/// Q of every band in Audeze's app (`toEQIDParams`: `setQValue(2.0f)`), stored as f / bandwidth.
const Q: f64 = 2.0;
/// `PeqBandInfo` band types; Audeze uses peaking filters only (`setBandType(2)`).
const BAND_PEAKING: u8 = 2;

/// Sample-rate ids of `com.airoha.libpeq.constant.Rate` with their rates, in record order.
const RATES: [(u16, f64); 4] = [(1, 44100.0), (2, 48000.0), (5, 88200.0), (6, 96000.0)];
/// 16-bit words per rate block after its header: the stage count, 10 stages x 5 words x 2, the gain.
const BLOCK_WORDS: u16 = 0x67;
const STAGES: usize = 10;
const BLOCK_LEN: usize = 6 + STAGES * 20 + 4;
/// Pre-gain carried by stage 0 and undone by the output gain word.
const OUTPUT_GAIN: f64 = 1.19;
/// Fractional bits of b0, b1, b2, a1, a2.
const FRAC_BITS: [u32; 5] = [23, 22, 23, 22, 23];
const GAIN_FRAC_BITS: u32 = 18;
/// Above this cascade peak (12.04 dB) the native generator lowers the curve to it.
const PEAK_LIMIT: f64 = 4.0;
/// Largest output gain `changeRescaleCofe` allows (18.06 dB).
const GAIN_LIMIT: f64 = 8.0;

/// One of the four custom EQ slots, numbered 1..=4 like the app's "Preset 1".."Preset 4".
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Slot(u8);

impl Slot {
    pub const ALL: [Slot; 4] = [Slot(1), Slot(2), Slot(3), Slot(4)];

    pub fn new(number: u8) -> Result<Slot> {
        (1..=4)
            .contains(&number)
            .then_some(Slot(number))
            .ok_or_else(|| Error::InvalidInput(format!("custom EQ slots are 1..4, got {number}")))
    }

    pub fn number(self) -> u8 {
        self.0
    }

    pub fn ui_key(self) -> u16 {
        UI_KEY_BASE + u16::from(self.0 - 1)
    }

    pub fn coef_key(self) -> u16 {
        COEF_KEY_BASE + u16::from(self.0 - 1)
    }

    pub fn preset(self) -> Preset {
        Preset::custom(self)
    }
}

impl TryFrom<u8> for Slot {
    type Error = Error;
    fn try_from(n: u8) -> Result<Slot> {
        Slot::new(n)
    }
}

/// Ten slider positions in whole dB, -12..=12, for [`BAND_FREQS`]. Whole dB is the resolution of
/// Audeze's sliders (`AudezeBandsConverterKt`), and the native generator orders stages by the
/// integer part of the gain difference, so finer steps would not reproduce its output.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Gains([i8; 10]);

impl Gains {
    pub const FLAT: Gains = Gains([0; 10]);

    pub fn new(db: [i8; 10]) -> Result<Gains> {
        for (g, f) in db.iter().zip(BAND_FREQS) {
            if g.abs() > MAX_GAIN_DB {
                return Err(Error::InvalidInput(format!("{f} Hz: gain must be -12..12 dB, got {g}")));
            }
        }
        Ok(Gains(db))
    }

    /// From decimal dB values, which must be whole numbers.
    pub fn from_db(db: &[f64]) -> Result<Gains> {
        let db: [f64; 10] = db
            .try_into()
            .map_err(|_| Error::InvalidInput(format!("expected 10 gains (32 Hz .. 16 kHz), got {}", db.len())))?;
        let mut out = [0i8; 10];
        for ((o, g), f) in out.iter_mut().zip(db).zip(BAND_FREQS) {
            if !g.is_finite() || g.fract() != 0.0 || g.abs() > f64::from(MAX_GAIN_DB) {
                return Err(Error::InvalidInput(format!(
                    "{f} Hz: gain must be a whole number of dB, -12..12, got {g}"
                )));
            }
            *o = g as i8; // -0.0 becomes 0
        }
        Gains::new(out)
    }

    pub fn db(&self) -> [i8; 10] {
        self.0
    }
}

/// One band of a slider record (`PeqBandInfo`: 18 bytes). Values are stored x100.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Band {
    pub enabled: bool,
    pub kind: u8,
    pub freq_x100: i32,
    pub gain_x100: i32,
    pub bandwidth_x100: i32,
    pub q_x100: i32,
}

impl Band {
    pub fn freq_hz(&self) -> f64 {
        f64::from(self.freq_x100) / 100.0
    }

    pub fn gain_db(&self) -> f64 {
        f64::from(self.gain_x100) / 100.0
    }

    pub fn q(&self) -> f64 {
        f64::from(self.q_x100) / 100.0
    }
}

/// A slider record (`PeqUiDataStru`): a 5-byte header and 18 bytes per band.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiRecord {
    /// `mByteIsKeepRescale`; 1 in every record seen.
    pub keep_rescale: u8,
    /// `mBytesRescaleValue`; zero in every record seen.
    pub rescale: [u8; 4],
    pub bands: Vec<Band>,
}

impl UiRecord {
    /// The record Audeze's app writes for these slider positions.
    pub fn from_gains(gains: &Gains) -> Self {
        let bands = BAND_FREQS
            .iter()
            .zip(gains.0)
            .map(|(&f, g)| {
                let f = f as i32;
                Band {
                    enabled: true,
                    kind: BAND_PEAKING,
                    freq_x100: f * 100,
                    gain_x100: i32::from(g) * 100,
                    bandwidth_x100: f * 50, // f / Q
                    q_x100: 200,
                }
            })
            .collect();
        UiRecord { keep_rescale: 1, rescale: [0; 4], bands }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = vec![self.keep_rescale];
        out.extend_from_slice(&self.rescale);
        for b in &self.bands {
            out.push(u8::from(b.enabled));
            out.push(b.kind);
            for v in [b.freq_x100, b.gain_x100, b.bandwidth_x100, b.q_x100] {
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 5 || !(bytes.len() - 5).is_multiple_of(18) {
            return Err(Error::Protocol {
                what: "EQ slider record".into(),
                detail: format!("{} bytes is not 5 + 18 x bands", bytes.len()),
            });
        }
        let int = |c: &[u8]| i32::from_le_bytes([c[0], c[1], c[2], c[3]]);
        let bands = bytes[5..]
            .as_chunks::<18>()
            .0
            .iter()
            .map(|c| Band {
                enabled: c[0] == 1,
                kind: c[1],
                freq_x100: int(&c[2..6]),
                gain_x100: int(&c[6..10]),
                bandwidth_x100: int(&c[10..14]),
                q_x100: int(&c[14..18]),
            })
            .collect();
        Ok(UiRecord { keep_rescale: bytes[0], rescale: [bytes[1], bytes[2], bytes[3], bytes[4]], bands })
    }

    /// The slider positions, if this is a standard 10-band record in whole dB.
    pub fn gains(&self) -> Option<Gains> {
        if self.bands.len() != 10 {
            return None;
        }
        let mut g = [0i8; 10];
        for ((out, b), f) in g.iter_mut().zip(&self.bands).zip(BAND_FREQS) {
            if b.freq_x100 != f as i32 * 100 || b.kind != BAND_PEAKING || b.gain_x100 % 100 != 0 {
                return None;
            }
            *out = if b.enabled { i8::try_from(b.gain_x100 / 100).ok()? } else { 0 };
        }
        Gains::new(g).ok()
    }
}

/// RBJ peaking filter normalised to a0 = 1: (b0, b1, b2, a1, a2).
fn peaking(freq: f64, rate: f64, gain_db: f64, q: f64) -> [f64; 5] {
    let amp = 10f64.powf(gain_db / 40.0);
    let w = 2.0 * std::f64::consts::PI * freq / rate;
    let alpha = w.sin() / (2.0 * q);
    let a0 = 1.0 + alpha / amp;
    let c = -2.0 * w.cos() / a0;
    [(1.0 + alpha * amp) / a0, c, (1.0 - alpha * amp) / a0, c, (1.0 - alpha / amp) / a0]
}

/// |H| of a cascade of biquads at angular frequency `w`.
fn magnitude(stages: &[[f64; 5]], w: f64) -> f64 {
    let (c1, s1, c2, s2) = (w.cos(), -w.sin(), (2.0 * w).cos(), -(2.0 * w).sin());
    stages.iter().fold(1.0, |acc, [b0, b1, b2, a1, a2]| {
        let (nr, ni) = (b0 + b1 * c1 + b2 * c2, b1 * s1 + b2 * s2);
        let (dr, di) = (1.0 + a1 * c1 + a2 * c2, a1 * s1 + a2 * s2);
        acc * ((nr * nr + ni * ni) / (dr * dr + di * di)).sqrt()
    })
}

/// Peak |H| of the cascade between 10 Hz and Nyquist, sampled densely on a log scale.
fn cascade_peak(stages: &[[f64; 5]], rate: f64) -> f64 {
    const POINTS: usize = 2048;
    let (lo, hi) = (10f64.ln(), (rate / 2.0).ln());
    (0..=POINTS)
        .map(|i| {
            let f = (lo + (hi - lo) * i as f64 / POINTS as f64).exp();
            magnitude(stages, 2.0 * std::f64::consts::PI * f / rate)
        })
        .fold(0.0, f64::max)
}

/// The DSP's fixed-point word: a signed 24-bit value stored as two little-endian u16s, the top
/// 16 bits and then the low 8 bits shifted up (`ff 7f 00 ff` is 0x7FFFFF). Rounds half up
/// (`floor(x + 0.5)`) and saturates +1.0 to 0x7FFFFF, as the native code does.
fn push_word(out: &mut Vec<u8>, value: f64, frac_bits: u32) {
    let scaled = (value * f64::from(1u32 << frac_bits) + 0.5).floor() as i64;
    let word = (scaled.clamp(-(1 << 23), (1 << 23) - 1) as u32) & 0xFF_FFFF;
    out.extend_from_slice(&((word >> 8) as u16).to_le_bytes());
    out.extend_from_slice(&(((word & 0xFF) << 8) as u16).to_le_bytes());
}

fn word_value(bytes: &[u8], frac_bits: u32) -> f64 {
    let hi = u32::from(u16::from_le_bytes([bytes[0], bytes[1]]));
    let lo = u32::from(u16::from_le_bytes([bytes[2], bytes[3]]));
    let word = (hi << 8) | (lo >> 8);
    f64::from(((word << 8) as i32) >> 8) / f64::from(1u32 << frac_bits)
}

/// The 844-byte coefficient record for these slider positions.
pub fn coefficients(gains: &Gains) -> Vec<u8> {
    // Stages run from the highest gain to the lowest; equal gains keep frequency order.
    let mut order: Vec<usize> = (0..10).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(gains.0[i]));

    let mut out = Vec::with_capacity(COEF_LEN);
    out.extend_from_slice(&(RATES.len() as u16).to_le_bytes());
    out.extend_from_slice(&[0, 0]);
    for (rate_id, rate) in RATES {
        let stages: Vec<[f64; 5]> =
            order.iter().map(|&i| peaking(f64::from(BAND_FREQS[i]), rate, f64::from(gains.0[i]), Q)).collect();
        let peak = cascade_peak(&stages, rate);
        let headroom = if peak >= PEAK_LIMIT { peak / PEAK_LIMIT } else { 1.0 };

        out.extend_from_slice(&rate_id.to_le_bytes());
        out.extend_from_slice(&BLOCK_WORDS.to_le_bytes());
        out.extend_from_slice(&(STAGES as u16).to_le_bytes());
        let mut output_gain = OUTPUT_GAIN;
        for (i, [b0, b1, b2, a1, a2]) in stages.into_iter().enumerate() {
            // Every numerator is scaled so its largest coefficient fills the word range (up for
            // cuts, down for boosts) and the output gain makes up for it. Stage 0 also carries
            // the 1.19 pre-gain and any headroom reduction.
            let norm = b0.abs().max(b1.abs() / 2.0).max(b2.abs());
            let mut scale = 1.0 / norm;
            output_gain *= norm;
            if i == 0 {
                scale /= OUTPUT_GAIN * headroom;
            }
            for (v, bits) in [b0 * scale, b1 * scale, b2 * scale, a1, a2].into_iter().zip(FRAC_BITS) {
                push_word(&mut out, v, bits);
            }
        }
        push_word(&mut out, output_gain.min(GAIN_LIMIT), GAIN_FRAC_BITS);
    }
    debug_assert_eq!(out.len(), COEF_LEN);
    out
}

/// How far above +12 dB these sliders would peak (0 if they don't); the generator lowers the
/// curve by this much. This branch of the native code was read from its disassembly but has
/// not been checked against vendor output.
pub fn headroom_reduction_db(gains: &Gains) -> f64 {
    RATES
        .iter()
        .map(|&(_, rate)| {
            let stages: Vec<[f64; 5]> =
                (0..10).map(|i| peaking(f64::from(BAND_FREQS[i]), rate, f64::from(gains.0[i]), Q)).collect();
            20.0 * (cascade_peak(&stages, rate) / PEAK_LIMIT).log10()
        })
        .fold(0.0, f64::max)
}

/// A decoded coefficient record.
#[derive(Clone, Debug, PartialEq)]
pub struct CoefRecord {
    pub blocks: Vec<CoefBlock>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CoefBlock {
    pub rate_id: u16,
    /// (b0, b1, b2, a1, a2) per stage, as stored (numerators normalised).
    pub stages: Vec<[f64; 5]>,
    pub output_gain: f64,
    /// The block's bytes, header included.
    pub raw: Vec<u8>,
}

impl CoefRecord {
    /// Checks the layout every Maxwell record seen so far has, and that every filter is stable.
    pub fn decode(bytes: &[u8]) -> Result<CoefRecord> {
        let bad = |detail: String| Error::Protocol { what: "EQ coefficient record".into(), detail };
        if bytes.len() != COEF_LEN {
            return Err(bad(format!("{} bytes, expected {COEF_LEN}", bytes.len())));
        }
        let u16_at = |i: usize| u16::from_le_bytes([bytes[i], bytes[i + 1]]);
        if u16_at(0) != RATES.len() as u16 || u16_at(2) != 0 {
            return Err(bad(format!("header {}", race::hex(&bytes[..4]))));
        }
        let mut blocks = Vec::new();
        for b in 0..RATES.len() {
            let at = 4 + b * BLOCK_LEN;
            let (rate_id, words, count) = (u16_at(at), u16_at(at + 2), u16_at(at + 4));
            if !RATES.iter().any(|&(id, _)| id == rate_id) || blocks.iter().any(|x: &CoefBlock| x.rate_id == rate_id) {
                return Err(bad(format!("block {b}: unexpected rate id {rate_id}")));
            }
            if words != BLOCK_WORDS || count as usize != STAGES {
                return Err(bad(format!("block {b}: {words:#x} words, {count} stages")));
            }
            let mut stages = Vec::with_capacity(STAGES);
            for s in 0..STAGES {
                let base = at + 6 + s * 20;
                let mut c = [0.0; 5];
                for (k, (v, bits)) in c.iter_mut().zip(FRAC_BITS).enumerate() {
                    *v = word_value(&bytes[base + k * 4..], bits);
                }
                let [_, _, _, a1, a2] = c;
                // A biquad is stable when its poles are inside the unit circle.
                if !(a2.abs() < 1.0 && a1.abs() < 1.0 + a2) {
                    return Err(bad(format!("block {b} stage {s} is unstable (a1 {a1:.4}, a2 {a2:.4})")));
                }
                stages.push(c);
            }
            let output_gain = word_value(&bytes[at + 6 + STAGES * 20..], GAIN_FRAC_BITS);
            if !(0.0..=GAIN_LIMIT).contains(&output_gain) {
                return Err(bad(format!("block {b}: output gain {output_gain:.3}")));
            }
            blocks.push(CoefBlock { rate_id, stages, output_gain, raw: bytes[at..at + BLOCK_LEN].to_vec() });
        }
        Ok(CoefRecord { blocks })
    }

    /// Rate ids whose blocks differ between two records. The Android app may store the blocks
    /// in any order (`genSaveCoefPayload` iterates a `HashMap`), so blocks are matched by id.
    pub fn differing_rates(&self, other: &CoefRecord) -> Vec<u16> {
        self.blocks
            .iter()
            .filter(|a| other.blocks.iter().find(|b| b.rate_id == a.rate_id).is_none_or(|b| b.raw != a.raw))
            .map(|a| a.rate_id)
            .collect()
    }
}

/// Both records of a custom slot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlotRecords {
    pub slot: Slot,
    pub ui: Vec<u8>,
    pub coef: Vec<u8>,
}

impl SlotRecords {
    pub fn from_gains(slot: Slot, gains: &Gains) -> SlotRecords {
        SlotRecords { slot, ui: UiRecord::from_gains(gains).encode(), coef: coefficients(gains) }
    }

    /// Decodes and checks both records; anything written to a headset must pass this.
    pub fn validate(&self) -> Result<(UiRecord, CoefRecord)> {
        let ui = UiRecord::decode(&self.ui)?;
        if self.ui.len() != UI_LEN {
            return Err(Error::Protocol {
                what: "EQ slider record".into(),
                detail: format!("{} bands, expected 10", ui.bands.len()),
            });
        }
        Ok((ui, CoefRecord::decode(&self.coef)?))
    }
}

/// Result of comparing a slot's coefficients with the ones its sliders produce.
#[derive(Clone, Debug, PartialEq)]
pub struct EqCheck {
    pub slot: Slot,
    /// `None` when the slider record is not a standard 10-band whole-dB record.
    pub gains: Option<Gains>,
    /// Rate ids whose stored blocks differ from the generated ones.
    pub differing_rates: Vec<u16>,
}

impl EqCheck {
    pub fn matches(&self) -> bool {
        self.gains.is_some() && self.differing_rates.is_empty()
    }
}

/// The audio path table (`0xE401`): `u16 count`, then `{ u16 path, u16 group table key }`.
fn audio_paths(bytes: &[u8]) -> Option<Vec<(u16, u16)>> {
    let count = u16::from_le_bytes([*bytes.first()?, *bytes.get(1)?]) as usize;
    let body = bytes.get(2..)?;
    if body.len() != count * 4 {
        return None;
    }
    Some(
        body.as_chunks::<4>()
            .0
            .iter()
            .map(|e| (u16::from_le_bytes([e[0], e[1]]), u16::from_le_bytes([e[2], e[3]])))
            .collect(),
    )
}

/// The group table (`0xE402` on the Maxwell): `u16 groups`, then per group `u16 entries` and
/// entries of `{ u16 index, u16 coefficient key }`. Group `n` belongs to preset `n + 1`. This is
/// the layout read from a Maxwell (4B19) and the one Airoha's SDK writes when it creates a group
/// (`PeqStageReadPeqSubset`: `01 00` `01 00 00 00` `<key>`). The bytes must parse exactly.
fn eq_groups(bytes: &[u8]) -> Option<Vec<Vec<(u16, u16)>>> {
    let u16_at = |i: usize| Some(u16::from_le_bytes([*bytes.get(i)?, *bytes.get(i + 1)?]));
    let groups = u16_at(0)? as usize;
    let mut at = 2;
    let mut out = Vec::with_capacity(groups);
    for _ in 0..groups {
        let entries = u16_at(at)? as usize;
        at += 2;
        let mut group = Vec::with_capacity(entries);
        for _ in 0..entries {
            group.push((u16_at(at)?, u16_at(at + 2)?));
            at += 4;
        }
        out.push(group);
    }
    (at == bytes.len()).then_some(out)
}

impl<T: Transport> Maxwell<T> {
    pub fn read_slot(&mut self, slot: Slot) -> Result<SlotRecords> {
        self.exclusive(|m| {
            Ok(SlotRecords { slot, ui: m.read_nvkey(slot.ui_key())?, coef: m.read_nvkey(slot.coef_key())? })
        })
    }

    pub fn eq_sliders(&mut self, slot: Slot) -> Result<UiRecord> {
        UiRecord::decode(&self.read_nvkey(slot.ui_key())?)
    }

    /// Compares a slot's stored coefficients with the ones its sliders produce.
    pub fn check_eq(&mut self, slot: Slot) -> Result<EqCheck> {
        let records = self.read_slot(slot)?;
        let gains = UiRecord::decode(&records.ui)?.gains();
        let stored = CoefRecord::decode(&records.coef)?;
        let differing_rates = match gains {
            Some(g) => CoefRecord::decode(&coefficients(&g))?.differing_rates(&stored),
            None => vec![],
        };
        Ok(EqCheck { slot, gains, differing_rates })
    }

    /// Checks, before any write, that the headset stores custom presets where this code
    /// expects: path 0 of the audio path table (`0xE401`) names a group table whose group for
    /// the slot's preset holds exactly the slot's coefficient key, and the slot's records decode
    /// as EQ records.
    pub fn verify_eq_layout(&mut self, slot: Slot) -> Result<()> {
        let unexpected = |what: String| Error::UnexpectedLayout(what);
        self.exclusive(|m| {
            let path = m.read_nvkey(NVKEY_AUDIO_PATH)?;
            // Path 0 is the one Airoha's SDK edits.
            let table_key = audio_paths(&path)
                .and_then(|paths| paths.into_iter().find(|&(p, _)| p == 0).map(|(_, key)| key))
                .ok_or_else(|| {
                    unexpected(format!("audio path table 0x{NVKEY_AUDIO_PATH:04X} is [{}]", race::hex(&path)))
                })?;
            let table = m.read_nvkey(table_key)?;
            let groups = eq_groups(&table)
                .ok_or_else(|| unexpected(format!("EQ group table 0x{table_key:04X} is [{}]", race::hex(&table))))?;
            let preset = slot.preset();
            let group = groups.get(usize::from(preset.index()) - 1);
            if group.is_none_or(|g| g.len() != 1 || g[0].1 != slot.coef_key()) {
                return Err(unexpected(format!(
                    "EQ group table 0x{table_key:04X} does not map {} to 0x{:04X} alone (it has {group:04X?})",
                    preset.label(),
                    slot.coef_key()
                )));
            }
            let current = m.read_slot(slot)?;
            current
                .validate()
                .map_err(|e| unexpected(format!("{} holds something else: {e}", slot.preset().label())))?;
            Ok(())
        })
    }

    /// Writes both records of a custom slot. `previous` must be what the slot holds now (read
    /// with [`Maxwell::read_slot`], typically saved as a backup); the write is refused if the
    /// slot changed since. The coefficients go first and are read back. If anything fails once
    /// writing has started, both records are put back, and a failure to do that is reported.
    pub fn write_slot(&mut self, new: &SlotRecords, previous: &SlotRecords) -> Result<()> {
        let slot = new.slot;
        new.validate()?;
        self.exclusive(|m| {
            m.verify_eq_layout(slot)?;
            if m.read_slot(slot)? != *previous {
                return Err(Error::InvalidInput(format!(
                    "{} changed since it was read; not writing",
                    slot.preset().label()
                )));
            }
            m.reclaim_nvkey(new.coef.len())?; // nothing written yet: a refusal changes nothing
            if let Err(cause) = m.write_records(new) {
                if let Err(cleanup) = m.write_records(previous) {
                    return Err(Error::CleanupFailed { cause: Box::new(cause), cleanup: Box::new(cleanup) });
                }
                return Err(cause);
            }
            Ok(())
        })
    }

    fn write_records(&mut self, r: &SlotRecords) -> Result<()> {
        let slot = r.slot;
        for (key, data) in [(slot.coef_key(), &r.coef), (slot.ui_key(), &r.ui)] {
            if self.read_nvkey(key)? == *data {
                continue;
            }
            self.reclaim_nvkey(data.len())?;
            self.write_nvkey(key, data)?;
            if self.read_nvkey(key)? != *data {
                return Err(Error::Mismatch {
                    what: format!("NVKEY 0x{key:04X}"),
                    wanted: format!("{} bytes", data.len()),
                    got: "different bytes".into(),
                });
            }
        }
        Ok(())
    }

    /// Selects `preset`, switching to another one first if it is already active so the DSP
    /// reloads its coefficients. Voice prompts are muted meanwhile, as Audeze's app does when it
    /// saves EQ (`AirohaHeadsetEqualizerImpl.updateBand`), and restored even if switching fails.
    pub fn reload_preset(&mut self, preset: Preset) -> Result<()> {
        self.exclusive(|m| {
            let prompts = m.get_enum(key::VOICE_PROMPTS).ok().filter(|&v| v != 0);
            let mut result = match prompts {
                Some(_) => m.set_enum(key::VOICE_PROMPTS, 0),
                None => Ok(()),
            };
            if result.is_ok() {
                result = m.switch_to(preset);
            }
            // Restore even after a failed mute: a timed-out write may still have been applied.
            if let Some(level) = prompts
                && let Err(cleanup) = m.set_enum(key::VOICE_PROMPTS, level)
            {
                return Err(match result {
                    Ok(()) => cleanup,
                    Err(cause) => Error::CleanupFailed { cause: Box::new(cause), cleanup: Box::new(cleanup) },
                });
            }
            result
        })
    }

    fn switch_to(&mut self, preset: Preset) -> Result<()> {
        if self.get_enum(key::PRESET)? == preset.index() {
            let other = match preset.custom_slot() {
                Some(s) => Slot(s.number() % 4 + 1).preset(),
                None => Preset::new(preset.index() % 6 + 1).expect("1..=6"),
            };
            self.set_enum(key::PRESET, other.index())?;
        }
        self.set_enum(key::PRESET, preset.index())?;
        match self.get_enum(key::PRESET)? {
            n if n == preset.index() => Ok(()),
            n => Err(Error::Mismatch { what: "preset".into(), wanted: preset.to_string(), got: n.to_string() }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::race::parse_hex;
    use sha2::{Digest, Sha256};

    fn sha(bytes: &[u8]) -> String {
        race::hex_compact(&Sha256::digest(bytes))
    }

    fn g(db: [i8; 10]) -> Gains {
        Gains::new(db).unwrap()
    }

    // Records read from real headsets.
    #[test]
    fn matches_a_preset_saved_by_audezes_app() {
        // maxwell-peq PROOF.md: custom slot read from a Maxwell; Audeze's DLL regenerates it.
        let c = coefficients(&g([3, 5, 7, 4, -4, -2, 3, 0, 5, 0]));
        assert_eq!(sha(&c), "a6be633b31b7a5a04f4061ef2a93ca2609b1192bf47a09fc2e8917a7988a4194");
    }

    #[test]
    fn matches_a_boosted_preset_saved_by_audezes_windows_app() {
        // audezeforlinux issue #11: Maxwell 1 (3329:4B18).
        let c = coefficients(&g([5, 3, 1, 2, 6, 2, 1, 3, 6, 7]));
        assert_eq!(sha(&c), "4568df99c2814ee15279ca7dfc9dd75c12a2265479bd9eeda15c1fc30ba74cbc");
        // It peaks near +7.5 dB, so it says nothing about the headroom branch.
        assert_eq!(headroom_reduction_db(&g([5, 3, 1, 2, 6, 2, 1, 3, 6, 7])), 0.0);
    }

    #[test]
    fn matches_the_factory_flat_records() {
        // audezeforlinux: read from a Maxwell 2, and equal to the four flat slots of a Maxwell (4B19).
        assert_eq!(
            sha(&coefficients(&Gains::FLAT)),
            "60dad9fcf6c0ca7db5e2c9d7fbb6e40df7c7e5f4db522bf22146931873b31152"
        );
        assert_eq!(
            sha(&UiRecord::from_gains(&Gains::FLAT).encode()),
            "bdc2239c86156a1f1ccb1ccfbf84cced8e5ced23e0dc3140728656019f3c28b2"
        );
    }

    #[test]
    fn word_encoding() {
        let mut v = vec![];
        push_word(&mut v, 1.0, 23);
        assert_eq!(v, [0xff, 0x7f, 0x00, 0xff]);
        v.clear();
        push_word(&mut v, -1.0, 23);
        assert_eq!(v, [0x00, 0x80, 0x00, 0x00]);
        v.clear();
        push_word(&mut v, -1.0 / f64::from(1 << 23), 23);
        assert_eq!(v, [0xff, 0xff, 0x00, 0xff]);
        assert!((word_value(&v, 23) + 1.0 / f64::from(1 << 23)).abs() < 1e-12);
        v.clear();
        push_word(&mut v, 0.5 / f64::from(1 << 23), 23); // half rounds up
        assert_eq!(word_value(&v, 23), 1.0 / f64::from(1 << 23));
    }

    #[test]
    fn ui_record_matches_the_factory_layout() {
        let rec = UiRecord::from_gains(&Gains::FLAT).encode();
        assert_eq!(rec.len(), UI_LEN);
        assert_eq!(&rec[5..23], parse_hex("01 02 800c0000 00000000 40060000 c8000000").unwrap().as_slice());
        assert_eq!(UiRecord::decode(&rec).unwrap().gains(), Some(Gains::FLAT));
    }

    #[test]
    fn gains_are_whole_db() {
        assert!(Gains::from_db(&[0.0; 10]).is_ok());
        assert_eq!(Gains::from_db(&[-0.0; 10]).unwrap(), Gains::FLAT);
        let mut db = [0.0; 10];
        db[2] = 1.5;
        assert!(Gains::from_db(&db).is_err());
        db[2] = 13.0;
        assert!(Gains::from_db(&db).is_err());
        assert!(Gains::from_db(&[0.0; 9]).is_err());
        db[2] = f64::NAN;
        assert!(Gains::from_db(&db).is_err());
    }

    #[test]
    fn every_slider_position_encodes_a_stable_record() {
        for gains in
            [[12; 10], [-12; 10], [12, -12, 12, -12, 12, -12, 12, -12, 12, -12], [0, 0, 0, 0, 0, 0, 0, 0, 0, 12]]
        {
            let c = coefficients(&g(gains));
            let rec = CoefRecord::decode(&c).unwrap();
            assert_eq!(rec.blocks.len(), 4);
        }
    }

    #[test]
    fn strong_boosts_are_held_to_twelve_db() {
        let loud = g([10; 10]);
        assert!(headroom_reduction_db(&loud) > 0.5);
        let rec = CoefRecord::decode(&coefficients(&loud)).unwrap();
        // Rebuild the 48 kHz cascade from the stored words and check its peak.
        let b = rec.blocks.iter().find(|b| b.rate_id == 2).unwrap();
        let peak = cascade_peak(&b.stages, 48000.0) * b.output_gain;
        assert!((20.0 * peak.log10() - 12.04).abs() < 0.1, "{}", 20.0 * peak.log10());
    }

    #[test]
    fn blocks_are_compared_by_rate_id() {
        let a = coefficients(&g([3, 0, 0, 0, 0, 0, 0, 0, 0, 0]));
        let mut swapped = a.clone();
        // Swap the 44.1 and 48 kHz blocks, as the Android app might store them.
        let (x, y) = (4..4 + BLOCK_LEN, 4 + BLOCK_LEN..4 + 2 * BLOCK_LEN);
        let first = a[x.clone()].to_vec();
        swapped[x].copy_from_slice(&a[y.clone()]);
        swapped[y].copy_from_slice(&first);
        let (ra, rs) = (CoefRecord::decode(&a).unwrap(), CoefRecord::decode(&swapped).unwrap());
        assert!(ra.differing_rates(&rs).is_empty());
        let other = CoefRecord::decode(&coefficients(&g([4, 0, 0, 0, 0, 0, 0, 0, 0, 0]))).unwrap();
        assert_eq!(ra.differing_rates(&other), vec![1, 2, 5, 6]);
    }

    #[test]
    fn decode_rejects_damaged_records() {
        let good = coefficients(&Gains::FLAT);
        assert!(CoefRecord::decode(&good[..800]).is_err());
        let mut bad = good.clone();
        bad[4] = 9; // unknown rate id
        assert!(CoefRecord::decode(&bad).is_err());
        let mut unstable = good.clone();
        // a2 of stage 0 in block 0 := -1.0 (poles on the unit circle).
        let a2 = 4 + 6 + 16;
        unstable[a2..a2 + 4].copy_from_slice(&[0x00, 0x80, 0x00, 0x00]);
        assert!(CoefRecord::decode(&unstable).unwrap_err().to_string().contains("unstable"));
    }

    #[test]
    fn parses_the_real_tables() {
        use crate::testing::{REAL_E401, REAL_E402};
        let paths = audio_paths(&parse_hex(REAL_E401).unwrap()).unwrap();
        assert_eq!(paths, [(0, 0xE402), (1, 0xE402), (8, 0xE402)]);
        let groups = eq_groups(&parse_hex(REAL_E402).unwrap()).unwrap();
        assert_eq!(groups.len(), 10);
        assert_eq!(groups[0], [(0, 0xE410), (1, 0xE42A)]); // Audeze: base curve + per-source tuning
        for slot in Slot::ALL {
            assert_eq!(groups[usize::from(slot.preset().index()) - 1], [(0, slot.coef_key())]);
        }
        // What the SDK writes when it creates a group.
        assert_eq!(eq_groups(&parse_hex("01 00 01 00 00 00 2c e4").unwrap()).unwrap(), [vec![(0, 0xE42C)]]);
        // Anything that does not parse exactly is rejected.
        assert!(eq_groups(&parse_hex("01 00 01 00 00 00 2c").unwrap()).is_none());
        assert!(eq_groups(&parse_hex("01 00 01 00 00 00 2c e4 00").unwrap()).is_none());
        assert!(audio_paths(&parse_hex("02 00 00 00 02 e4").unwrap()).is_none());
    }
}

#[cfg(test)]
mod flow_tests {
    //! The save flow against a simulated headset.
    use super::*;
    use crate::testing::simulated;

    fn gains() -> Gains {
        Gains::new([3, 2, 0, -1, 0, 0, 1, 4, 6, -3]).unwrap()
    }

    #[test]
    fn saves_both_records_and_reloads_the_active_preset() {
        let (sim, mut m) = simulated();
        sim.lock().unwrap().enums.insert(key::PRESET, 8); // custom2 is active
        let slot = Slot::new(2).unwrap();
        let previous = m.read_slot(slot).unwrap();
        let new = SlotRecords::from_gains(slot, &gains());
        m.write_slot(&new, &previous).unwrap();
        m.reload_preset(slot.preset()).unwrap();

        let s = sim.lock().unwrap();
        assert_eq!(s.nvkeys[&slot.ui_key()], new.ui);
        assert_eq!(s.nvkeys[&slot.coef_key()], new.coef);
        // Switched away and back so the DSP reloads, prompts muted meanwhile, then restored.
        assert_eq!(s.preset_switches, [(9, 0), (8, 0)]);
        assert_eq!(s.enums[&key::VOICE_PROMPTS], 7);
        drop(s);
        assert!(m.check_eq(slot).unwrap().matches());
    }

    #[test]
    fn selects_directly_when_another_preset_is_active() {
        let (sim, mut m) = simulated();
        m.reload_preset(Slot::new(4).unwrap().preset()).unwrap();
        assert_eq!(sim.lock().unwrap().preset_switches, [(10, 0)]);
    }

    #[test]
    fn no_room_changes_nothing() {
        let (sim, mut m) = simulated();
        let slot = Slot::new(2).unwrap();
        let previous = m.read_slot(slot).unwrap();
        sim.lock().unwrap().reclaim_refused = true;
        let before = sim.lock().unwrap().nvkeys.clone();
        let err = m.write_slot(&SlotRecords::from_gains(slot, &gains()), &previous).unwrap_err();
        assert!(matches!(err, Error::NoRoom { .. }), "{err}");
        assert_eq!(sim.lock().unwrap().nvkeys, before, "nothing may be written");
        assert!(!sim.lock().unwrap().sent.iter().any(|(_, p)| p.id == crate::device::cmd::NVKEY_WRITE));
    }

    #[test]
    fn a_failed_slider_write_puts_both_records_back() {
        let (sim, mut m) = simulated();
        let slot = Slot::new(3).unwrap();
        let previous = m.read_slot(slot).unwrap();
        sim.lock().unwrap().refuse_nvkey_write = Some(slot.ui_key());
        let err = m.write_slot(&SlotRecords::from_gains(slot, &gains()), &previous).unwrap_err();
        assert!(matches!(err, Error::Refused { .. }), "{err}");
        assert_eq!(m.read_slot(slot).unwrap(), previous);
    }

    #[test]
    fn corrupted_coefficients_are_caught_and_undone() {
        let (sim, mut m) = simulated();
        let slot = Slot::new(1).unwrap();
        let previous = m.read_slot(slot).unwrap();
        sim.lock().unwrap().corrupt_next_nvkey_write = true;
        let err = m.write_slot(&SlotRecords::from_gains(slot, &gains()), &previous).unwrap_err();
        assert!(matches!(err, Error::Mismatch { .. }), "{err}");
        assert_eq!(m.read_slot(slot).unwrap(), previous);
    }

    #[test]
    fn a_failed_undo_is_reported() {
        let (sim, mut m) = simulated();
        let slot = Slot::new(1).unwrap();
        let previous = m.read_slot(slot).unwrap();
        // The coefficient write lands, the slider write is refused, and putting the old
        // coefficients back is refused too.
        sim.lock().unwrap().refuse_nvkey_write = Some(slot.ui_key());
        sim.lock().unwrap().refuse_nvkey_writes_after = Some(1);
        let err = m.write_slot(&SlotRecords::from_gains(slot, &gains()), &previous).unwrap_err();
        assert!(matches!(err, Error::CleanupFailed { .. }), "{err}");
        assert!(err.to_string().contains("undoing the change failed too"), "{err}");
    }

    #[test]
    fn a_slot_changed_since_the_backup_is_not_overwritten() {
        let (sim, mut m) = simulated();
        let slot = Slot::new(1).unwrap();
        let previous = m.read_slot(slot).unwrap();
        sim.lock().unwrap().nvkeys.insert(slot.ui_key(), UiRecord::from_gains(&gains()).encode());
        assert!(m.write_slot(&SlotRecords::from_gains(slot, &gains()), &previous).is_err());
    }

    #[test]
    fn unexpected_tables_block_writes() {
        let (sim, mut m) = simulated();
        let slot = Slot::new(2).unwrap();
        let previous = m.read_slot(slot).unwrap();
        sim.lock().unwrap().nvkeys.remove(&NVKEY_AUDIO_PATH);
        assert!(m.write_slot(&SlotRecords::from_gains(slot, &gains()), &previous).is_err());

        let (sim, mut m) = simulated();
        // A well-formed group table with a single group, so nothing for Preset 2.
        sim.lock().unwrap().nvkeys.insert(0xE402, vec![1, 0, 1, 0, 0, 0, 0x2C, 0xE4]);
        let err = m.write_slot(&SlotRecords::from_gains(slot, &gains()), &previous).unwrap_err();
        assert!(matches!(err, Error::UnexpectedLayout(_)), "{err}");
        assert_eq!(sim.lock().unwrap().nvkeys[&slot.coef_key()], previous.coef);
    }

    #[test]
    fn prompts_come_back_when_switching_fails() {
        let (sim, mut m) = simulated();
        sim.lock().unwrap().refuse_enum_write = Some(key::PRESET);
        assert!(m.reload_preset(Slot::new(1).unwrap().preset()).is_err());
        assert_eq!(sim.lock().unwrap().enums[&key::VOICE_PROMPTS], 7);
    }
}
