//! Talk to Audeze Maxwell headsets over their USB HID control interface.
//!
//! Layers, bottom up:
//!
//! * [`hid`]: finds the control node, moves 62-byte HID reports, locks the device;
//! * [`race`]: Airoha RACE packets and their reassembly from reports;
//! * [`device`]: request/reply matching and the raw commands ([`Maxwell`]);
//! * [`settings`] and [`eq`]: typed settings and custom EQ presets;
//! * [`status`]: everything at once, as a status screen or tray shows it.
//!
//! ```no_run
//! use audezectl_core::{Maxwell, hid, settings::{Setting, Value}};
//!
//! let info = hid::enumerate()?.into_iter().next().expect("no Maxwell");
//! let mut m = Maxwell::open(&info)?;
//! println!("battery {}%", m.battery()?);
//! m.set(Value::ChatMix(12))?;
//! println!("sidetone is {}", m.get(Setting::Sidetone)?);
//! # Ok::<(), audezectl_core::Error>(())
//! ```

pub mod device;
pub mod eq;
mod error;
pub mod hid;
pub mod race;
pub mod settings;
pub mod status;
#[cfg(any(test, feature = "mock"))]
pub mod testing;

pub use device::{Maxwell, Target};
pub use error::{Error, Result};
