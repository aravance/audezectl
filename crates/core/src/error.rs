use std::io;

use crate::device::Target;
use crate::settings::Setting;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: io::Error,
    },
    /// The device went away (unplugged, or re-enumerated after the headset was switched on or off).
    #[error("the device was disconnected")]
    Disconnected,
    /// Another program holds the device lock for longer than the lock timeout.
    #[error("the device is busy: another program is using it")]
    Busy,
    /// The dongle does not answer even for itself; it needs replugging.
    #[error("the dongle does not answer, not even for itself; unplug it and plug it back in")]
    DongleUnresponsive,
    #[error("no reply to {what} within {ms} ms; {}", timeout_hint(*.target, *.write))]
    Timeout { what: String, ms: u128, target: Target, write: bool },
    #[error("{what}: refused by the device (status 0x{status:02x})")]
    Refused { what: String, status: u8 },
    #[error("{what}: unexpected reply: {detail}")]
    Protocol { what: String, detail: String },
    #[error("{0}")]
    InvalidInput(String),
    #[error("{0} is read only")]
    ReadOnly(Setting),
    #[error("the headset is connected directly over USB; there is no dongle to ask")]
    NoDongle,
    #[error("the headset has no room for {size} more bytes of settings")]
    NoRoom { size: usize },
    /// The headset's EQ storage is not laid out as expected, so writing to it is refused.
    #[error("refusing to write EQ: {0}")]
    UnexpectedLayout(String),
    /// A write was accepted but reading it back shows something else.
    #[error("{what}: wrote {wanted} but the headset reports {got}")]
    Mismatch { what: String, wanted: String, got: String },
    /// An operation failed, and so did undoing what it had already changed.
    #[error("{cause}; undoing the change failed too: {cleanup}")]
    CleanupFailed { cause: Box<Error>, cleanup: Box<Error> },
}

fn timeout_hint(target: Target, write: bool) -> &'static str {
    match (target, write) {
        (_, true) => "the change may or may not have been applied: read the setting back to check",
        (Target::Dongle, false) => "the dongle is not answering; unplug it and plug it back in",
        (Target::Headset, false) => {
            "is the headset switched on and in range? (a dongle that stops answering everything must be replugged)"
        }
    }
}

impl Error {
    pub(crate) fn io(context: impl Into<String>, source: io::Error) -> Self {
        match source.raw_os_error() {
            Some(libc::ENODEV | libc::ENXIO | libc::ESHUTDOWN) => Error::Disconnected,
            _ => Error::Io { context: context.into(), source },
        }
    }

    /// True when the headset (not the dongle or the link) failed to answer in time.
    pub fn is_timeout(&self) -> bool {
        matches!(self, Error::Timeout { .. })
    }

    /// True when the device handle is no longer usable and must be reopened.
    pub fn is_fatal(&self) -> bool {
        matches!(self, Error::Disconnected | Error::Io { .. } | Error::DongleUnresponsive)
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::io("I/O error", e)
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;
