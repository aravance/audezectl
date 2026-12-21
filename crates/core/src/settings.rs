//! Typed headset settings on top of the raw enum / parameter commands.
//!
//! Encodings come from Audeze's Android app (`AirohaHeadsetControlsManagerImpl`,
//! `EarcupBalanceMapperImpl`, `SettingsFragment`) unless noted. The noise filter is not in the
//! Android app; it comes from Audeze's desktop app via HeadsetControl.

use std::fmt;
use std::str::FromStr;

use crate::device::Maxwell;
use crate::eq::Slot;
use crate::error::{Error, Result};
use crate::hid::{Generation, Transport};

/// `HOSTAUDIO_MMI` enum keys (commands 0x0900 / 0x0901).
pub mod key {
    pub const PRESET: u8 = 0x00;
    pub const VOICE_PROMPTS: u8 = 0x20;
    pub const MIC_MUTE: u8 = 0x22;
    pub const NOISE_FILTER: u8 = 0x24;
    pub const EARCUP_BALANCE: u8 = 0x25;
    pub const VOLUME_LIMITER: u8 = 0x28;
    pub const HEADSET_TYPE: u8 = 0x2B;
    pub const SIDETONE_LEVEL: u8 = 0x2C;
    pub const SIDETONE_MAX: u8 = 0x2D;
}

/// `MMI_COMMON_CONFIG` parameters (commands 0x2C82 / 0x2C83).
pub mod param {
    pub const AUTO_OFF: u8 = 0x01;
    pub const SIDETONE: u8 = 0x07;
    pub const CHAT_MIX: u8 = 0x0B;
}

pub const CHAT_MIX_MAX: u8 = 20;
/// The app's voice prompt slider (`fragment_settings.xml`: `max="15"`).
pub const VOICE_PROMPTS_MAX: u8 = 15;
pub const EARCUP_BALANCE_MAX: i8 = 6;
/// Sidetone level limit when the headset does not report one (HeadsetControl's default).
pub const SIDETONE_MAX_FALLBACK: u8 = 31;
/// Auto power-off choices offered by the app (`SettingsFragment.autoShutDownUIValues`), in minutes.
pub const AUTO_OFF_CHOICES: [u16; 10] = [5, 10, 15, 30, 45, 60, 90, 120, 240, 360];

/// Volume limiter ("in Europe"): the app writes 0x88 / 0x8E and reads 0x87 or 0x88 as on.
const LIMITER_ON: u8 = 0x88;
const LIMITER_OFF: u8 = 0x8E;
const LIMITER_ON_V2: u8 = 0x87;
const LIMITER_OFF_V2: u8 = 0x8D;

/// Sidetone on/off: 1 = on. Airoha's `MmiStageSetSidetoneState` writes `on ? 1 : 0`, and so
/// does Audeze's app once its two inversions cancel out (`getSideTone` reports "disabled", the
/// switch shows its negation). Confirmed by ear on a Maxwell (4B19, firmware v1.0.1.51).
const SIDETONE_OFF: u8 = 0;
const SIDETONE_ON: u8 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Setting {
    Preset,
    Sidetone,
    SidetoneLevel,
    ChatMix,
    MicMute,
    NoiseFilter,
    VolumeLimiter,
    VoicePrompts,
    EarcupBalance,
    AutoOff,
    HeadsetType,
}

impl Setting {
    pub const ALL: [Setting; 11] = [
        Setting::Preset,
        Setting::Sidetone,
        Setting::SidetoneLevel,
        Setting::ChatMix,
        Setting::MicMute,
        Setting::NoiseFilter,
        Setting::VolumeLimiter,
        Setting::VoicePrompts,
        Setting::EarcupBalance,
        Setting::AutoOff,
        Setting::HeadsetType,
    ];

