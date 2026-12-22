//! A simulated Maxwell for tests: answers the protocol from in-memory state.
//!
//! Enabled in this crate's tests and, for dependent crates, by the `mock` feature.
//! Defaults mirror a real Maxwell (PlayStation dongle, firmware v1.0.1.51).

use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::device::{Maxwell, cmd};
use crate::eq::{Gains, Slot, UiRecord, coefficients};

/// The preset tables (`0xE401`, `0xE402`) as read from a Maxwell (4B19, firmware v1.0.1.51).
pub const REAL_E401: &str = "03 00 00 00 02 e4 01 00 02 e4 08 00 02 e4";
pub const REAL_E402: &str = concat!(
    "0a 00 02 00 00 00 10 e4 01 00 2a e4 02 00 00 00 16 e4 01 00 2b e4 01 00 00 00 15 e4 ",
    "01 00 00 00 14 e4 01 00 00 00 11 e4 01 00 00 00 12 e4 01 00 00 00 2c e4 01 00 00 00 2d e4 ",
    "01 00 00 00 2e e4 01 00 00 00 2f e4"
);
use crate::hid::{self, Generation, Link, REPORT_ID_IN, REPORT_LEN, Report, Transport};
use crate::race::{HEAD, Kind, Packet, Reassembler};
use crate::settings::{key, param};

/// The simulated headset and dongle, plus knobs for injecting faults.
#[derive(Debug)]
pub struct Sim {
    pub dongle_firmware: String,
    pub headset_firmware: String,
    pub battery: u8,
    /// Status byte of the battery acknowledgement; non-zero refuses the query.
    pub battery_status: u8,
    pub enums: HashMap<u8, u8>,
    pub configs: HashMap<u8, Vec<u8>>,
    pub nvkeys: HashMap<u16, Vec<u8>>,

    /// When false the headset is off: relayed requests get no reply.
    pub headset_on: bool,
    /// Reading fails with ENODEV.
    pub unplugged: bool,
    /// Another program holds the device lock.
    pub locked_elsewhere: bool,
    /// Replies come back on the other route.
    pub answer_on_wrong_route: bool,
    /// Every reply to a keyed command is preceded by one for another key.
    pub decoy_replies: bool,
    /// Reclaim reports "no room".
    pub reclaim_refused: bool,
    /// Writes to this NVKEY are refused.
    pub refuse_nvkey_write: Option<u16>,
    /// NVKEY writes are refused once this many have been applied.
    pub refuse_nvkey_writes_after: Option<u32>,
    nvkey_writes: u32,
    /// Writes to this enum key are refused.
    pub refuse_enum_write: Option<u8>,
    /// Writes to this NVKEY are applied but never answered.
    pub silent_nvkey_write: Option<u16>,
    /// The next NVKEY write stores a corrupted copy.
    pub corrupt_next_nvkey_write: bool,
    /// Setting writes are acknowledged but not applied.
    pub ignore_writes: bool,
    /// Every write of the sidetone parameter toggles it, whatever value is sent
    /// (behaviour HeadsetControl reports for an original Maxwell).
    pub sidetone_toggles: bool,

    /// Everything the host sent: (route, packet).
    pub sent: Vec<(u8, Packet)>,
    /// Every preset selected, with the voice prompt level at that moment.
    pub preset_switches: Vec<(u8, u8)>,
    pub held: bool,
    pub lock_count: u32,

    input: VecDeque<Report>,
    out_local: Reassembler,
    out_relay: Reassembler,
}

impl Default for Sim {
    fn default() -> Self {
        let enums = HashMap::from([
            (key::PRESET, 1),
            (key::VOICE_PROMPTS, 7),
            (key::MIC_MUTE, 0xFF),
            (key::NOISE_FILTER, 2),
            (key::EARCUP_BALANCE, 0x80),
            (key::VOLUME_LIMITER, 0x88),
            (key::HEADSET_TYPE, 1),
            (key::SIDETONE_LEVEL, 5),
            (key::SIDETONE_MAX, 31),
        ]);
        let configs = HashMap::from([
            (param::AUTO_OFF, vec![1, 0, 0x84, 0x03, 1, 0, 0x84, 0x03]),
            (param::SIDETONE, vec![1]),
            (param::CHAT_MIX, vec![10]),
        ]);
        let mut nvkeys = HashMap::new();
        // The preset tables as read from a real Maxwell.
        nvkeys.insert(0xE401, crate::race::parse_hex(REAL_E401).expect("hex"));
        nvkeys.insert(0xE402, crate::race::parse_hex(REAL_E402).expect("hex"));
        for slot in Slot::ALL {
            nvkeys.insert(slot.ui_key(), UiRecord::from_gains(&Gains::FLAT).encode());
            nvkeys.insert(slot.coef_key(), coefficients(&Gains::FLAT));
        }
        Sim {
            dongle_firmware: "v1.0.1.51".into(),
            headset_firmware: "v1.0.1.51".into(),
            battery: 89,
            battery_status: 0,
            enums,
            configs,
            nvkeys,
            headset_on: true,
            unplugged: false,
            locked_elsewhere: false,
            answer_on_wrong_route: false,
            decoy_replies: false,
            reclaim_refused: false,
            refuse_nvkey_write: None,
            refuse_nvkey_writes_after: None,
            nvkey_writes: 0,
            refuse_enum_write: None,
            silent_nvkey_write: None,
            corrupt_next_nvkey_write: false,
            ignore_writes: false,
            sidetone_toggles: false,
            sent: Vec::new(),
            preset_switches: Vec::new(),
            held: false,
            lock_count: 0,
            input: VecDeque::new(),
            out_local: Reassembler::default(),
            out_relay: Reassembler::default(),
        }
    }
}

