//! The tray item: what it shows, and the menu that changes settings.
//!
//! Menu callbacks run on the D-Bus thread and must not block, so they only update the shown
//! state and queue a [`Request`] for the worker thread, which owns the device.

use std::collections::HashMap;
use std::sync::mpsc::Sender;

use ksni::menu::{CheckmarkItem, RadioGroup, RadioItem, StandardItem, SubMenu};
use ksni::{Category, MenuItem, ToolTip, Tray};

use audezectl_core::hid::Generation;
use audezectl_core::settings::{
    AUTO_OFF_CHOICES, CHAT_MIX_MAX, EARCUP_BALANCE_MAX, NoiseFilter, Preset, Setting, VOICE_PROMPTS_MAX, Value,
};

use crate::icon::{self, Look};

/// Work for the device thread.
#[derive(Debug, Clone, PartialEq)]
pub enum Request {
    Set(Value),
    Refresh,
    Quit,
}

/// What the tray knows about the headset.
#[derive(Clone, Debug, PartialEq)]
pub enum Connection {
    Starting,
    /// No dongle found, or it cannot be opened (`reason`).
    NoDongle {
        reason: Option<String>,
    },
    /// The dongle is there but does not answer; it needs replugging.
    DongleUnresponsive,
    HeadsetOff,
    Connected(Snapshot),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    pub generation: Option<Generation>,
    pub firmware: String,
    pub battery: Option<u8>,
    /// Every setting that could be read.
    pub values: HashMap<Setting, Value>,
}

impl Snapshot {
    fn get(&self, s: Setting) -> Option<Value> {
        self.values.get(&s).copied()
    }
}

pub struct TrayApp {
    pub connection: Connection,
    tx: Sender<Request>,
}

fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::SidetoneLevel { level: x, .. }, Value::SidetoneLevel { level: y, .. }) => x == y,
        _ => a == b,
    }
}

impl TrayApp {
    pub fn new(tx: Sender<Request>) -> Self {
        TrayApp { connection: Connection::Starting, tx }
    }

    fn send(&self, r: Request) {
        // The worker only goes away when the process is exiting.
        let _ = self.tx.send(r);
    }

    /// Shows the new value at once and asks the worker to write it; the worker's next
    /// snapshot replaces it with what the headset reports.
    fn request(&mut self, value: Value) {
        if let Connection::Connected(snap) = &mut self.connection {
            let current = snap.values.get(&value.setting());
            if current.is_some_and(|c| same(c, &value)) {
                return;
            }
            let shown = match (value, current) {
                (Value::SidetoneLevel { level, .. }, Some(Value::SidetoneLevel { max, .. })) => {
                    Value::SidetoneLevel { level, max: *max }
                }
                _ => value,
            };
            snap.values.insert(value.setting(), shown);
        }
        self.send(Request::Set(value));
    }

    fn look(&self) -> Look {
        match &self.connection {
            Connection::Connected(s) => Look {
                battery: s.battery,
                mic_muted: s.get(Setting::MicMute) == Some(Value::MicMuted(true)),
                dimmed: false,
            },
            _ => Look { battery: None, mic_muted: false, dimmed: true },
        }
    }

    fn summary(&self) -> String {
        match &self.connection {
            Connection::Starting => "Looking for the dongle…".into(),
            Connection::NoDongle { reason: None } => "No Audeze dongle found".into(),
            Connection::NoDongle { reason: Some(r) } => format!("Cannot open the dongle: {r}"),
            Connection::DongleUnresponsive => "The dongle stopped answering: replug it".into(),
            Connection::HeadsetOff => "Headset off or out of range".into(),
            Connection::Connected(s) => match s.battery {
                Some(b) => format!("Maxwell · {b}%"),
                None => "Maxwell".into(),
            },
        }
    }
}

fn label_chat_mix(n: u8) -> String {
    match n {
        0 => "0 · game".into(),
        10 => "10 · even".into(),
        n if n == CHAT_MIX_MAX => format!("{n} · chat"),
        n => n.to_string(),
    }
}