    /// The kebab-case name used on the command line.
    pub fn name(self) -> &'static str {
        match self {
            Setting::Preset => "preset",
            Setting::Sidetone => "sidetone",
            Setting::SidetoneLevel => "sidetone-level",
            Setting::ChatMix => "chat-mix",
            Setting::MicMute => "mic-mute",
            Setting::NoiseFilter => "noise-filter",
            Setting::VolumeLimiter => "volume-limiter",
            Setting::VoicePrompts => "voice-prompts",
            Setting::EarcupBalance => "earcup-balance",
            Setting::AutoOff => "auto-off",
            Setting::HeadsetType => "headset-type",
        }
    }

    pub fn writable(self) -> bool {
        !matches!(self, Setting::MicMute | Setting::HeadsetType)
    }
}

impl fmt::Display for Setting {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl FromStr for Setting {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        let s = s.trim().to_ascii_lowercase().replace('_', "-");
        Setting::ALL
            .into_iter()
            .find(|x| x.name() == s)
            .ok_or_else(|| Error::InvalidInput(format!("unknown setting '{s}'")))
    }
}

/// An EQ preset, 1..=10: six built in, then the four custom slots.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Preset(u8);

const PRESET_NAMES: [&str; 6] = ["audeze", "treble-boost", "bass-boost", "immersive", "competition", "footsteps"];
const PRESET_LABELS: [&str; 6] = ["Audeze", "Treble Boost", "Bass Boost", "Immersive", "Competition", "Footsteps"];

impl Preset {
    pub const ALL: [Preset; 10] =
        [Preset(1), Preset(2), Preset(3), Preset(4), Preset(5), Preset(6), Preset(7), Preset(8), Preset(9), Preset(10)];
    const FIRST_CUSTOM: u8 = 7;

    pub fn new(index: u8) -> Option<Preset> {
        (1..=10).contains(&index).then_some(Preset(index))
    }

    pub fn index(self) -> u8 {
        self.0
    }

    pub fn custom(slot: Slot) -> Preset {
        Preset(Self::FIRST_CUSTOM - 1 + slot.number())
    }

    pub fn custom_slot(self) -> Option<Slot> {
        self.0.checked_sub(Self::FIRST_CUSTOM - 1).and_then(|n| Slot::new(n).ok())
    }

    /// Command-line name: `bass-boost`, `custom2`.
    pub fn name(self) -> String {
        match self.custom_slot() {
            Some(s) => format!("custom{}", s.number()),
            None => PRESET_NAMES[self.0 as usize - 1].to_string(),
        }
    }

    /// Display name, as Audeze's app shows it: `Bass Boost`, `Preset 2`.
    pub fn label(self) -> String {
        match self.custom_slot() {
            Some(s) => format!("Preset {}", s.number()),
            None => PRESET_LABELS[self.0 as usize - 1].to_string(),
        }
    }
}

impl fmt::Display for Preset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.name(), self.0)
    }
}

impl FromStr for Preset {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        let s = s.trim().to_ascii_lowercase().replace(['_', ' '], "-");
        if let Ok(n) = s.parse::<u8>() {
            return Preset::new(n).ok_or_else(|| Error::InvalidInput(format!("preset number must be 1..10, got {n}")));
        }
        if let Some(i) = PRESET_NAMES.iter().position(|&n| n == s || n.replace('-', "") == s) {
            return Ok(Preset(i as u8 + 1));
        }
        for prefix in ["custom-", "custom"] {
            if let Some(n) = s.strip_prefix(prefix).and_then(|n| n.parse::<u8>().ok()) {
                return Slot::new(n).map(Preset::custom);
            }
        }
        Err(Error::InvalidInput(format!(
            "unknown preset '{s}' (try {}, custom1..custom4, or 1..10)",
            PRESET_NAMES.join(", ")
        )))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NoiseFilter {
    Off,
    Low,
    High,
}

impl NoiseFilter {
    pub const ALL: [NoiseFilter; 3] = [NoiseFilter::Off, NoiseFilter::Low, NoiseFilter::High];

    pub fn name(self) -> &'static str {
        match self {
            NoiseFilter::Off => "off",
            NoiseFilter::Low => "low",
            NoiseFilter::High => "high",
        }
    }

