//! Request/reply engine and the RACE commands the Maxwell answers.
//!
//! Command ids are Airoha's (`com.airoha.libbase.RaceCommand.constant.RaceId` in Audeze's
//! Android app). Replies carry no sequence number, so each request names the reply it waits
//! for and skips anything else. Requests go out one at a time, the way the app paces them.

use std::fmt;
use std::thread::sleep;
use std::time::{Duration, Instant};

use log::{debug, trace};

use crate::error::{Error, Result};
use crate::hid::{self, Generation, Link, Transport};
use crate::race::{self, Kind, Packet, Reassembler};

/// Airoha RACE command ids used here.
pub mod cmd {
    /// `RACE_HOSTAUDIO_MMI_SET_ENUM`: write one "enum" setting.
    pub const SET_ENUM: u16 = 0x0900;
    /// `RACE_HOSTAUDIO_MMI_GET_ENUM`: read one "enum" setting.
    pub const GET_ENUM: u16 = 0x0901;
    /// `RACE_NVKEY_RECLAIM`: ask whether a record of the given size fits.
    pub const NVKEY_RECLAIM: u16 = 0x0A03;
    /// `RACE_NVKEY_READFULLKEY_RETURN_NVID`.
    pub const NVKEY_READ: u16 = 0x0A0C;
    /// `RACE_NVKEY_WRITEFULLKEY_RETURN_NVID`.
    pub const NVKEY_WRITE: u16 = 0x0A0D;
    /// `RACE_BLUETOOTH_TWS_GET_BATTERY`.
    pub const BATTERY: u16 = 0x0CD6;
    /// `DSP_REALTIME_PEQ`: load coefficients into the DSP without saving them (unused).
    pub const REALTIME_PEQ: u16 = 0x0E03;
    /// `RACE_MMI_KEY_COMMAND`: inject a button event (unused).
    pub const MMI_KEY: u16 = 0x1101;
    /// `RACE_FOTA_GET_VERSION`.
    pub const FIRMWARE_VERSION: u16 = 0x1C07;
    /// Sent unprompted by the dongle when the headset connects or disconnects.
    pub const LINK_STATE: u16 = 0x2C80;
    /// `RACE_SET_MMI_COMMON_CONFIG`.
    pub const SET_CONFIG: u16 = 0x2C82;
    /// `RACE_GET_MMI_COMMON_CONFIG`.
    pub const GET_CONFIG: u16 = 0x2C83;
}

/// Which chip a request is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    /// The wireless dongle itself.
    Dongle,
    /// The headset (relayed by the dongle, or direct over USB-C).
    Headset,
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Target::Dongle => "dongle",
            Target::Headset => "headset",
        })
    }
}

/// Attempts for a request that only reads. Writes are sent exactly once: some settings
/// toggle on every write, so a retry could undo the first attempt.
const READ_ATTEMPTS: u32 = 3;

/// A Maxwell reached over some [`Transport`].
pub struct Maxwell<T: Transport> {
    transport: T,
    link: Link,
    /// One reassembler per route, so a late reply from one chip cannot pose as the other's.
    rx_local: Reassembler,
    rx_relay: Reassembler,
    lock_depth: u32,
    /// The headset family, when known; some writes are only allowed on a verified one.
    pub generation: Option<Generation>,
    /// Wait between polls while no data arrives (HeadsetControl uses 50 ms, Audeze's
    /// Android app 100 ms).
    pub poll_interval: Duration,
    /// How long a request waits for its reply.
    pub timeout: Duration,
    /// Pause between the HID reports of one packet. The dongle relays each report over the air
    /// and drops a long packet sent back to back: on a Maxwell (4B19), an 844-byte NVKEY write
    /// as 15 consecutive reports got no reply, the same write with 15 ms gaps was acknowledged,
    /// and 4-report packets work either way. 15 ms is Audeze's Android app's
    /// `DELAY_USB_COMMAND_SHORT`.
    pub report_gap: Duration,
    /// How long to wait for another program to release the device.
    pub lock_timeout: Duration,
}

impl Maxwell<hid::Hidraw> {
    /// Opens a discovered control node.
    pub fn open(info: &hid::DeviceInfo) -> Result<Self> {
        let transport = hid::Hidraw::open(&info.path).map_err(|e| Error::io("open the device", e))?;
        let mut m = Maxwell::new(transport, info.link);
        m.generation = info.generation;
        Ok(m)
    }
}