fn label_balance(b: i8) -> String {
    match b {
        0 => "Centre".into(),
        b if b < 0 => format!("Left {}", -b),
        b => format!("Right {b}"),
    }
}

fn label_auto_off(m: Option<u16>) -> String {
    match m {
        None => "Never".into(),
        Some(m) if m < 60 => format!("{m} min"),
        Some(m) if m % 60 == 0 => format!("{} h", m / 60),
        Some(m) => format!("{:.1} h", f64::from(m) / 60.0),
    }
}

fn label_noise(n: NoiseFilter) -> String {
    match n {
        NoiseFilter::Off => "Off",
        NoiseFilter::Low => "Low",
        NoiseFilter::High => "High",
    }
    .into()
}

/// The choice labels for a setting, with the current value included even if it is off the grid.
fn choices(setting: Setting, current: Option<Value>) -> Vec<(String, Value)> {
    let mut list: Vec<(String, Value)> = match setting {
        Setting::Preset => Preset::ALL.iter().map(|&p| (p.label(), Value::Preset(p))).collect(),
        Setting::SidetoneLevel => {
            let max = match current {
                Some(Value::SidetoneLevel { max, .. }) if max > 0 => max,
                _ => audezectl_core::settings::SIDETONE_MAX_FALLBACK,
            };
            let mut levels: Vec<u8> = (0..=8).map(|i| (u16::from(max) * i / 8) as u8).collect();
            levels.dedup();
            levels.into_iter().map(|l| (l.to_string(), Value::SidetoneLevel { level: l, max })).collect()
        }
        Setting::ChatMix => (0..=CHAT_MIX_MAX).step_by(2).map(|n| (label_chat_mix(n), Value::ChatMix(n))).collect(),
        Setting::NoiseFilter => NoiseFilter::ALL.iter().map(|&n| (label_noise(n), Value::NoiseFilter(n))).collect(),
        Setting::VoicePrompts => [0, 3, 5, 7, 10, 12, VOICE_PROMPTS_MAX]
            .into_iter()
            .map(|n| (if n == 0 { "Off".into() } else { n.to_string() }, Value::VoicePrompts(n)))
            .collect(),
        Setting::EarcupBalance => {
            (-EARCUP_BALANCE_MAX..=EARCUP_BALANCE_MAX).map(|b| (label_balance(b), Value::EarcupBalance(b))).collect()
        }
        Setting::AutoOff => std::iter::once(None)
            .chain(AUTO_OFF_CHOICES.iter().map(|&m| Some(m)))
            .map(|m| (label_auto_off(m), Value::AutoOff(m)))
            .collect(),
        _ => vec![],
    };
    if let Some(c) = current
        && !matches!(c, Value::Unknown { .. })
        && !list.iter().any(|(_, v)| same(v, &c))
    {
        let label = match c {
            Value::SidetoneLevel { level, .. } => level.to_string(),
            Value::ChatMix(n) => label_chat_mix(n),
            Value::VoicePrompts(n) => n.to_string(),
            other => other.to_string(),
        };
        list.push((label, c));
        if let Some(key) = sort_key(&c) {
            list.sort_by_key(|(_, v)| sort_key(v).unwrap_or(key));
        }
    }
    list
}

fn sort_key(v: &Value) -> Option<i32> {
    match v {
        Value::SidetoneLevel { level, .. } => Some(i32::from(*level)),
        Value::ChatMix(n) | Value::VoicePrompts(n) => Some(i32::from(*n)),
        _ => None,
    }
}

fn shown(v: Option<Value>) -> String {
    match v {
        None | Some(Value::Unknown { .. }) => "unavailable".into(),
        Some(Value::Preset(p)) => p.label(),
        Some(Value::SidetoneLevel { level, .. }) => level.to_string(),
        Some(Value::ChatMix(n)) => label_chat_mix(n),
        Some(Value::NoiseFilter(n)) => label_noise(n),
        Some(Value::VoicePrompts(0)) => "off".into(),
        Some(Value::VoicePrompts(n)) => n.to_string(),
        Some(Value::EarcupBalance(b)) => label_balance(b),
        Some(Value::AutoOff(m)) => label_auto_off(m),
        Some(other) => other.to_string(),
    }
}

