//! EQ slot backups: JSON files under `$XDG_STATE_HOME/audezectl/backups/`.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value as Json, json};

use audezectl_core::eq::{Slot, SlotRecords};
use audezectl_core::hid::DeviceInfo;
use audezectl_core::race;

use crate::Failure;

const FORMAT: u64 = 1;

fn dir() -> Result<PathBuf, Failure> {
    let state = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .ok_or_else(|| Failure::Error("cannot place backups: neither XDG_STATE_HOME nor HOME is set".into()))?;
    Ok(state.join("audezectl/backups"))
}

/// Saves a slot's records to a new file; never overwrites an existing backup.
pub fn save(records: &SlotRecords, device: &DeviceInfo) -> Result<PathBuf, Failure> {
    let dir = dir()?;
    std::fs::create_dir_all(&dir).map_err(|e| Failure::Error(format!("{}: {e}", dir.display())))?;
    let body = json!({
        "format": FORMAT,
        "slot": records.slot.number(),
        "product_id": format!("{:04x}", device.product_id),
        "ui_record": race::hex_compact(&records.ui),
        "coefficients": race::hex_compact(&records.coef),
    });
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    for attempt in 0..100 {
        let path = dir.join(format!(
            "eq-slot{}-{}-{:09}-{attempt}.json",
            records.slot.number(),
            now.as_secs(),
            now.subsec_nanos()
        ));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut f) => {
                let text = serde_json::to_string_pretty(&body).expect("serialisable");
                f.write_all(text.as_bytes())
                    .and_then(|()| f.sync_all())
                    .map_err(|e| Failure::Error(format!("{}: {e}", path.display())))?;
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(Failure::Error(format!("{}: {e}", path.display()))),
        }
    }
    Err(Failure::Error(format!("{}: could not pick a new backup file name", dir.display())))
}

/// Reads a backup written by [`save`] (or by audezectl 0.1, which had no `format` field).
pub fn load(path: &Path) -> Result<SlotRecords, Failure> {
    let fail = |m: String| Failure::Error(format!("{}: {m}", path.display()));
    let text = std::fs::read_to_string(path).map_err(|e| fail(e.to_string()))?;
    let doc: Json = serde_json::from_str(&text).map_err(|e| fail(e.to_string()))?;
    if let Some(f) = doc.get("format")
        && f.as_u64() != Some(FORMAT)
    {
        return Err(fail(format!("unsupported backup format {f}")));
    }
    let slot = doc
        .get("slot")
        .and_then(Json::as_u64)
        .and_then(|n| u8::try_from(n).ok())
        .ok_or_else(|| fail("no slot".into()))?;
    let slot = Slot::new(slot).map_err(|e| fail(e.to_string()))?;
    let hex = |name: &str| {
        doc.get(name)
            .and_then(Json::as_str)
            .and_then(race::parse_hex)
            .ok_or_else(|| fail(format!("\"{name}\" is missing or not hex")))
    };
    Ok(SlotRecords { slot, ui: hex("ui_record")?, coef: hex("coefficients")? })
}