impl<T: Transport> Maxwell<T> {
    pub fn new(transport: T, link: Link) -> Self {
        Maxwell {
            transport,
            link,
            rx_local: Reassembler::default(),
            rx_relay: Reassembler::default(),
            lock_depth: 0,
            generation: None,
            poll_interval: Duration::from_millis(50),
            timeout: Duration::from_millis(1250),
            report_gap: Duration::from_millis(15),
            lock_timeout: Duration::from_secs(5),
        }
    }

    pub fn link(&self) -> Link {
        self.link
    }

    pub fn transport(&self) -> &T {
        &self.transport
    }

    pub fn transport_mut(&mut self) -> &mut T {
        &mut self.transport
    }

    fn route(&self, target: Target) -> Result<u8> {
        match (self.link, target) {
            (Link::Dongle, Target::Headset) => Ok(hid::ROUTE_RELAY),
            (Link::Dongle, Target::Dongle) | (Link::Direct, Target::Headset) => Ok(hid::ROUTE_LOCAL),
            (Link::Direct, Target::Dongle) => Err(Error::NoDongle),
        }
    }

    /// Runs `f` while holding the device lock, so no other program's requests interleave.
    /// Nested calls share the outer lock. Every request takes it on its own; hold it around
    /// sequences that must not be interleaved (read-modify-write, the EQ save).
    pub fn exclusive<R>(&mut self, f: impl FnOnce(&mut Self) -> Result<R>) -> Result<R> {
        if self.lock_depth == 0 {
            match self.transport.lock(self.lock_timeout) {
                Ok(true) => {}
                Ok(false) => return Err(Error::Busy),
                Err(e) => return Err(Error::io("lock the device", e)),
            }
        }
        self.lock_depth += 1;
        let result = f(self);
        self.lock_depth -= 1;
        if self.lock_depth == 0 {
            self.transport.unlock();
        }
        result
    }

    fn read_report(&mut self) -> Result<(u8, Vec<u8>)> {
        let report = self.transport.read_report().map_err(|e| Error::io("read from the device", e))?;
        let (route, frag) = hid::fragment(&report).map_err(|e| Error::io("read from the device", e))?;
        if !frag.is_empty() {
            trace!("in  {}", race::hex(&report[..3 + frag.len()]));
        }
        Ok((route, frag.to_vec()))
    }

    /// Reads and discards whatever input is queued, so old replies cannot be mistaken for new.
    fn drain(&mut self) -> Result<()> {
        for _ in 0..64 {
            let (_, frag) = self.read_report()?;
            if frag.is_empty() {
                break;
            }
            debug!("  (stale) {}", race::hex(&frag));
        }
        self.rx_local.clear();
        self.rx_relay.clear();
        Ok(())
    }

    fn send(&mut self, target: Target, packet: &Packet) -> Result<()> {
        let route = self.route(target)?;
        let bytes = packet.encode();
        debug!("> {target} {}", race::hex(&bytes));
        for (i, report) in hid::frame(route, &bytes).iter().enumerate() {
            if i > 0 {
                sleep(self.report_gap);
            }
            trace!("out {}", race::hex(&report[..3 + report[1] as usize]));
            self.transport.write_report(report).map_err(|e| Error::io("write to the device", e))?;
        }
        Ok(())
    }