    fn byte(self) -> u8 {
        self as u8
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HeadsetType {
    PlayStation,
    Xbox,
}

impl HeadsetType {
    pub fn name(self) -> &'static str {
        match self {
            HeadsetType::PlayStation => "playstation",
            HeadsetType::Xbox => "xbox",
        }
    }
}

/// A setting's value, as read or to be written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Value {
    Preset(Preset),
    Sidetone(bool),
    /// `max` is the headset's limit when read; ignored when writing.
    SidetoneLevel {
        level: u8,
        max: u8,
    },
    /// 0..=20, 10 = even.
    ChatMix(u8),
    MicMuted(bool),
    NoiseFilter(NoiseFilter),
    VolumeLimiter(bool),
    /// 0..=15, 0 = off.
    VoicePrompts(u8),
    /// -6 (left) ..= 6 (right).
    EarcupBalance(i8),
    /// Idle minutes before power-off; `None` = never.
    AutoOff(Option<u16>),
    HeadsetType(HeadsetType),
    /// A byte the decoding does not recognise.
    Unknown {
        setting: Setting,
        raw: u8,
    },
}

impl Value {
    pub fn setting(&self) -> Setting {
        match self {
            Value::Preset(_) => Setting::Preset,
            Value::Sidetone(_) => Setting::Sidetone,
            Value::SidetoneLevel { .. } => Setting::SidetoneLevel,
            Value::ChatMix(_) => Setting::ChatMix,
            Value::MicMuted(_) => Setting::MicMute,
            Value::NoiseFilter(_) => Setting::NoiseFilter,
            Value::VolumeLimiter(_) => Setting::VolumeLimiter,
            Value::VoicePrompts(_) => Setting::VoicePrompts,
            Value::EarcupBalance(_) => Setting::EarcupBalance,
            Value::AutoOff(_) => Setting::AutoOff,
            Value::HeadsetType(_) => Setting::HeadsetType,
            Value::Unknown { setting, .. } => *setting,
        }
    }

    /// Parses the command-line form of a value for `setting`.
    pub fn parse(setting: Setting, input: &str) -> Result<Value> {
        let s = input.trim().to_ascii_lowercase();
        Ok(match setting {
            Setting::Preset => Value::Preset(s.parse()?),
            Setting::Sidetone => Value::Sidetone(parse_bool(&s)?),
            Setting::SidetoneLevel => {
                Value::SidetoneLevel { level: parse_in_range(&s, 0, u8::MAX, "sidetone level")?, max: 0 }
            }
            Setting::ChatMix => Value::ChatMix(parse_in_range(&s, 0, CHAT_MIX_MAX, "chat mix")?),
            Setting::NoiseFilter => Value::NoiseFilter(match s.as_str() {
                "off" | "0" => NoiseFilter::Off,
                "low" | "1" => NoiseFilter::Low,
                "high" | "2" => NoiseFilter::High,
                other => return Err(Error::InvalidInput(format!("noise filter is off, low or high, got '{other}'"))),
            }),
            Setting::VolumeLimiter => Value::VolumeLimiter(parse_bool(&s)?),
            Setting::VoicePrompts => {
                Value::VoicePrompts(parse_in_range(&s, 0, VOICE_PROMPTS_MAX, "voice prompt level")?)
            }
            Setting::EarcupBalance => {
                Value::EarcupBalance(parse_in_range(&s, -EARCUP_BALANCE_MAX, EARCUP_BALANCE_MAX, "earcup balance")?)
            }
            Setting::AutoOff => Value::AutoOff(match s.as_str() {
                "0" | "never" | "off" => None,
                m => {
                    let m: u16 =
                        m.parse().map_err(|_| Error::InvalidInput(format!("auto-off: '{m}' is not a number")))?;
                    if !AUTO_OFF_CHOICES.contains(&m) {
                        return Err(Error::InvalidInput(format!(
                            "auto-off must be 0 (never) or one of {:?} minutes, as in Audeze's app",
                            AUTO_OFF_CHOICES
                        )));
                    }
                    Some(m)
                }
            }),
            Setting::MicMute | Setting::HeadsetType => return Err(Error::ReadOnly(setting)),
        })
    }