fn reply(kind: Kind, id: u16, payload: &[u8]) -> Packet {
    Packet { head: HEAD, kind, id, payload: payload.to_vec() }
}

impl Sim {
    /// Puts a packet in the input queue as if it had arrived before the next request.
    pub fn queue_stale(&mut self, kind: Kind, id: u16, payload: &[u8]) {
        self.enqueue(hid::ROUTE_RELAY, &reply(kind, id, payload));
    }

    /// Switches the headset on or off and announces it the way a real dongle does.
    pub fn switch_headset(&mut self, on: bool) {
        self.headset_on = on;
        self.enqueue(hid::ROUTE_LOCAL, &reply(Kind::Command, cmd::LINK_STATE, &[if on { 3 } else { 1 }]));
    }

    fn enqueue(&mut self, route: u8, packet: &Packet) {
        let route = if self.answer_on_wrong_route { route ^ hid::ROUTE_RELAY } else { route };
        for chunk in packet.encode().chunks(hid::CHUNK_MAX) {
            let mut r = [0u8; REPORT_LEN];
            r[0] = REPORT_ID_IN;
            r[1] = chunk.len() as u8;
            r[2] = route;
            r[3..3 + chunk.len()].copy_from_slice(chunk);
            self.input.push_back(r);
        }
    }

    fn respond(&mut self, route: u8, p: &Packet) -> Vec<Packet> {
        let pl = p.payload.as_slice();
        if route == hid::ROUTE_LOCAL {
            // The dongle itself only answers for its firmware here.
            return match p.id {
                cmd::FIRMWARE_VERSION => version_replies(&self.dongle_firmware),
                _ => vec![],
            };
        }
        if !self.headset_on {
            return vec![];
        }
        match (p.id, pl) {
            (cmd::FIRMWARE_VERSION, _) => version_replies(&self.headset_firmware),
            (cmd::BATTERY, _) => {
                let mut out = vec![reply(Kind::Response, p.id, &[self.battery_status])];
                if self.battery_status == 0 {
                    out.push(reply(Kind::Indication, p.id, &[0, 0, self.battery]));
                }
                out
            }
            (cmd::GET_ENUM, [k, ..]) => {
                let mut out = self.decoy(p.id, &[k.wrapping_add(1), 0, 0, 0x42]);
                match self.enums.get(k) {
                    Some(v) => out.push(reply(Kind::Response, p.id, &[*k, 0, 0, *v])),
                    None => out.push(reply(Kind::Response, p.id, &[*k, 0, 1])),
                }
                out
            }
            (cmd::SET_ENUM, [k, ..]) if self.refuse_enum_write == Some(*k) => {
                vec![reply(Kind::Response, p.id, &[*k, 0, 1])]
            }
            (cmd::SET_ENUM, [k, _, v, ..]) => {
                if *k == key::PRESET {
                    let prompts = self.enums.get(&key::VOICE_PROMPTS).copied().unwrap_or(0);
                    self.preset_switches.push((*v, prompts));
                }
                if !self.ignore_writes {
                    self.enums.insert(*k, *v);
                }
                let mut out = self.decoy(p.id, &[k.wrapping_add(1), 0, 0]);
                out.push(reply(Kind::Response, p.id, &[*k, 0, 0]));
                out
            }
            (cmd::GET_CONFIG, [k, ..]) => {
                let mut out = self.decoy(p.id, &[0, k.wrapping_add(1), 0, 0x42]);
                let mut payload = vec![0, *k, 0];
                payload.extend_from_slice(self.configs.get(k).map_or(&[][..], Vec::as_slice));
                out.push(reply(Kind::Response, p.id, &payload));
                out
            }
            (cmd::SET_CONFIG, [k, _, value @ ..]) => {
                if self.ignore_writes {
                } else if *k == param::SIDETONE && self.sidetone_toggles {
                    let now = self.configs.get(k).and_then(|v| v.first().copied()).unwrap_or(0);
                    self.configs.insert(*k, vec![u8::from(now == 0)]);
                } else {
                    self.configs.insert(*k, value.to_vec());
                }
                let mut out = self.decoy(p.id, &[0, k.wrapping_add(1), 0]);
                out.push(reply(Kind::Response, p.id, &[0, *k, 0]));
                out
            }
            (cmd::NVKEY_RECLAIM, _) => vec![reply(Kind::Response, p.id, &[u8::from(!self.reclaim_refused)])],
            (cmd::NVKEY_WRITE, [k0, k1, data @ ..]) => {
                let key = u16::from_le_bytes([*k0, *k1]);
                if self.refuse_nvkey_write == Some(key)
                    || self.refuse_nvkey_writes_after.is_some_and(|n| self.nvkey_writes >= n)
                {
                    return vec![reply(Kind::Response, p.id, &[1, *k0, *k1])];
                }
                self.nvkey_writes += 1;
                let mut data = data.to_vec();
                if std::mem::take(&mut self.corrupt_next_nvkey_write) && !data.is_empty() {
                    let i = data.len() / 2;
                    data[i] ^= 0xFF;
                }
                self.nvkeys.insert(key, data);
                if self.silent_nvkey_write == Some(key) {
                    return vec![];
                }
                vec![reply(Kind::Response, p.id, &[0, *k0, *k1])]
            }
            (cmd::NVKEY_READ, [k0, k1, ..]) => {
                let key = u16::from_le_bytes([*k0, *k1]);
                match self.nvkeys.get(&key) {
                    Some(data) => {
                        let mut payload = vec![0, *k0, *k1];
                        payload.extend_from_slice(&(data.len() as u16).to_le_bytes());
                        payload.extend_from_slice(data);
                        vec![reply(Kind::Response, p.id, &payload)]
                    }
                    None => vec![reply(Kind::Response, p.id, &[3, *k0, *k1])],
                }
            }
            _ => vec![],
        }
    }

