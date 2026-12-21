//! JSON shapes of the CLI's output. Keys are snake_case; ids are lowercase hex strings.

use serde_json::{Map, Value as Json, json};

use audezectl_core::eq::{EqCheck, Slot, UiRecord};
use audezectl_core::hid::{DeviceInfo, Generation, Link};
use audezectl_core::settings::{Setting, Value};
use audezectl_core::status::Status;

pub fn key(setting: Setting) -> String {
    setting.name().replace('-', "_")
}

/// A setting's value as its natural JSON type. Auto-off "never" is 0, as on the command line.
pub fn value(v: &Value) -> Json {
    match v {
        Value::Preset(p) => json!({ "index": p.index(), "name": p.name() }),
        Value::Sidetone(b) | Value::VolumeLimiter(b) | Value::MicMuted(b) => json!(b),
        Value::SidetoneLevel { level, max } => json!({ "level": level, "max": max }),
        Value::ChatMix(n) | Value::VoicePrompts(n) => json!(n),
        Value::NoiseFilter(n) => json!(n.name()),
        Value::EarcupBalance(b) => json!(b),
        Value::AutoOff(m) => json!(m.unwrap_or(0)),
        Value::HeadsetType(t) => json!(t.name()),
        Value::Unknown { raw, .. } => json!({ "unknown": raw }),
    }
}

fn result<T>(r: &audezectl_core::Result<T>, f: impl FnOnce(&T) -> Json) -> Json {
    match r {
        Ok(v) => f(v),
        Err(e) => json!({ "error": e.to_string() }),
    }
}

pub fn device(d: &DeviceInfo) -> Json {
    json!({
        "path": d.path,
        "product_id": format!("{:04x}", d.product_id),
        "name": d.name,
        "generation": d.generation.map(|g| match g { Generation::Maxwell => "maxwell", Generation::Maxwell2 => "maxwell2" }),
        "link": match d.link { Link::Dongle => "dongle", Link::Direct => "direct" },
        "interface": d.interface,
    })
}

pub fn status(info: &DeviceInfo, s: &Status) -> Json {
    let headset = s.headset.as_ref().map(|h| {
        let settings: Map<String, Json> = h.settings.iter().map(|(k, v)| (key(*k), result(v, value))).collect();
        json!({ "firmware": h.firmware, "battery": result(&h.battery, |b| json!(b)), "settings": settings })
    });
    json!({ "device": device(info), "dongle_firmware": s.dongle_firmware, "headset": headset })
}

pub fn sliders(slot: Slot, rec: &UiRecord) -> Json {
    let bands: Vec<Json> = rec
        .bands
        .iter()
        .map(|b| json!({ "freq_hz": b.freq_hz(), "gain_db": b.gain_db(), "q": b.q(), "enabled": b.enabled }))
        .collect();
    json!({ "slot": slot.number(), "gains": rec.gains().map(|g| g.db()), "bands": bands })
}

pub fn check(c: &EqCheck) -> Json {
    json!({
        "slot": c.slot.number(),
        "gains": c.gains.map(|g| g.db()),
        "matches": c.matches(),
        "differing_rates": c.differing_rates,
    })
}