    /// Whether a value read back confirms a value written.
    fn confirms(&self, written: &Value) -> bool {
        match (self, written) {
            (Value::SidetoneLevel { level: a, .. }, Value::SidetoneLevel { level: b, .. }) => a == b,
            (a, b) => a == b,
        }
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let on = |b: bool| if b { "on" } else { "off" };
        match self {
            Value::Preset(p) => write!(f, "{p}"),
            Value::Sidetone(b) | Value::VolumeLimiter(b) => f.write_str(on(*b)),
            Value::MicMuted(b) => f.write_str(if *b { "muted" } else { "unmuted" }),
            Value::SidetoneLevel { level, max } => write!(f, "{level}/{max}"),
            Value::ChatMix(n) => write!(f, "{n}/{CHAT_MIX_MAX}"),
            Value::VoicePrompts(n) => write!(f, "{n}/{VOICE_PROMPTS_MAX}"),
            Value::NoiseFilter(n) => f.write_str(n.name()),
            Value::EarcupBalance(b) => write!(f, "{b}"),
            Value::AutoOff(None) => f.write_str("never"),
            Value::AutoOff(Some(m)) => write!(f, "{m} min"),
            Value::HeadsetType(t) => f.write_str(t.name()),
            Value::Unknown { raw, .. } => write!(f, "unknown (0x{raw:02x})"),
        }
    }
}

fn parse_bool(s: &str) -> Result<bool> {
    match s {
        "on" | "true" | "1" | "yes" | "enable" | "enabled" => Ok(true),
        "off" | "false" | "0" | "no" | "disable" | "disabled" => Ok(false),
        other => Err(Error::InvalidInput(format!("expected on or off, got '{other}'"))),
    }
}

fn parse_in_range<N: FromStr + PartialOrd + fmt::Display + Copy>(s: &str, lo: N, hi: N, what: &str) -> Result<N> {
    let n: N = s.parse().map_err(|_| Error::InvalidInput(format!("{what}: '{s}' is not a whole number")))?;
    if n < lo || n > hi {
        return Err(Error::InvalidInput(format!("{what} must be {lo}..{hi}, got {n}")));
    }
    Ok(n)
}

/// Earcup balance byte: 0x80 is centre; 0x86 is the slider's left end, 0x7A its right end.
pub fn balance_to_byte(balance: i8) -> u8 {
    (0x80i16 - i16::from(balance)) as u8
}

pub fn byte_to_balance(b: u8) -> Option<i8> {
    let balance = 0x80i16 - i16::from(b);
    (balance.abs() <= i16::from(EARCUP_BALANCE_MAX)).then_some(balance as i8)
}

/// Auto power-off parameter: two copies of `<enabled le16> <seconds le16>`.
pub fn auto_off_bytes(minutes: Option<u16>) -> Vec<u8> {
    let seconds = minutes.map_or(0, |m| m.saturating_mul(60));
    let enabled: u16 = minutes.is_some().into();
    [enabled.to_le_bytes(), seconds.to_le_bytes(), enabled.to_le_bytes(), seconds.to_le_bytes()].concat()
}

pub fn parse_auto_off(bytes: &[u8]) -> Option<Option<u16>> {
    let [e0, e1, s0, s1, ..] = bytes else { return None };
    let enabled = u16::from_le_bytes([*e0, *e1]) != 0;
    let seconds = u16::from_le_bytes([*s0, *s1]);
    Some((enabled && seconds != 0).then_some(seconds / 60))
}

impl<T: Transport> Maxwell<T> {
    pub fn sidetone_max(&mut self) -> Result<u8> {
        match self.get_enum(key::SIDETONE_MAX)? {
            0 => Ok(SIDETONE_MAX_FALLBACK),
            n => Ok(n),
        }
    }

    fn first_byte(&mut self, param: u8) -> Result<u8> {
        let bytes = self.get_config(param)?;
        Ok(bytes[0]) // get_config never returns an empty value
    }

