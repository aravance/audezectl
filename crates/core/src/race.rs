//! Airoha RACE packets.
//!
//! Every RACE packet is `<head> <kind> <len lo> <len hi> <id lo> <id hi> <payload...>`, where
//! `len` counts the id and the payload. The head is `0x05` for ordinary commands and `0x15`
//! for the firmware-update family. On the Maxwell the packets travel as a byte stream that is
//! cut into HID reports (see [`crate::hid`]): one report may carry several packets, and one
//! packet may span several reports, so incoming bytes go through a [`Reassembler`].

use std::fmt::{self, Write as _};

/// Head byte of ordinary RACE packets.
pub const HEAD: u8 = 0x05;
/// Head byte of firmware-update (FOTA) packets.
pub const HEAD_FOTA: u8 = 0x15;

/// Largest `len` field the reassembler accepts. The largest real packet is the reply to a
/// 1000-byte NVKEY read (`len` 1007); a larger value means a stray byte looked like a header,
/// and waiting for that many bytes would swallow the replies behind it.
const MAX_LEN: usize = 1040;

/// The second byte of a packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    /// Host request that expects a response (`0x5A`).
    Request,
    /// Synchronous response to a request (`0x5B`).
    Response,
    /// Host request without a response, or a device notification (`0x5C`).
    Command,
    /// Asynchronous indication from the device (`0x5D`).
    Indication,
}

impl Kind {
    pub fn to_byte(self) -> u8 {
        match self {
            Kind::Request => 0x5A,
            Kind::Response => 0x5B,
            Kind::Command => 0x5C,
            Kind::Indication => 0x5D,
        }
    }

    pub fn from_byte(b: u8) -> Option<Self> {
        match b {
            0x5A => Some(Kind::Request),
            0x5B => Some(Kind::Response),
            0x5C => Some(Kind::Command),
            0x5D => Some(Kind::Indication),
            _ => None,
        }
    }
}

/// One RACE packet.
#[derive(Clone, PartialEq, Eq)]
pub struct Packet {
    pub head: u8,
    pub kind: Kind,
    pub id: u16,
    pub payload: Vec<u8>,
}

impl Packet {
    /// The largest payload a packet can carry.
    pub const MAX_PAYLOAD: usize = u16::MAX as usize - 2;

    /// A request (`05 5A`) for command `id`.
    ///
    /// # Panics
    /// If the payload is longer than [`Packet::MAX_PAYLOAD`].
    pub fn request(id: u16, payload: impl Into<Vec<u8>>) -> Self {
        let payload = payload.into();
        assert!(payload.len() <= Self::MAX_PAYLOAD, "RACE payload too long");
        Packet { head: HEAD, kind: Kind::Request, id, payload }
    }

    /// The packet's bytes, ready to be split into HID reports.
    pub fn encode(&self) -> Vec<u8> {
        let len = (self.payload.len() + 2) as u16; // bounded by `request`'s assertion
        let mut out = Vec::with_capacity(6 + self.payload.len());
        out.push(self.head);
        out.push(self.kind.to_byte());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&self.id.to_le_bytes());
        out.extend_from_slice(&self.payload);
        out
    }

    /// Parses exactly one packet; trailing bytes are an error.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let mut r = Reassembler::default();
        r.push(bytes);
        let p = r.next_packet()?;
        (r.pending() == 0).then_some(p)
    }
}

impl fmt::Debug for Packet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex(&self.encode()))
    }
}

/// Turns the bytes of consecutive HID reports back into packets.
#[derive(Default, Debug)]
pub struct Reassembler {
    buf: Vec<u8>,
}

impl Reassembler {
    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    pub fn clear(&mut self) {
        self.buf.clear();
    }

    /// Bytes received but not yet part of a whole packet.
    pub fn pending(&self) -> usize {
        self.buf.len()
    }

    /// Returns the next whole packet, if one has arrived.
    ///
    /// Bytes that cannot start a packet are skipped up to the next possible head byte, the way
    /// Audeze's app scans for the next `05 5B` / `05 5D` header.
    pub fn next_packet(&mut self) -> Option<Packet> {
        loop {
            if self.buf.len() < 6 {
                return None;
            }
            let kind = Kind::from_byte(self.buf[1]);
            let len = u16::from_le_bytes([self.buf[2], self.buf[3]]) as usize;
            let plausible = matches!(self.buf[0], HEAD | HEAD_FOTA) && kind.is_some() && (2..=MAX_LEN).contains(&len);
            if !plausible {
                let next =
                    self.buf[1..].iter().position(|&b| matches!(b, HEAD | HEAD_FOTA)).map_or(self.buf.len(), |p| p + 1);
                self.buf.drain(..next);
                continue;
            }
            let total = len + 4;
            if self.buf.len() < total {
                return None;
            }
            let packet = Packet {
                head: self.buf[0],
                kind: kind.expect("checked above"),
                id: u16::from_le_bytes([self.buf[4], self.buf[5]]),
                payload: self.buf[6..total].to_vec(),
            };
            self.buf.drain(..total);
            return Some(packet);
        }
    }
}