    fn decoy(&self, id: u16, payload: &[u8]) -> Vec<Packet> {
        if self.decoy_replies { vec![reply(Kind::Response, id, payload)] } else { vec![] }
    }
}

fn version_replies(text: &str) -> Vec<Packet> {
    let mut payload = vec![0, 0, text.len() as u8];
    payload.extend_from_slice(text.as_bytes());
    vec![reply(Kind::Response, cmd::FIRMWARE_VERSION, &[0]), reply(Kind::Indication, cmd::FIRMWARE_VERSION, &payload)]
}

/// A [`Transport`] backed by a shared [`Sim`].
#[derive(Clone)]
pub struct SimTransport(pub Arc<Mutex<Sim>>);

impl Transport for SimTransport {
    fn write_report(&mut self, report: &Report) -> io::Result<()> {
        let mut sim = self.0.lock().unwrap();
        if sim.unplugged {
            return Err(io::Error::from_raw_os_error(libc::ENODEV));
        }
        assert_eq!(report[0], hid::REPORT_ID_OUT);
        let route = report[2];
        let rx = if route == hid::ROUTE_RELAY { &mut sim.out_relay } else { &mut sim.out_local };
        rx.push(&report[3..3 + report[1] as usize]);
        let mut packets = Vec::new();
        while let Some(p) = rx.next_packet() {
            packets.push(p);
        }
        for p in packets {
            sim.sent.push((route, p.clone()));
            for r in sim.respond(route, &p) {
                sim.enqueue(route, &r);
            }
        }
        Ok(())
    }

    fn read_report(&mut self) -> io::Result<Report> {
        let mut sim = self.0.lock().unwrap();
        if sim.unplugged {
            return Err(io::Error::from_raw_os_error(libc::ENODEV));
        }
        Ok(sim.input.pop_front().unwrap_or_else(|| {
            let mut r = [0u8; REPORT_LEN];
            r[0] = REPORT_ID_IN;
            r
        }))
    }

    fn lock(&mut self, _timeout: Duration) -> io::Result<bool> {
        let mut sim = self.0.lock().unwrap();
        if sim.locked_elsewhere {
            return Ok(false);
        }
        sim.held = true;
        sim.lock_count += 1;
        Ok(true)
    }

    fn unlock(&mut self) {
        self.0.lock().unwrap().held = false;
    }
}

/// A default [`Sim`] behind a dongle, with timings short enough for tests.
pub fn simulated() -> (Arc<Mutex<Sim>>, Maxwell<SimTransport>) {
    simulated_with(Sim::default())
}

pub fn simulated_with(sim: Sim) -> (Arc<Mutex<Sim>>, Maxwell<SimTransport>) {
    let sim = Arc::new(Mutex::new(sim));
    let mut m = Maxwell::new(SimTransport(sim.clone()), Link::Dongle);
    m.generation = Some(Generation::Maxwell);
    m.poll_interval = Duration::from_millis(1);
    // Replies are immediate, so this only bounds the tests that expect no reply.
    m.timeout = Duration::from_millis(40);
    m.report_gap = Duration::ZERO;
    (sim, m)
}
