//! USB HID transport for the Maxwell dongle (and the headset on a USB-C cable).
//!
//! The control interface declares vendor usage page `0xFF13` with output report `0x06` and
//! input report `0x07`, each 61 bytes after the report id. Its interface number varies by model
//! and by whether the headset is on, so nodes are matched on the usage page instead.
//!
//! ```text
//! 06 <len> <route> <RACE bytes ...>   host -> device, SET_REPORT (there is no interrupt OUT)
//! 07 <len> <route> <RACE bytes ...>   device -> host, polled with GET_REPORT
//! ```
//!
//! `len` counts the valid RACE bytes (at most 59); the rest is padding. `route` is `0x00` for
//! the device the cable plugs into and `0x80` to relay through the dongle to the headset;
//! replies carry the route of their request. An input report with `len == 0` means "nothing
//! new". Audeze's Android app frames these the same way (`MaxwellDongleManagerImpl`).

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::thread::sleep;
use std::time::{Duration, Instant};

pub const VENDOR_AUDEZE: u16 = 0x3329;
pub const REPORT_LEN: usize = 62;
pub const REPORT_ID_OUT: u8 = 0x06;
pub const REPORT_ID_IN: u8 = 0x07;
/// RACE bytes per report: 62 minus report id, length and route.
pub const CHUNK_MAX: usize = REPORT_LEN - 3;

pub const ROUTE_LOCAL: u8 = 0x00;
pub const ROUTE_RELAY: u8 = 0x80;

/// `Usage Page (Vendor 0xFF13)` as it appears in the report descriptor.
const VENDOR_USAGE_PAGE_ITEM: [u8; 3] = [0x06, 0x13, 0xFF];

pub type Report = [u8; REPORT_LEN];

/// What sits at the other end of the cable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Link {
    /// A wireless dongle: the headset is reached by relaying (route `0x80`).
    Dongle,
    /// The headset itself on a USB-C cable.
    Direct,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Generation {
    Maxwell,
    Maxwell2,
}

/// A known product id.
#[derive(Clone, Copy, Debug)]
pub struct Product {
    pub id: u16,
    pub name: &'static str,
    pub generation: Generation,
    pub link: Link,
}

/// Product ids from Audeze's Android app (`MaxwellDongleKt`), HeadsetControl and audezeforlinux.
pub const PRODUCTS: &[Product] = &[
    Product { id: 0x4B19, name: "Maxwell (PlayStation dongle)", generation: Generation::Maxwell, link: Link::Dongle },
    Product { id: 0x4B18, name: "Maxwell (Xbox dongle)", generation: Generation::Maxwell, link: Link::Dongle },
    Product { id: 0x4B1A, name: "Maxwell (PlayStation, USB-C)", generation: Generation::Maxwell, link: Link::Direct },
    Product { id: 0x4B1E, name: "Maxwell (Xbox, USB-C)", generation: Generation::Maxwell, link: Link::Direct },
    Product {
        id: 0x4B29,
        name: "Maxwell 2 (PlayStation dongle)",
        generation: Generation::Maxwell2,
        link: Link::Dongle,
    },
    Product { id: 0x4B28, name: "Maxwell 2 (Xbox dongle)", generation: Generation::Maxwell2, link: Link::Dongle },
    Product { id: 0x4B2A, name: "Maxwell 2 (USB-C)", generation: Generation::Maxwell2, link: Link::Direct },
    Product { id: 0x4B2E, name: "Maxwell 2 (Xbox, USB-C)", generation: Generation::Maxwell2, link: Link::Direct },
    Product {
        id: 0x4BA9,
        name: "Maxwell 2 ANC (PlayStation dongle)",
        generation: Generation::Maxwell2,
        link: Link::Dongle,
    },
    Product { id: 0x4BA8, name: "Maxwell 2 ANC (Xbox dongle)", generation: Generation::Maxwell2, link: Link::Dongle },
];

pub fn product(id: u16) -> Option<&'static Product> {
    PRODUCTS.iter().find(|p| p.id == id)
}

/// A hidraw node that speaks the Maxwell control protocol.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceInfo {
    pub path: PathBuf,
    pub product_id: u16,
    pub name: String,
    /// `None` for a product id not in [`PRODUCTS`].
    pub generation: Option<Generation>,
    /// For unknown product ids this is a guess ([`Link::Dongle`]).
    pub link: Link,
    /// The USB interface, e.g. `5-2.4.4:1.0`.
    pub interface: Option<String>,
}

impl DeviceInfo {
    pub fn is_known(&self) -> bool {
        self.generation.is_some()
    }
}

/// Finds every Audeze control node, ordered by hidraw number.
pub fn enumerate() -> io::Result<Vec<DeviceInfo>> {
    let mut found = Vec::new();
    let entries = match fs::read_dir("/sys/class/hidraw") {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(found),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(info) = probe_sysfs(&entry.path(), Path::new("/dev").join(&name))? {
            found.push(info);
        }
    }
    found.sort_by_key(|d| hidraw_number(&d.path));
    Ok(found)
}