    pub fn get(&mut self, setting: Setting) -> Result<Value> {
        let unknown = |raw| Value::Unknown { setting, raw };
        Ok(match setting {
            Setting::Preset => {
                let raw = self.get_enum(key::PRESET)?;
                Preset::new(raw).map_or(unknown(raw), Value::Preset)
            }
            Setting::Sidetone => match self.first_byte(param::SIDETONE)? {
                SIDETONE_OFF => Value::Sidetone(false),
                SIDETONE_ON => Value::Sidetone(true),
                raw => unknown(raw),
            },
            Setting::SidetoneLevel => {
                let level = self.get_enum(key::SIDETONE_LEVEL)?;
                Value::SidetoneLevel { level, max: self.sidetone_max()? }
            }
            Setting::ChatMix => match self.first_byte(param::CHAT_MIX)? {
                n if n <= CHAT_MIX_MAX => Value::ChatMix(n),
                raw => unknown(raw),
            },
            Setting::MicMute => match self.get_enum(key::MIC_MUTE)? {
                0x00 => Value::MicMuted(true),
                0xFF => Value::MicMuted(false),
                raw => unknown(raw),
            },
            Setting::NoiseFilter => match self.get_enum(key::NOISE_FILTER)? {
                0 => Value::NoiseFilter(NoiseFilter::Off),
                1 => Value::NoiseFilter(NoiseFilter::Low),
                2 => Value::NoiseFilter(NoiseFilter::High),
                raw => unknown(raw),
            },
            Setting::VolumeLimiter => match self.get_enum(key::VOLUME_LIMITER)? {
                LIMITER_ON | LIMITER_ON_V2 => Value::VolumeLimiter(true),
                LIMITER_OFF | LIMITER_OFF_V2 => Value::VolumeLimiter(false),
                raw => unknown(raw),
            },
            Setting::VoicePrompts => match self.get_enum(key::VOICE_PROMPTS)? {
                n if n <= VOICE_PROMPTS_MAX => Value::VoicePrompts(n),
                raw => unknown(raw),
            },
            Setting::EarcupBalance => {
                let raw = self.get_enum(key::EARCUP_BALANCE)?;
                byte_to_balance(raw).map_or(unknown(raw), Value::EarcupBalance)
            }
            Setting::AutoOff => {
                let bytes = self.get_config(param::AUTO_OFF)?;
                Value::AutoOff(parse_auto_off(&bytes).ok_or_else(|| Error::Protocol {
                    what: "auto-off".into(),
                    detail: format!("{} bytes", bytes.len()),
                })?)
            }
            Setting::HeadsetType => match self.get_enum(key::HEADSET_TYPE)? {
                1 => Value::HeadsetType(HeadsetType::PlayStation),
                2 => Value::HeadsetType(HeadsetType::Xbox),
                raw => unknown(raw),
            },
        })
    }