fn submenu(title: &str, setting: Setting, current: Option<Value>) -> MenuItem<TrayApp> {
    let options = choices(setting, current);
    let selected = current.and_then(|c| options.iter().position(|(_, v)| same(v, &c))).unwrap_or(usize::MAX);
    let values: Vec<Value> = options.iter().map(|(_, v)| *v).collect();
    let readable = current.is_some_and(|c| !matches!(c, Value::Unknown { .. }));
    SubMenu {
        label: format!("{title}: {}", shown(current)),
        enabled: readable,
        submenu: vec![
            RadioGroup {
                selected,
                select: Box::new(move |t: &mut TrayApp, i| {
                    if let Some(v) = values.get(i) {
                        t.request(*v);
                    }
                }),
                options: options.into_iter().map(|(label, _)| RadioItem { label, ..Default::default() }).collect(),
            }
            .into(),
        ],
        ..Default::default()
    }
    .into()
}

fn toggle(title: &str, current: Option<Value>, make: fn(bool) -> Value, enabled: bool) -> MenuItem<TrayApp> {
    let on = current == Some(make(true));
    CheckmarkItem {
        label: title.into(),
        checked: on,
        enabled: enabled && matches!(current, Some(v) if v == make(true) || v == make(false)),
        activate: Box::new(move |t: &mut TrayApp| t.request(make(!on))),
        ..Default::default()
    }
    .into()
}

fn info(label: String) -> MenuItem<TrayApp> {
    StandardItem { label, enabled: false, ..Default::default() }.into()
}

impl Tray for TrayApp {
    fn id(&self) -> String {
        "audezectl-tray".into()
    }

    fn title(&self) -> String {
        "Audeze Maxwell".into()
    }

    fn category(&self) -> Category {
        Category::Hardware
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        icon::pixmaps(self.look())
    }