    /// Polls until `handle` settles on a packet from `route` or `timeout` runs out (`Ok(None)`).
    fn await_reply<R>(
        &mut self,
        route: u8,
        timeout: Duration,
        handle: &mut impl FnMut(&Packet) -> Option<Result<R>>,
    ) -> Result<Option<R>> {
        let deadline = Instant::now() + timeout;
        let mut idle = false;
        loop {
            let rx = if route == hid::ROUTE_RELAY { &mut self.rx_relay } else { &mut self.rx_local };
            while let Some(packet) = rx.next_packet() {
                debug!("< {packet:?}");
                if let Some(result) = handle(&packet) {
                    return result.map(Some);
                }
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            // Read back to back while data flows; pause only when the device has nothing.
            if idle {
                sleep(self.poll_interval);
            }
            let (from, frag) = self.read_report()?;
            idle = frag.is_empty();
            match from {
                hid::ROUTE_RELAY => self.rx_relay.push(&frag),
                _ => self.rx_local.push(&frag),
            }
        }
    }

    /// Reads whatever arrived unprompted and returns the headset's latest reported link state:
    /// `Some(true)` if it connected, `Some(false)` if it disconnected, `None` for no news.
    ///
    /// Sends nothing, so it is cheap enough to call several times a second. Treat the answer as
    /// a hint: requests discard queued input, so an event can be missed.
    pub fn link_change(&mut self) -> Result<Option<bool>> {
        self.exclusive(|m| {
            let mut change = None;
            for _ in 0..64 {
                let (route, frag) = m.read_report()?;
                if frag.is_empty() {
                    break;
                }
                let rx = if route == hid::ROUTE_RELAY { &mut m.rx_relay } else { &mut m.rx_local };
                rx.push(&frag);
                while let Some(p) = rx.next_packet() {
                    debug!("< (unprompted) {p:?}");
                    if p.kind == Kind::Command && p.id == cmd::LINK_STATE {
                        change = match p.payload.first() {
                            Some(1) => Some(false),
                            Some(3) => Some(true),
                            _ => change,
                        };
                    }
                }
            }
            Ok(change)
        })
    }

    /// Sends `packet` and feeds every reply on its route to `handle` until it returns `Some`.
    fn transact<R>(
        &mut self,
        target: Target,
        packet: &Packet,
        what: &str,
        attempts: u32,
        mut handle: impl FnMut(&Packet) -> Option<Result<R>>,
    ) -> Result<R> {
        let route = self.route(target)?;
        self.exclusive(|m| {
            for _ in 0..attempts.max(1) {
                m.drain()?;
                m.send(target, packet)?;
                if let Some(r) = m.await_reply(route, m.timeout, &mut handle)? {
                    return Ok(r);
                }
            }
            Err(Error::Timeout { what: what.to_string(), ms: m.timeout.as_millis(), target, write: attempts == 1 })
        })
    }

    /// For commands acknowledged with `05 5B <id> <status>` and answered later with a `05 5D`
    /// indication: returns the indication's payload.
    fn ack_then_indication(&mut self, target: Target, packet: &Packet, what: &str, attempts: u32) -> Result<Vec<u8>> {
        let id = packet.id;
        self.transact(target, packet, what, attempts, |p| {
            if p.id != id {
                return None;
            }
            match p.kind {
                Kind::Response => match p.payload.first() {
                    Some(0) | None => None,
                    Some(&status) => Some(Err(Error::Refused { what: what.to_string(), status })),
                },
                Kind::Indication => Some(Ok(p.payload.clone())),
                _ => None,
            }
        })
    }

    /// Firmware version string of the dongle or the headset.
    pub fn firmware_version(&mut self, target: Target) -> Result<String> {
        self.firmware_version_with(target, READ_ATTEMPTS)
    }

    /// One quick attempt at the headset's firmware version: the cheapest way to learn whether
    /// the headset is switched on.
    pub fn probe_headset(&mut self) -> Result<String> {
        self.firmware_version_with(Target::Headset, 1).map_err(|e| match e {
            Error::Timeout { what, ms, target, .. } => Error::Timeout { what, ms, target, write: false },
            e => e,
        })
    }

    fn firmware_version_with(&mut self, target: Target, attempts: u32) -> Result<String> {
        let what = format!("{target} firmware version");
        let packet = Packet::request(cmd::FIRMWARE_VERSION, [0x00]);
        let payload = self.ack_then_indication(target, &packet, &what, attempts)?;
        // <status> <agent/partner> <length> <ASCII ...>
        let [status, _role, len, text @ ..] = payload.as_slice() else {
            return Err(protocol(&what, &payload));
        };
        if *status != 0 {
            return Err(Error::Refused { what, status: *status });
        }
        let text = &text[..(*len as usize).min(text.len())];
        Ok(String::from_utf8_lossy(text).trim_end_matches('\0').trim().to_string())
    }

    /// Battery level in percent.
    pub fn battery(&mut self) -> Result<u8> {
        let what = "battery level";
        let packet = Packet::request(cmd::BATTERY, [0x00]);
        let payload = self.ack_then_indication(Target::Headset, &packet, what, READ_ATTEMPTS)?;
        // <status> <role> <percent>
        match payload.as_slice() {
            [0, _role, level, ..] if *level <= 100 => Ok(*level),
            [0, ..] | [] => Err(protocol(what, &payload)),
            [status, ..] => Err(Error::Refused { what: what.into(), status: *status }),
        }
    }

    /// Reads one `HOSTAUDIO_MMI` enum setting from the headset.
    pub fn get_enum(&mut self, key: u8) -> Result<u8> {
        let what = format!("read setting 0x{key:02x}");
        let packet = Packet::request(cmd::GET_ENUM, [key, 0x00]);
        let payload = self.transact(Target::Headset, &packet, &what, READ_ATTEMPTS, |p| {
            (p.kind == Kind::Response && p.id == cmd::GET_ENUM && p.payload.first() == Some(&key))
                .then(|| Ok(p.payload.clone()))
        })?;
        // <key> 00 <status> <value>
        match payload.as_slice() {
            [_, _, 0, value, ..] => Ok(*value),
            [_, _, status, ..] if *status != 0 => Err(Error::Refused { what, status: *status }),
            _ => Err(protocol(&what, &payload)),
        }
    }

    /// Writes one `HOSTAUDIO_MMI` enum setting on the headset.
    pub fn set_enum(&mut self, key: u8, value: u8) -> Result<()> {
        let what = format!("write setting 0x{key:02x}");
        let packet = Packet::request(cmd::SET_ENUM, [key, 0x00, value]);
        let payload = self.transact(Target::Headset, &packet, &what, 1, |p| {
            (p.kind == Kind::Response && p.id == cmd::SET_ENUM && p.payload.first() == Some(&key))
                .then(|| Ok(p.payload.clone()))
        })?;
        // <key> 00 <status>
        match payload.as_slice() {
            [_, _, 0, ..] => Ok(()),
            [_, _, status, ..] => Err(Error::Refused { what, status: *status }),
            _ => Err(protocol(&what, &payload)),
        }
    }

    /// Reads one `MMI_COMMON_CONFIG` parameter from the headset; values may be several bytes.
    pub fn get_config(&mut self, param: u8) -> Result<Vec<u8>> {
        let what = format!("read parameter 0x{param:02x}");
        let packet = Packet::request(cmd::GET_CONFIG, [param, 0x00]);
        let payload = self.transact(Target::Headset, &packet, &what, READ_ATTEMPTS, |p| {
            (p.kind == Kind::Response && p.id == cmd::GET_CONFIG && p.payload.get(1) == Some(&param))
                .then(|| Ok(p.payload.clone()))
        })?;
        // <status> <param> 00 <value ...>
        match payload.as_slice() {
            [0, _, _, value @ ..] if !value.is_empty() => Ok(value.to_vec()),
            [status, ..] if *status != 0 => Err(Error::Refused { what, status: *status }),
            _ => Err(protocol(&what, &payload)),
        }
    }

    /// Writes one `MMI_COMMON_CONFIG` parameter on the headset.
    pub fn set_config(&mut self, param: u8, value: &[u8]) -> Result<()> {
        let what = format!("write parameter 0x{param:02x}");
        let mut body = vec![param, 0x00];
        body.extend_from_slice(value);
        let packet = Packet::request(cmd::SET_CONFIG, body);
        let payload = self.transact(Target::Headset, &packet, &what, 1, |p| {
            (p.kind == Kind::Response && p.id == cmd::SET_CONFIG && p.payload.get(1) == Some(&param))
                .then(|| Ok(p.payload.clone()))
        })?;
        // <status> <param> 00
        match payload.as_slice() {
            [0, ..] => Ok(()),
            [status, ..] => Err(Error::Refused { what, status: *status }),
            [] => Err(protocol(&what, &payload)),
        }
    }

    /// Reads a whole NVKEY record from the headset.
    pub fn read_nvkey(&mut self, key: u16) -> Result<Vec<u8>> {
        let what = format!("read NVKEY 0x{key:04X}");
        let mut body = key.to_le_bytes().to_vec();
        body.extend_from_slice(&1000u16.to_le_bytes());
        let packet = Packet::request(cmd::NVKEY_READ, body);
        let key_bytes = key.to_le_bytes();
        let payload = self.transact(Target::Headset, &packet, &what, READ_ATTEMPTS, |p| {
            (p.kind == Kind::Response && p.id == cmd::NVKEY_READ && p.payload.get(1..3) == Some(&key_bytes[..]))
                .then(|| Ok(p.payload.clone()))
        })?;
        // <status> <key le16> <length le16> <data ...>
        match payload.as_slice() {
            [0, _, _, l0, l1, data @ ..] if data.len() == u16::from_le_bytes([*l0, *l1]) as usize => Ok(data.to_vec()),
            [status, ..] if *status != 0 => Err(Error::Refused { what, status: *status }),
            _ => Err(protocol(&what, &payload)),
        }
    }

    /// Asks whether a record of `size` bytes fits in the headset's NVKEY storage, as Airoha's
    /// SDK does before its EQ writes. Unlike other commands a non-zero reply means yes
    /// (`PeqStageReclaimNvkey`); firmware research (maxwell-peq) found it only reads capacity
    /// counters.
    pub fn reclaim_nvkey(&mut self, size: usize) -> Result<()> {
        let what = format!("check room for {size} bytes of NVKEY storage");
        let size16 = u16::try_from(size).map_err(|_| Error::InvalidInput(format!("{what}: too large")))?;
        let packet = Packet::request(cmd::NVKEY_RECLAIM, size16.to_le_bytes());
        let payload = self.transact(Target::Headset, &packet, &what, 1, |p| {
            (p.kind == Kind::Response && p.id == cmd::NVKEY_RECLAIM).then(|| Ok(p.payload.clone()))
        })?;
        match payload.first() {
            Some(0) => Err(Error::NoRoom { size }),
            Some(_) => Ok(()),
            None => Err(protocol(&what, &payload)),
        }
    }

    /// Writes a whole NVKEY record on the headset.
    pub fn write_nvkey(&mut self, key: u16, data: &[u8]) -> Result<()> {
        let what = format!("write NVKEY 0x{key:04X}");
        if data.len() > Packet::MAX_PAYLOAD - 2 {
            return Err(Error::InvalidInput(format!("{what}: {} bytes is too large", data.len())));
        }
        let mut body = key.to_le_bytes().to_vec();
        body.extend_from_slice(data);
        let packet = Packet::request(cmd::NVKEY_WRITE, body);
        // Flash writes of the 844-byte EQ record take noticeably longer than other commands.
        let saved = self.timeout;
        self.timeout = self.timeout.max(Duration::from_secs(6));
        let reply = self.transact(Target::Headset, &packet, &what, 1, |p| {
            (p.kind == Kind::Response && p.id == cmd::NVKEY_WRITE).then(|| Ok(p.payload.clone()))
        });
        self.timeout = saved;
        let payload = reply?;
        // <status> <key le16>
        match payload.as_slice() {
            [0, k0, k1, ..] if u16::from_le_bytes([*k0, *k1]) == key => Ok(()),
            [0, ..] | [] => Err(protocol(&what, &payload)),
            [status, ..] => Err(Error::Refused { what, status: *status }),
        }
    }

    /// Sends any packet and collects every packet that arrives on its route within `listen`.
    pub fn raw(&mut self, target: Target, packet: &Packet, listen: Duration) -> Result<Vec<Packet>> {
        let route = self.route(target)?;
        self.exclusive(|m| {
            m.drain()?;
            m.send(target, packet)?;
            let mut seen = Vec::new();
            m.await_reply::<()>(route, listen, &mut |p| {
                seen.push(p.clone());
                None
            })?;
            Ok(seen)
        })
    }
}

fn protocol(what: &str, payload: &[u8]) -> Error {
    Error::Protocol { what: what.to_string(), detail: format!("payload [{}]", race::hex(payload)) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Sim, simulated};

    #[test]
    fn battery_waits_for_the_indication() {
        let (sim, mut m) = simulated();
        sim.lock().unwrap().battery = 73;
        assert_eq!(m.battery().unwrap(), 73);
    }

    #[test]
    fn battery_error_ack_fails_fast() {
        let (sim, mut m) = simulated();
        sim.lock().unwrap().battery_status = 2;
        assert!(matches!(m.battery(), Err(Error::Refused { status: 2, .. })));
        assert_eq!(sim.lock().unwrap().sent.len(), 1, "a refusal is final, not retried");
    }

    #[test]
    fn firmware_version_goes_to_the_right_chip() {
        let (sim, mut m) = simulated();
        sim.lock().unwrap().dongle_firmware = "1.0.17".into();
        assert_eq!(m.firmware_version(Target::Dongle).unwrap(), "1.0.17");
        assert_eq!(m.firmware_version(Target::Headset).unwrap(), Sim::default().headset_firmware);
    }

    #[test]
    fn a_reply_on_the_other_route_is_not_taken() {
        let (sim, mut m) = simulated();
        // The dongle answers the headset's question: it must not count as the headset's answer.
        sim.lock().unwrap().answer_on_wrong_route = true;
        assert!(m.firmware_version(Target::Headset).unwrap_err().is_timeout());
    }

    #[test]
    fn get_enum_skips_replies_for_other_keys() {
        let (sim, mut m) = simulated();
        sim.lock().unwrap().decoy_replies = true;
        sim.lock().unwrap().enums.insert(0x2D, 0x1F);
        assert_eq!(m.get_enum(0x2D).unwrap(), 0x1F);
    }

    #[test]
    fn stale_input_is_drained_before_a_request() {
        let (sim, mut m) = simulated();
        sim.lock().unwrap().enums.insert(0x2C, 5);
        // A leftover reply for the same key with another value sits in the input queue.
        sim.lock().unwrap().queue_stale(Kind::Response, cmd::GET_ENUM, &[0x2C, 0, 0, 99]);
        assert_eq!(m.get_enum(0x2C).unwrap(), 5);
    }

    #[test]
    fn writes_are_never_retried() {
        let (sim, mut m) = simulated();
        sim.lock().unwrap().headset_on = false;
        let err = m.set_enum(0x2C, 5).unwrap_err();
        assert!(matches!(err, Error::Timeout { write: true, .. }));
        assert!(err.to_string().contains("may or may not have been applied"));
        assert_eq!(sim.lock().unwrap().sent.len(), 1);
        assert!(matches!(m.get_enum(0x2C), Err(Error::Timeout { write: false, .. })));
        assert_eq!(sim.lock().unwrap().sent.len(), 1 + READ_ATTEMPTS as usize);
    }

    #[test]
    fn config_values_can_be_long() {
        let (sim, mut m) = simulated();
        sim.lock().unwrap().configs.insert(0x01, vec![1, 0, 0x58, 0x02, 1, 0, 0x58, 0x02]);
        assert_eq!(m.get_config(0x01).unwrap(), [1, 0, 0x58, 0x02, 1, 0, 0x58, 0x02]);
    }

    #[test]
    fn set_config_ignores_replies_for_another_parameter() {
        let (sim, mut m) = simulated();
        sim.lock().unwrap().decoy_replies = true;
        m.set_config(0x0B, &[12]).unwrap();
        assert_eq!(sim.lock().unwrap().configs[&0x0B], [12]);
    }

    #[test]
    fn nvkey_round_trip_spans_many_reports() {
        let (_sim, mut m) = simulated();
        let data: Vec<u8> = (0..844u32).map(|i| (i * 7) as u8).collect();
        m.write_nvkey(0xE42C, &data).unwrap();
        assert_eq!(m.read_nvkey(0xE42C).unwrap(), data);
    }

    #[test]
    fn busy_when_another_holder_keeps_the_lock() {
        let (sim, mut m) = simulated();
        sim.lock().unwrap().locked_elsewhere = true;
        assert!(matches!(m.battery(), Err(Error::Busy)));
        assert!(sim.lock().unwrap().sent.is_empty());
    }

    #[test]
    fn exclusive_scopes_nest_and_release() {
        let (sim, mut m) = simulated();
        m.exclusive(|m| {
            m.battery()?;
            m.exclusive(|m| m.battery())?;
            assert_eq!(sim.lock().unwrap().lock_count, 1, "nested scopes share one lock");
            Ok(())
        })
        .unwrap();
        assert!(!sim.lock().unwrap().held);
    }

    #[test]
    fn unplugging_is_reported_as_disconnected() {
        let (sim, mut m) = simulated();
        sim.lock().unwrap().unplugged = true;
        let err = m.battery().unwrap_err();
        assert!(matches!(err, Error::Disconnected) && err.is_fatal());
    }

    #[test]
    fn long_packets_are_paced() {
        let (sim, mut m) = simulated();
        m.report_gap = Duration::from_millis(20);
        let data = vec![0u8; 844]; // 852-byte packet: 15 reports, 14 gaps
        let start = Instant::now();
        m.write_nvkey(0xE42F, &data).unwrap();
        assert!(start.elapsed() >= Duration::from_millis(14 * 20), "{:?}", start.elapsed());
        assert_eq!(sim.lock().unwrap().nvkeys[&0xE42F], data);
        // A one-report request is not slowed down.
        let start = Instant::now();
        m.battery().unwrap();
        assert!(start.elapsed() < Duration::from_millis(20));
    }

    #[test]
    fn direct_link_has_no_dongle() {
        let (_sim, m) = simulated();
        let mut m = Maxwell::new(m.transport, Link::Direct);
        assert!(matches!(m.firmware_version(Target::Dongle), Err(Error::NoDongle)));
    }
}