/// Describes the node at `dev` (a `/dev/hidrawN` path or a link to one), if it is an Audeze
/// control node.
pub fn describe(dev: &Path) -> io::Result<Option<DeviceInfo>> {
    let dev = &fs::canonicalize(dev).map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", dev.display())))?;
    let name = dev.file_name().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "not a hidraw path"))?;
    probe_sysfs(&Path::new("/sys/class/hidraw").join(name), dev.to_path_buf())
}

fn hidraw_number(path: &Path) -> u32 {
    path.file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_prefix("hidraw"))
        .and_then(|n| n.parse().ok())
        .unwrap_or(u32::MAX)
}

fn probe_sysfs(sys: &Path, dev: PathBuf) -> io::Result<Option<DeviceInfo>> {
    let uevent = match fs::read_to_string(sys.join("device/uevent")) {
        Ok(s) => s,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let Some((vendor, product_id)) = parse_hid_id(&uevent) else {
        return Ok(None);
    };
    if vendor != VENDOR_AUDEZE {
        return Ok(None);
    }
    let descriptor = fs::read(sys.join("device/report_descriptor")).unwrap_or_default();
    if !descriptor.windows(3).any(|w| w == VENDOR_USAGE_PAGE_ITEM) {
        return Ok(None);
    }
    let hid_name = uevent.lines().find_map(|l| l.strip_prefix("HID_NAME=")).unwrap_or("Audeze device").to_string();
    let known = product(product_id);
    // The HID device's parent is the USB interface (e.g. 5-2.4.4:1.0).
    let interface = fs::canonicalize(sys.join("device"))
        .ok()
        .and_then(|p| p.parent().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()));
    Ok(Some(DeviceInfo {
        path: dev,
        product_id,
        name: known.map_or(hid_name, |p| p.name.to_string()),
        generation: known.map(|p| p.generation),
        // An unknown id is most likely a newer dongle: relaying is what reaches a headset.
        link: known.map_or(Link::Dongle, |p| p.link),
        interface,
    }))
}

/// Parses `HID_ID=0003:00003329:00004B19` into (vendor, product).
fn parse_hid_id(uevent: &str) -> Option<(u16, u16)> {
    let id = uevent.lines().find_map(|l| l.strip_prefix("HID_ID="))?;
    let mut parts = id.split(':');
    let _bus = parts.next()?;
    let vendor = u32::from_str_radix(parts.next()?, 16).ok()?;
    let product = u32::from_str_radix(parts.next()?, 16).ok()?;
    Some((u16::try_from(vendor).ok()?, u16::try_from(product).ok()?))
}

/// Splits a RACE packet into output reports.
pub fn frame(route: u8, packet: &[u8]) -> Vec<Report> {
    packet
        .chunks(CHUNK_MAX)
        .map(|chunk| {
            let mut r = [0u8; REPORT_LEN];
            r[0] = REPORT_ID_OUT;
            r[1] = chunk.len() as u8;
            r[2] = route;
            r[3..3 + chunk.len()].copy_from_slice(chunk);
            r
        })
        .collect()
}

/// The route and valid RACE bytes of an input report; the bytes are empty when the report
/// carries nothing.
pub fn fragment(report: &Report) -> io::Result<(u8, &[u8])> {
    if report[0] != REPORT_ID_IN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unexpected input report id 0x{:02x}", report[0]),
        ));
    }
    let len = (report[1] as usize).min(CHUNK_MAX);
    Ok((report[2], &report[3..3 + len]))
}

/// Sends output reports and polls input reports.
pub trait Transport {
    fn write_report(&mut self, report: &Report) -> io::Result<()>;
    /// One GET_REPORT for input report `0x07`.
    fn read_report(&mut self) -> io::Result<Report>;
    /// Takes exclusive use of the device, waiting up to `timeout`. Returns `Ok(false)` if
    /// another user still holds it then. The default has nothing to lock.
    fn lock(&mut self, _timeout: Duration) -> io::Result<bool> {
        Ok(true)
    }
    fn unlock(&mut self) {}
}

/// A `/dev/hidrawN` node.
///
/// Requests and replies carry no sequence numbers, so two programs polling the same node would
/// steal each other's replies. [`Transport::lock`] takes an advisory `flock` on the node; every
/// program built on this crate honours it. Programs that don't (HeadsetControl, Audeze's own
/// software in a VM) can still interfere.
pub struct Hidraw {
    file: File,
}

/// `HIDIOCGINPUT(len)`: `_IOC(_IOC_READ | _IOC_WRITE, 'H', 0x0A, len)`. Same value on every
/// Linux architecture for sizes below 8 KiB.
const fn hidiocginput(len: usize) -> u64 {
    (3 << 30) | ((len as u64) << 16) | ((b'H' as u64) << 8) | 0x0A
}

impl Hidraw {
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(true).open(path).map_err(|e| {
            let hint = if e.kind() == io::ErrorKind::PermissionDenied {
                " (install the udev rule, then replug the dongle)"
            } else {
                ""
            };
            io::Error::new(e.kind(), format!("{}: {e}{hint}", path.display()))
        })?;
        Ok(Hidraw { file })
    }
}