    /// Writes a setting, reads it back and fails with [`Error::Mismatch`] unless the headset
    /// now reports the written value. Returns the value read back.
    pub fn set(&mut self, value: Value) -> Result<Value> {
        let setting = value.setting();
        self.exclusive(|m| {
            match value {
                Value::Preset(p) => m.set_enum(key::PRESET, p.index())?,
                Value::Sidetone(on) => {
                    // Write only when the state differs: every write of this parameter is
                    // reported to toggle sidetone on an original Maxwell (HeadsetControl).
                    if m.get(Setting::Sidetone)? != Value::Sidetone(on) {
                        m.set_config(param::SIDETONE, &[if on { SIDETONE_ON } else { SIDETONE_OFF }])?;
                    }
                }
                Value::SidetoneLevel { level, .. } => {
                    let max = m.sidetone_max()?;
                    if level > max {
                        return Err(Error::InvalidInput(format!("sidetone level must be 0..{max}, got {level}")));
                    }
                    m.set_enum(key::SIDETONE_LEVEL, level)?;
                }
                Value::ChatMix(n) => {
                    check(n <= CHAT_MIX_MAX, || format!("chat mix must be 0..{CHAT_MIX_MAX}, got {n}"))?;
                    m.set_config(param::CHAT_MIX, &[n])?;
                }
                Value::NoiseFilter(n) => m.set_enum(key::NOISE_FILTER, n.byte())?,
                Value::VolumeLimiter(on) => {
                    // The encoding is the original Maxwell's; a Maxwell 2 reads a placeholder
                    // here (audezeforlinux), and 0x8E raises the amplifier gain.
                    if m.generation != Some(Generation::Maxwell) {
                        return Err(Error::InvalidInput(
                            "the volume limiter can only be changed on an original Maxwell".into(),
                        ));
                    }
                    m.set_enum(key::VOLUME_LIMITER, if on { LIMITER_ON } else { LIMITER_OFF })?;
                }
                Value::VoicePrompts(n) => {
                    check(n <= VOICE_PROMPTS_MAX, || {
                        format!("voice prompt level must be 0..{VOICE_PROMPTS_MAX}, got {n}")
                    })?;
                    m.set_enum(key::VOICE_PROMPTS, n)?;
                }
                Value::EarcupBalance(b) => {
                    check(b.abs() <= EARCUP_BALANCE_MAX, || format!("earcup balance must be -6..6, got {b}"))?;
                    m.set_enum(key::EARCUP_BALANCE, balance_to_byte(b))?;
                }
                Value::AutoOff(minutes) => {
                    if let Some(min) = minutes {
                        check(AUTO_OFF_CHOICES.contains(&min), || format!("auto-off of {min} minutes is not offered"))?;
                    }
                    m.set_config(param::AUTO_OFF, &auto_off_bytes(minutes))?;
                }
                Value::MicMuted(_) | Value::HeadsetType(_) | Value::Unknown { .. } => {
                    return Err(Error::ReadOnly(setting));
                }
            }
            let now = m.get(setting)?;
            if !now.confirms(&value) {
                return Err(Error::Mismatch {
                    what: setting.to_string(),
                    wanted: value.to_string(),
                    got: now.to_string(),
                });
            }
            Ok(now)
        })
    }
}

