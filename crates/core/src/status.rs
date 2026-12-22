//! Everything about a connected Maxwell in one call.

use crate::device::{Maxwell, Target};
use crate::error::{Error, Result};
use crate::hid::{Link, Transport};
use crate::settings::{Setting, Value};

/// A snapshot of the dongle and, if it is switched on, the headset.
#[derive(Debug)]
pub struct Status {
    /// `None` when the headset is connected directly over USB.
    pub dongle_firmware: Option<String>,
    /// `None` when the headset does not answer (switched off or out of range).
    pub headset: Option<HeadsetStatus>,
}

#[derive(Debug)]
pub struct HeadsetStatus {
    pub firmware: String,
    pub battery: Result<u8>,
    /// Every [`Setting`], in [`Setting::ALL`] order.
    pub settings: Vec<(Setting, Result<Value>)>,
}

impl HeadsetStatus {
    pub fn get(&self, setting: Setting) -> Option<&Value> {
        self.settings.iter().find(|(s, _)| *s == setting).and_then(|(_, v)| v.as_ref().ok())
    }
}

impl<T: Transport> Maxwell<T> {
    /// Reads everything, holding the device lock throughout so the snapshot is consistent.
    ///
    /// Fails with [`Error::DongleUnresponsive`] when a dongle does not even answer for itself,
    /// and with transport errors ([`Error::Disconnected`], [`Error::Busy`], ...). A headset
    /// that is switched off is not an error: [`Status::headset`] is `None`.
    pub fn status(&mut self) -> Result<Status> {
        self.status_with(|| {})
    }

    /// Like [`Maxwell::status`], calling `headset_answers` as soon as the headset is known to be
    /// on. Reading the rest takes another second or two.
    pub fn status_with(&mut self, headset_answers: impl FnOnce()) -> Result<Status> {
        self.exclusive(|m| {
            let dongle_firmware = match m.link() {
                Link::Direct => None,
                Link::Dongle => match m.firmware_version(Target::Dongle) {
                    Ok(v) => Some(v),
                    Err(e) if e.is_timeout() => return Err(Error::DongleUnresponsive),
                    Err(e) => return Err(e),
                },
            };
            let firmware = match m.probe_headset() {
                Ok(v) => v,
                Err(e) if e.is_timeout() => return Ok(Status { dongle_firmware, headset: None }),
                Err(e) => return Err(e),
            };
            headset_answers();
            let battery = m.battery();
            let mut settings = Vec::with_capacity(Setting::ALL.len());
            for s in Setting::ALL {
                let v = m.get(s);
                if let Err(e) = &v
                    && e.is_fatal()
                {
                    return Err(v.unwrap_err());
                }
                settings.push((s, v));
            }
            Ok(Status { dongle_firmware, headset: Some(HeadsetStatus { firmware, battery, settings }) })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::simulated;

    #[test]
    fn reads_everything() {
        let (sim, mut m) = simulated();
        let s = m.status().unwrap();
        assert_eq!(s.dongle_firmware.as_deref(), Some("v1.0.1.51"));
        let h = s.headset.unwrap();
        assert_eq!(*h.battery.as_ref().unwrap(), 89);
        assert_eq!(h.settings.len(), Setting::ALL.len());
        assert_eq!(h.get(Setting::ChatMix), Some(&Value::ChatMix(10)));
        assert_eq!(sim.lock().unwrap().lock_count, 1, "one lock for the whole snapshot");
    }

    #[test]
    fn headset_off_is_not_an_error() {
        let (sim, mut m) = simulated();
        sim.lock().unwrap().headset_on = false;
        let s = m.status().unwrap();
        assert!(s.dongle_firmware.is_some() && s.headset.is_none());
        // One quick probe, not three slow attempts.
        let probes = sim.lock().unwrap().sent.iter().filter(|(route, _)| *route == crate::hid::ROUTE_RELAY).count();
        assert_eq!(probes, 1);
    }

    #[test]
    fn a_silent_dongle_is_unresponsive() {
        let (sim, mut m) = simulated();
        // The dongle's replies never arrive on its own route.
        sim.lock().unwrap().answer_on_wrong_route = true;
        assert!(matches!(m.status(), Err(Error::DongleUnresponsive)));
    }

    #[test]
    fn unplugging_is_fatal() {
        let (sim, mut m) = simulated();
        sim.lock().unwrap().unplugged = true;
        assert!(matches!(m.status(), Err(Error::Disconnected)));
    }
}