impl Transport for Hidraw {
    fn write_report(&mut self, report: &Report) -> io::Result<()> {
        let n = self.file.write(report)?;
        if n != REPORT_LEN {
            return Err(io::Error::new(io::ErrorKind::WriteZero, format!("short HID write ({n} bytes)")));
        }
        Ok(())
    }

    fn read_report(&mut self) -> io::Result<Report> {
        let mut report = [0u8; REPORT_LEN];
        report[0] = REPORT_ID_IN;
        // SAFETY: the buffer is REPORT_LEN bytes, the size encoded in the request.
        let rc = unsafe { libc::ioctl(self.file.as_raw_fd(), hidiocginput(REPORT_LEN) as _, report.as_mut_ptr()) };
        if rc < 0 {
            let e = io::Error::last_os_error();
            return Err(match e.raw_os_error() {
                Some(libc::ENOTTY | libc::EINVAL) => {
                    io::Error::new(e.kind(), format!("HIDIOCGINPUT failed ({e}); Linux 5.11 or newer is required"))
                }
                _ => e,
            });
        }
        Ok(report)
    }

    fn lock(&mut self, timeout: Duration) -> io::Result<bool> {
        let deadline = Instant::now() + timeout;
        loop {
            // SAFETY: flock on a file descriptor we own.
            if unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Ok(true);
            }
            let e = io::Error::last_os_error();
            if e.raw_os_error() != Some(libc::EWOULDBLOCK) {
                return Err(e);
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
            sleep(Duration::from_millis(20));
        }
    }

    fn unlock(&mut self) {
        // SAFETY: as above. Unlocking cannot meaningfully fail on a valid descriptor.
        unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ioctl_number_matches_the_kernel_macro() {
        // HIDIOCGINPUT(62) as computed by <linux/hidraw.h>.
        assert_eq!(hidiocginput(62), 0xC03E_480A);
    }

    #[test]
    fn frames_like_the_android_app() {
        let packet = [0x05, 0x5A, 0x03, 0x00, 0x07, 0x1C, 0x00];
        let reports = frame(ROUTE_RELAY, &packet);
        assert_eq!(reports.len(), 1);
        assert_eq!(&reports[0][..10], &[0x06, 7, 0x80, 0x05, 0x5A, 0x03, 0x00, 0x07, 0x1C, 0x00]);
        assert!(reports[0][10..].iter().all(|&b| b == 0));
    }

    #[test]
    fn splits_long_packets() {
        let packet: Vec<u8> = (0..130u8).collect();
        let reports = frame(ROUTE_LOCAL, &packet);
        assert_eq!(reports.iter().map(|r| r[1]).collect::<Vec<_>>(), vec![59, 59, 12]);
        let joined: Vec<u8> = reports.iter().flat_map(|r| r[3..3 + r[1] as usize].to_vec()).collect();
        assert_eq!(joined, packet);
    }

    #[test]
    fn parses_uevent_ids() {
        let ue = "DRIVER=hid-generic\nHID_ID=0003:00003329:00004B19\nHID_NAME=Audeze LLC Audeze Maxwell Dongle\n";
        assert_eq!(parse_hid_id(ue), Some((0x3329, 0x4B19)));
        assert_eq!(parse_hid_id("HID_NAME=x"), None);
        assert_eq!(parse_hid_id("HID_ID=0003:00013329:00004B19"), None);
    }

    #[test]
    fn input_reports() {
        let mut r = [0u8; REPORT_LEN];
        r[0] = REPORT_ID_IN;
        assert_eq!(fragment(&r).unwrap(), (0, &[][..]));
        r[1] = 2;
        r[2] = ROUTE_RELAY;
        r[3] = 0xAA;
        r[4] = 0xBB;
        assert_eq!(fragment(&r).unwrap(), (ROUTE_RELAY, &[0xAA, 0xBB][..]));
        r[1] = 0xFF; // an impossible length is clamped, not trusted
        assert_eq!(fragment(&r).unwrap().1.len(), CHUNK_MAX);
        r[0] = 0x0C;
        assert!(fragment(&r).is_err());
    }

    #[test]
    fn hidraw_lock_excludes_a_second_opener() {
        // Any file works for flock; a hidraw node is not needed to test the locking logic.
        let path = std::env::temp_dir().join(format!("audezectl-lock-test-{}", std::process::id()));
        std::fs::write(&path, b"").unwrap();
        let mut a = Hidraw { file: OpenOptions::new().read(true).write(true).open(&path).unwrap() };
        let mut b = Hidraw { file: OpenOptions::new().read(true).write(true).open(&path).unwrap() };
        assert!(a.lock(Duration::ZERO).unwrap());
        assert!(!b.lock(Duration::from_millis(30)).unwrap());
        a.unlock();
        assert!(b.lock(Duration::ZERO).unwrap());
        std::fs::remove_file(&path).unwrap();
    }
}