fn check(ok: bool, message: impl FnOnce() -> String) -> Result<()> {
    if ok { Ok(()) } else { Err(Error::InvalidInput(message())) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::simulated;

    #[test]
    fn preset_names_round_trip() {
        for p in Preset::ALL {
            assert_eq!(p.name().parse::<Preset>().unwrap(), p);
        }
        assert_eq!("BassBoost".parse::<Preset>().unwrap().index(), 3);
        assert_eq!("custom-2".parse::<Preset>().unwrap().index(), 8);
        assert_eq!("10".parse::<Preset>().unwrap().index(), 10);
        assert!("preset2".parse::<Preset>().is_err(), "ambiguous with preset number 2");
        assert!("custom5".parse::<Preset>().is_err());
        assert!("0".parse::<Preset>().is_err());
        assert_eq!(Preset::new(9).unwrap().custom_slot().map(Slot::number), Some(3));
        assert_eq!(Preset::new(6).unwrap().custom_slot(), None);
        assert_eq!(Preset::new(8).unwrap().label(), "Preset 2");
    }

    #[test]
    fn setting_names_round_trip() {
        for s in Setting::ALL {
            assert_eq!(s.name().parse::<Setting>().unwrap(), s);
        }
        assert_eq!("chat_mix".parse::<Setting>().unwrap(), Setting::ChatMix);
    }

    #[test]
    fn earcup_balance_matches_the_app_table() {
        // EarcupBalanceMapperImplKt: "86" -> progress 0 (left end) ... "7a" -> progress 12 (right end)
        for (progress, byte) in (0..=12).zip((0x7Au8..=0x86).rev()) {
            let balance = progress as i8 - 6;
            assert_eq!(balance_to_byte(balance), byte);
            assert_eq!(byte_to_balance(byte), Some(balance));
        }
        assert_eq!(byte_to_balance(0x90), None);
    }

    #[test]
    fn auto_off_matches_the_app_payload() {
        // setAutoShutDown(10): "0100" + "0100" + "5802" + "0100" + "5802"
        assert_eq!(auto_off_bytes(Some(10)), [1, 0, 0x58, 0x02, 1, 0, 0x58, 0x02]);
        assert_eq!(auto_off_bytes(None), [0; 8]);
        assert_eq!(parse_auto_off(&auto_off_bytes(Some(360))), Some(Some(360)));
        assert_eq!(parse_auto_off(&auto_off_bytes(None)), Some(None));
        assert_eq!(parse_auto_off(&[1, 0]), None);
        assert!(Value::parse(Setting::AutoOff, "7").is_err());
        assert_eq!(Value::parse(Setting::AutoOff, "never").unwrap(), Value::AutoOff(None));
    }

    #[test]
    fn reads_decode_the_real_headsets_values() {
        let (_sim, mut m) = simulated();
        let read: Vec<String> = Setting::ALL.iter().map(|&s| m.get(s).unwrap().to_string()).collect();
        assert_eq!(
            read,
            ["audeze (1)", "on", "5/31", "10/20", "unmuted", "high", "on", "7/15", "0", "15 min", "playstation"]
        );
    }

    #[test]
    fn unknown_bytes_are_reported_not_guessed() {
        let (sim, mut m) = simulated();
        sim.lock().unwrap().enums.insert(key::VOLUME_LIMITER, 0x80);
        assert_eq!(
            m.get(Setting::VolumeLimiter).unwrap(),
            Value::Unknown { setting: Setting::VolumeLimiter, raw: 0x80 }
        );
    }

    #[test]
    fn sidetone_is_written_only_when_it_must_change() {
        let (sim, mut m) = simulated();
        sim.lock().unwrap().sidetone_toggles = true; // the worst case: every write flips it
        assert_eq!(m.set(Value::Sidetone(true)).unwrap(), Value::Sidetone(true));
        assert!(!sim.lock().unwrap().sent.iter().any(|(_, p)| p.id == crate::device::cmd::SET_CONFIG));
        assert_eq!(m.set(Value::Sidetone(false)).unwrap(), Value::Sidetone(false));
        assert_eq!(m.get(Setting::Sidetone).unwrap(), Value::Sidetone(false));
    }

    #[test]
    fn a_write_that_does_not_stick_is_a_mismatch() {
        let (sim, mut m) = simulated();
        sim.lock().unwrap().ignore_writes = true; // acknowledged, never applied
        let err = m.set(Value::ChatMix(14)).unwrap_err();
        assert!(matches!(err, Error::Mismatch { .. }), "{err}");
        assert_eq!(err.to_string(), "chat-mix: wrote 14/20 but the headset reports 10/20");
    }

    #[test]
    fn limiter_writes_need_an_original_maxwell() {
        let (_sim, mut m) = simulated();
        m.generation = None;
        assert!(matches!(m.set(Value::VolumeLimiter(false)), Err(Error::InvalidInput(_))));
        m.generation = Some(Generation::Maxwell);
        assert_eq!(m.set(Value::VolumeLimiter(false)).unwrap(), Value::VolumeLimiter(false));
    }

    #[test]
    fn read_only_settings_refuse_writes() {
        let (_sim, mut m) = simulated();
        assert!(matches!(m.set(Value::MicMuted(true)), Err(Error::ReadOnly(Setting::MicMute))));
        assert!(matches!(Value::parse(Setting::HeadsetType, "xbox"), Err(Error::ReadOnly(_))));
    }

    #[test]
    fn sidetone_level_is_checked_against_the_headsets_max() {
        let (_sim, mut m) = simulated();
        assert!(m.set(Value::SidetoneLevel { level: 32, max: 0 }).is_err());
        assert_eq!(
            m.set(Value::SidetoneLevel { level: 31, max: 0 }).unwrap(),
            Value::SidetoneLevel { level: 31, max: 31 }
        );
    }
}