    fn tool_tip(&self) -> ToolTip {
        let mut lines = vec![];
        if let Connection::Connected(s) = &self.connection {
            if let Some(p) = s.get(Setting::Preset) {
                lines.push(format!("Preset: {}", shown(Some(p))));
            }
            if let (Some(on), Some(level)) = (s.get(Setting::Sidetone), s.get(Setting::SidetoneLevel)) {
                lines.push(format!("Sidetone: {on} ({level})"));
            }
            if s.get(Setting::MicMute) == Some(Value::MicMuted(true)) {
                lines.push("Microphone muted".into());
            }
        }
        ToolTip { title: self.summary(), description: lines.join("\n"), ..Default::default() }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        self.send(Request::Refresh);
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let mut items = vec![info(self.summary())];
        if let Connection::Connected(s) = &self.connection {
            if s.get(Setting::MicMute) == Some(Value::MicMuted(true)) {
                items.push(info("Microphone muted".into()));
            }
            items.push(MenuItem::Separator);
            items.push(submenu("EQ preset", Setting::Preset, s.get(Setting::Preset)));
            items.push(toggle("Sidetone", s.get(Setting::Sidetone), Value::Sidetone, true));
            items.push(submenu("Sidetone level", Setting::SidetoneLevel, s.get(Setting::SidetoneLevel)));
            items.push(submenu("Chat mix", Setting::ChatMix, s.get(Setting::ChatMix)));
            items.push(submenu("Noise filter", Setting::NoiseFilter, s.get(Setting::NoiseFilter)));
            let limiter_writable = s.generation == Some(Generation::Maxwell);
            items.push(toggle("Volume limiter", s.get(Setting::VolumeLimiter), Value::VolumeLimiter, limiter_writable));
            items.push(submenu("Voice prompts", Setting::VoicePrompts, s.get(Setting::VoicePrompts)));
            items.push(submenu("Earcup balance", Setting::EarcupBalance, s.get(Setting::EarcupBalance)));
            items.push(submenu("Auto power-off", Setting::AutoOff, s.get(Setting::AutoOff)));
            items.push(info(format!("Firmware {}", s.firmware)));
        }
        items.push(MenuItem::Separator);
        items.push(
            StandardItem {
                label: "Refresh".into(),
                icon_name: "view-refresh".into(),
                activate: Box::new(|t: &mut TrayApp| t.send(Request::Refresh)),
                ..Default::default()
            }
            .into(),
        );
        items.push(
            StandardItem {
                label: "Quit".into(),
                icon_name: "application-exit".into(),
                activate: Box::new(|t: &mut TrayApp| t.send(Request::Quit)),
                ..Default::default()
            }
            .into(),
        );
        items
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn connected() -> (TrayApp, mpsc::Receiver<Request>) {
        let (tx, rx) = mpsc::channel();
        let mut app = TrayApp::new(tx);
        let values = HashMap::from([
            (Setting::Preset, Value::Preset(Preset::new(1).unwrap())),
            (Setting::Sidetone, Value::Sidetone(true)),
            (Setting::SidetoneLevel, Value::SidetoneLevel { level: 5, max: 31 }),
            (Setting::ChatMix, Value::ChatMix(10)),
            (Setting::MicMute, Value::MicMuted(false)),
            (Setting::AutoOff, Value::AutoOff(Some(15))),
        ]);
        app.connection = Connection::Connected(Snapshot {
            generation: Some(Generation::Maxwell),
            firmware: "v1.0.1.51".into(),
            battery: Some(89),
            values,
        });
        (app, rx)
    }

    #[test]
    fn requests_go_to_the_worker_and_show_at_once() {
        let (mut app, rx) = connected();
        app.request(Value::ChatMix(14));
        assert_eq!(rx.try_recv().unwrap(), Request::Set(Value::ChatMix(14)));
        let Connection::Connected(s) = &app.connection else { panic!() };
        assert_eq!(s.get(Setting::ChatMix), Some(Value::ChatMix(14)));
        // Choosing what is already set sends nothing.
        app.request(Value::ChatMix(14));
        assert!(rx.try_recv().is_err());
        // A new sidetone level keeps the known maximum for display.
        app.request(Value::SidetoneLevel { level: 8, max: 0 });
        let Connection::Connected(s) = &app.connection else { panic!() };
        assert_eq!(s.get(Setting::SidetoneLevel), Some(Value::SidetoneLevel { level: 8, max: 31 }));
    }

    #[test]
    fn off_grid_values_are_offered_in_order() {
        let c = choices(Setting::SidetoneLevel, Some(Value::SidetoneLevel { level: 5, max: 31 }));
        let levels: Vec<String> = c.iter().map(|(l, _)| l.clone()).collect();
        assert_eq!(levels, ["0", "3", "5", "7", "11", "15", "19", "23", "27", "31"]);
        let c = choices(Setting::ChatMix, Some(Value::ChatMix(7)));
        assert_eq!(c.iter().position(|(_, v)| *v == Value::ChatMix(7)), Some(4));
    }

    #[test]
    fn menu_shape() {
        let (app, _rx) = connected();
        let items = app.menu();
        // header, separator, 9 controls, firmware, separator, refresh, quit
        assert_eq!(items.len(), 15);
        let (tx, _rx) = mpsc::channel();
        let off = TrayApp { connection: Connection::HeadsetOff, tx };
        assert_eq!(off.menu().len(), 4);
        assert_eq!(off.summary(), "Headset off or out of range");
    }

    #[test]
    fn labels() {
        assert_eq!(label_auto_off(None), "Never");
        assert_eq!(label_auto_off(Some(90)), "1.5 h");
        assert_eq!(label_auto_off(Some(240)), "4 h");
        assert_eq!(label_balance(-3), "Left 3");
        assert_eq!(label_chat_mix(20), "20 · chat");
    }
}
