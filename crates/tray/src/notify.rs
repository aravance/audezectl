//! Desktop notifications through `org.freedesktop.Notifications` (mako, dunst, KDE, GNOME...).

use std::collections::HashMap;

use log::warn;
use zbus::blocking::Connection;
use zbus::zvariant::Value;

pub struct Notifier {
    connection: Option<Connection>,
    /// The id of the last notification, so a new one replaces it instead of stacking.
    last: u32,
}

#[derive(Clone, Copy)]
pub enum Urgency {
    Normal = 1,
    Critical = 2,
}

impl Notifier {
    pub fn new() -> Self {
        let connection = Connection::session().map_err(|e| warn!("no session bus, notifications disabled: {e}")).ok();
        Notifier { connection, last: 0 }
    }

    pub fn send(&mut self, summary: &str, body: &str, urgency: Urgency) {
        let Some(conn) = &self.connection else { return };
        let hints = HashMap::from([("urgency", Value::U8(urgency as u8))]);
        let reply = conn.call_method(
            Some("org.freedesktop.Notifications"),
            "/org/freedesktop/Notifications",
            Some("org.freedesktop.Notifications"),
            "Notify",
            &("Audeze Maxwell", self.last, "audio-headset", summary, body, Vec::<&str>::new(), hints, -1i32),
        );
        match reply.and_then(|m| m.body().deserialize::<u32>()) {
            Ok(id) => self.last = id,
            Err(e) => warn!("notification failed: {e}"),
        }
    }
}

/// Decides when to warn about the battery: once when it falls to `low`, again at `critical`,
/// and not again until it has been charged back above `low`.
pub struct BatteryWatch {
    low: u8,
    critical: u8,
    warned_low: bool,
    warned_critical: bool,
}

impl BatteryWatch {
    pub fn new(low: u8) -> Self {
        BatteryWatch { low, critical: low.min(5), warned_low: false, warned_critical: false }
    }

    /// Returns a warning to show for this reading, if any.
    pub fn update(&mut self, level: u8) -> Option<(String, Urgency)> {
        if level > self.low.saturating_add(5) {
            self.warned_low = false;
            self.warned_critical = false;
            return None;
        }
        if level <= self.critical && !self.warned_critical {
            self.warned_critical = true;
            self.warned_low = true;
            return Some((format!("Headset battery critical: {level}%"), Urgency::Critical));
        }
        if level <= self.low && !self.warned_low {
            self.warned_low = true;
            return Some((format!("Headset battery low: {level}%"), Urgency::Normal));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warns_once_per_discharge() {
        let mut w = BatteryWatch::new(15);
        assert!(w.update(40).is_none());
        assert!(w.update(15).is_some());
        assert!(w.update(14).is_none());
        assert!(w.update(12).is_none());
        assert!(matches!(w.update(5), Some((_, Urgency::Critical))));
        assert!(w.update(4).is_none());
        // Charging a little does not re-arm it; charging past 20% does.
        assert!(w.update(18).is_none());
        assert!(w.update(14).is_none());
        assert!(w.update(30).is_none());
        assert!(w.update(15).is_some());
    }
}