/// Space-separated lowercase hex: `05 5a 03`.
pub fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 3);
    for (i, b) in bytes.iter().enumerate() {
        if i > 0 {
            s.push(' ');
        }
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// Unseparated lowercase hex: `055a03`.
pub fn hex_compact(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// Parses hex bytes. Whitespace, `:`, `-` and `,` separate bytes; each word may start with `0x`.
pub fn parse_hex(text: &str) -> Option<Vec<u8>> {
    let mut digits = Vec::new();
    for word in text.split(|c: char| c.is_whitespace() || matches!(c, ':' | '-' | ',')) {
        let word = word.strip_prefix("0x").or_else(|| word.strip_prefix("0X")).unwrap_or(word);
        for c in word.chars() {
            digits.push(c.to_digit(16)? as u8);
        }
    }
    if digits.len() % 2 != 0 {
        return None;
    }
    Some(digits.as_chunks::<2>().0.iter().map(|d| (d[0] << 4) | d[1]).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_battery_request() {
        let p = Packet::request(0x0CD6, [0x00]);
        assert_eq!(p.encode(), [0x05, 0x5A, 0x03, 0x00, 0xD6, 0x0C, 0x00]);
    }

    #[test]
    fn encodes_like_the_app() {
        // createAirohaCmdSettings("0400", "0109", "2C00"): "055A" + "0400" + "0109" + "2C00"
        let p = Packet::request(0x0901, [0x2C, 0x00]);
        assert_eq!(p.encode(), parse_hex("055A 0400 0109 2C00").unwrap());
    }

    #[test]
    fn reassembles_split_and_joined_packets() {
        let a = parse_hex("05 5B 03 00 D6 0C 00").unwrap();
        let b = parse_hex("05 5D 05 00 D6 0C 00 00 4B").unwrap();
        let stream: Vec<u8> = a.iter().chain(b.iter()).copied().collect();
        let mut r = Reassembler::default();
        r.push(&stream[..4]);
        assert!(r.next_packet().is_none());
        r.push(&stream[4..10]);
        let p = r.next_packet().unwrap();
        assert_eq!((p.kind, p.id, p.payload.as_slice()), (Kind::Response, 0x0CD6, &[0u8][..]));
        assert!(r.next_packet().is_none());
        r.push(&stream[10..]);
        let p = r.next_packet().unwrap();
        assert_eq!((p.kind, p.payload.as_slice()), (Kind::Indication, &[0, 0, 0x4B][..]));
        assert_eq!(r.pending(), 0);
    }

    #[test]
    fn skips_garbage_before_a_header() {
        let mut r = Reassembler::default();
        r.push(&parse_hex("00 ff 05 05 5B 04 00 01 09 2C 00").unwrap());
        let p = r.next_packet().unwrap();
        assert_eq!((p.id, p.payload.as_slice()), (0x0901, &[0x2C, 0x00][..]));
        assert_eq!(r.pending(), 0);
    }

    #[test]
    fn a_stray_header_with_a_huge_length_is_skipped() {
        // 05 5D ff 7f claims 32 KiB; the real packet right behind it must still come out.
        let mut r = Reassembler::default();
        r.push(&parse_hex("05 5D ff 7f 05 5B 03 00 D6 0C 00").unwrap());
        assert_eq!(r.next_packet().unwrap().id, 0x0CD6);
    }

    #[test]
    fn decode_rejects_trailing_bytes() {
        assert!(Packet::decode(&parse_hex("05 5B 03 00 D6 0C 00").unwrap()).is_some());
        assert!(Packet::decode(&parse_hex("05 5B 03 00 D6 0C 00 00").unwrap()).is_none());
    }

    #[test]
    fn parses_hex_with_separators() {
        assert_eq!(parse_hex("05 5a:03-00 0xD6,0X0c").unwrap(), vec![5, 0x5A, 3, 0, 0xD6, 0x0C]);
        assert_eq!(parse_hex("").unwrap(), Vec::<u8>::new());
        assert!(parse_hex("123").is_none());
        assert!(parse_hex("zz").is_none());
        assert!(parse_hex("aéb").is_none()); // non-ASCII must not panic
    }

    #[test]
    fn hex_formats() {
        assert_eq!(hex(&[5, 0x5A, 0]), "05 5a 00");
        assert_eq!(hex_compact(&[5, 0x5A, 0]), "055a00");
    }
}
