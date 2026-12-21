mod backup;
mod json;
mod logger;

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use clap::{Parser, Subcommand, ValueEnum};
use serde_json::{Value as Json, json};

use audezectl_core::eq::{self, CoefRecord, Gains, Slot, SlotRecords, UiRecord};
use audezectl_core::hid::{self, DeviceInfo, Hidraw, Link};
use audezectl_core::race::{self, Packet};
use audezectl_core::settings::{Preset, Setting, Value};
use audezectl_core::{Error, Maxwell, Target};

#[derive(Parser)]
#[command(name = "audezectl", version, about = "Control Audeze Maxwell headsets from Linux")]
struct Cli {
    /// hidraw node to use (default: the first Audeze control interface found)
    #[arg(short, long, global = true, value_name = "PATH")]
    device: Option<PathBuf>,
    /// Print one JSON document instead of text
    #[arg(short, long, global = true)]
    json: bool,
    /// Log protocol traffic to stderr (-v packets, -vv HID reports)
    #[arg(short, long, global = true, action = clap::ArgAction::Count)]
    verbose: u8,
    /// How long to wait for each reply
    #[arg(long, global = true, value_name = "MS", default_value_t = 1250,
          value_parser = clap::value_parser!(u64).range(50..=60_000))]
    timeout: u64,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List connected Audeze control interfaces
    List,
    /// Show firmware, battery and every setting
    Status,
    /// Show the battery level
    Battery,
    /// Show dongle and headset firmware versions
    Version,
    /// Read one setting
    Get { setting: SettingArg },
    /// Change one setting
    Set {
        setting: WritableArg,
        #[arg(allow_negative_numbers = true)]
        value: String,
    },
    /// Show the active EQ preset, or select one
    Preset {
        /// audeze, treble-boost, bass-boost, immersive, competition, footsteps, custom1..custom4, or 1..10
        preset: Option<String>,
    },
    /// Custom EQ presets (slots 1..4, shown as "Preset 1".."Preset 4" in Audeze's app)
    Eq {
        #[command(subcommand)]
        command: EqCommand,
    },
    /// Send a raw RACE request and print every packet that comes back
    Raw {
        /// Chip to address
        #[arg(long, value_enum, default_value_t = TargetArg::Headset)]
        to: TargetArg,
        /// How long to collect replies
        #[arg(long, value_name = "MS", default_value_t = 1500)]
        listen: u64,
        /// Command id as a number in hex, e.g. 0901 (on the wire, and in -v traces, it is
        /// little-endian: 01 09)
        id: String,
        /// Payload bytes in hex, e.g. 2c 00
        payload: Vec<String>,
    },
    /// Print a udev rule that gives the logged-in user access to the headset
    UdevRule,
}

#[derive(Subcommand)]
enum EqCommand {
    /// Show a custom slot's sliders
    Get {
        #[arg(value_parser = clap::value_parser!(u8).range(1..=4))]
        slot: u8,
    },
    /// Save gains to a custom slot and switch to it
    Set {
        #[arg(value_parser = clap::value_parser!(u8).range(1..=4))]
        slot: u8,
        /// Ten gains in whole dB (-12..12) for 32, 64, 125, 250, 500 Hz, 1, 2, 4, 8, 16 kHz;
        /// space- or comma-separated
        #[arg(allow_negative_numbers = true, required_unless_present = "file")]
        gains: Vec<String>,
        /// Read gains from a JSON file (the output of `eq get --json`, or {"gains": [...]})
        #[arg(long, conflicts_with = "gains")]
        file: Option<PathBuf>,
        /// Save without switching to the preset
        #[arg(long)]
        no_activate: bool,
        /// Print what would be written; touch nothing
        #[arg(long)]
        dry_run: bool,
    },
    /// Check that each slot's coefficients match its sliders
    Check {
        /// Slot to check (default: all four)
        #[arg(value_parser = clap::value_parser!(u8).range(1..=4))]
        slot: Option<u8>,
    },
    /// Write a slot back from a backup file
    Restore {
        file: PathBuf,
        #[arg(long)]
        no_activate: bool,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum TargetArg {
    /// The wireless dongle itself
    Dongle,
    /// The headset (relayed by the dongle, or direct over USB-C)
    Headset,
}

#[derive(Clone, Copy, ValueEnum)]
enum SettingArg {
    /// EQ preset
    Preset,
    /// Sidetone (mic monitoring): on | off
    Sidetone,
    /// Sidetone level: 0..max (max reported by the headset)
    SidetoneLevel,
    /// Game/chat balance: 0..20, 10 = even
    ChatMix,
    /// Microphone mute switch (read only)
    MicMute,
    /// AI noise filter: off | low | high
    NoiseFilter,
    /// Volume limiter: on | off
    VolumeLimiter,
    /// Voice prompt volume: 0..15, 0 = off
    VoicePrompts,
    /// Left/right balance: -6 (left) .. 6 (right), 0 = centre
    EarcupBalance,
    /// Power off after idle minutes: 5, 10, 15, 30, 45, 60, 90, 120, 240, 360, or 0 = never
    AutoOff,
    /// Console variant (read only): playstation | xbox
    HeadsetType,
}

#[derive(Clone, Copy, ValueEnum)]
enum WritableArg {
    /// audeze, treble-boost, bass-boost, immersive, competition, footsteps, custom1..custom4, or 1..10
    Preset,
    /// on | off
    Sidetone,
    /// 0..max (max reported by the headset, 31 on the Maxwell)
    SidetoneLevel,
    /// 0..20, 10 = even
    ChatMix,
    /// off | low | high
    NoiseFilter,
    /// on | off (original Maxwell only)
    VolumeLimiter,
    /// 0..15, 0 = off
    VoicePrompts,
    /// -6 (left) .. 6 (right), 0 = centre
    EarcupBalance,
    /// 5, 10, 15, 30, 45, 60, 90, 120, 240, 360 minutes, or 0 = never
    AutoOff,
}

impl From<SettingArg> for Setting {
    fn from(a: SettingArg) -> Setting {
        match a {
            SettingArg::Preset => Setting::Preset,
            SettingArg::Sidetone => Setting::Sidetone,
            SettingArg::SidetoneLevel => Setting::SidetoneLevel,
            SettingArg::ChatMix => Setting::ChatMix,
            SettingArg::MicMute => Setting::MicMute,
            SettingArg::NoiseFilter => Setting::NoiseFilter,
            SettingArg::VolumeLimiter => Setting::VolumeLimiter,
            SettingArg::VoicePrompts => Setting::VoicePrompts,
            SettingArg::EarcupBalance => Setting::EarcupBalance,
            SettingArg::AutoOff => Setting::AutoOff,
            SettingArg::HeadsetType => Setting::HeadsetType,
        }
    }
}

impl From<WritableArg> for Setting {
    fn from(a: WritableArg) -> Setting {
        match a {
            WritableArg::Preset => Setting::Preset,
            WritableArg::Sidetone => Setting::Sidetone,
            WritableArg::SidetoneLevel => Setting::SidetoneLevel,
            WritableArg::ChatMix => Setting::ChatMix,
            WritableArg::NoiseFilter => Setting::NoiseFilter,
            WritableArg::VolumeLimiter => Setting::VolumeLimiter,
            WritableArg::VoicePrompts => Setting::VoicePrompts,
            WritableArg::EarcupBalance => Setting::EarcupBalance,
            WritableArg::AutoOff => Setting::AutoOff,
        }
    }
}

const UDEV_RULE: &str = include_str!("../../../udev/70-audezectl.rules");

/// Why a run failed.
enum Failure {
    /// Report this message.
    Error(String),
    /// The output already says what went wrong; just exit non-zero.
    Reported,
}

impl From<Error> for Failure {
    fn from(e: Error) -> Self {
        Failure::Error(e.to_string())
    }
}

impl From<std::io::Error> for Failure {
    fn from(e: std::io::Error) -> Self {
        Failure::Error(e.to_string())
    }
}

type Outcome = Result<(), Failure>;

fn main() -> ExitCode {
    let cli = Cli::parse();
    logger::init(cli.verbose);
    match run(&cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(Failure::Reported) => ExitCode::FAILURE,
        Err(Failure::Error(message)) => {
            if cli.json {
                println!("{}", json!({ "error": message }));
            } else {
                eprintln!("audezectl: {message}");
            }
            ExitCode::FAILURE
        }
    }
}

fn output(cli: &Cli, value: Json, text: impl FnOnce() -> String) {
    if cli.json {
        println!("{value}");
    } else {
        println!("{}", text());
    }
}

/// Prints a side note (not part of the result) to stderr in text mode.
fn note(cli: &Cli, text: impl AsRef<str>) {
    if !cli.json {
        eprintln!("{}", text.as_ref());
    }
}

fn run(cli: &Cli) -> Outcome {
    // Commands that need no device, or whose arguments can be checked before opening it.
    match &cli.command {
        Command::List => return list(cli),
        Command::UdevRule => {
            print!("{UDEV_RULE}");
            return Ok(());
        }
        Command::Eq { command: EqCommand::Set { dry_run: true, slot, gains, file, .. } } => {
            return eq_dry_run(cli, *slot, gains, file.as_deref());
        }
        _ => {}
    }
    let raw_request = match &cli.command {
        Command::Raw { id, payload, .. } => Some(parse_raw(id, payload)?),
        _ => None,
    };
    let set_value = match &cli.command {
        Command::Set { setting, value } => Some(Value::parse((*setting).into(), value)?),
        Command::Preset { preset: Some(p) } => Some(Value::Preset(p.parse::<Preset>()?)),
        _ => None,
    };

    let (info, mut m) = open(cli)?;
    match &cli.command {
        Command::Status => status(cli, &info, &mut m),
        Command::Battery => {
            let level = m.battery()?;
            output(cli, json!({ "battery": level }), || format!("{level}%"));
            Ok(())
        }
        Command::Version => {
            let dongle = match m.link() {
                Link::Dongle => Some(m.firmware_version(Target::Dongle)?),
                Link::Direct => None,
            };
            let headset = match m.firmware_version(Target::Headset) {
                Ok(v) => Some(v),
                Err(e) if e.is_timeout() => None,
                Err(e) => return Err(e.into()),
            };
            output(cli, json!({ "dongle": dongle, "headset": headset }), || {
                let mut s = String::new();
                if let Some(d) = &dongle {
                    s += &format!("dongle   {d}\n");
                }
                s + &format!("headset  {}", headset.as_deref().unwrap_or("not connected"))
            });
            Ok(())
        }
        Command::Get { setting } => {
            let setting: Setting = (*setting).into();
            let v = m.get(setting)?;
            output(cli, json!({ json::key(setting): json::value(&v) }), || v.to_string());
            Ok(())
        }
        Command::Set { .. } | Command::Preset { preset: Some(_) } => {
            let v = m.set(set_value.expect("parsed above"))?;
            let setting = v.setting();
            output(cli, json!({ json::key(setting): json::value(&v) }), || format!("{setting}: {v}"));
            Ok(())
        }
        Command::Preset { preset: None } => {
            let v = m.get(Setting::Preset)?;
            output(cli, json!({ "preset": json::value(&v) }), || v.to_string());
            Ok(())
        }
        Command::Eq { command } => eq_command(cli, &info, &mut m, command),
        Command::Raw { to, listen, .. } => {
            let target = match to {
                TargetArg::Dongle => Target::Dongle,
                TargetArg::Headset => Target::Headset,
            };
            let packets = m.raw(target, &raw_request.expect("parsed above"), Duration::from_millis(*listen))?;
            let list: Vec<Json> = packets
                .iter()
                .map(|p| json!({ "kind": format!("{:?}", p.kind), "id": format!("{:04x}", p.id), "payload": race::hex(&p.payload) }))
                .collect();
            output(cli, Json::Array(list), || {
                if packets.is_empty() {
                    return "(no reply)".into();
                }
                packets
                    .iter()
                    .map(|p| format!("{:<10} {:04x}  [{}]", format!("{:?}", p.kind), p.id, race::hex(&p.payload)))
                    .collect::<Vec<_>>()
                    .join("\n")
            });
            Ok(())
        }
        Command::List | Command::UdevRule => unreachable!("handled before opening"),
    }
}

fn parse_raw(id: &str, payload: &[String]) -> Result<Packet, Failure> {
    let digits = id.strip_prefix("0x").or_else(|| id.strip_prefix("0X")).unwrap_or(id);
    let id = (!digits.is_empty() && digits.len() <= 4)
        .then(|| u16::from_str_radix(digits, 16).ok())
        .flatten()
        .ok_or_else(|| Failure::Error(format!("command id '{id}' must be 1 to 4 hex digits, e.g. 0901")))?;
    let payload =
        race::parse_hex(&payload.join(" ")).ok_or_else(|| Failure::Error("payload is not hex bytes".into()))?;
    if payload.len() > Packet::MAX_PAYLOAD {
        return Err(Failure::Error("payload too long".into()));
    }
    Ok(Packet::request(id, payload))
}

fn list(cli: &Cli) -> Outcome {
    let devices = hid::enumerate()?;
    output(cli, Json::Array(devices.iter().map(json::device).collect()), || {
        if devices.is_empty() {
            return "no Audeze control interface found".into();
        }
        devices
            .iter()
            .map(|d| format!("{}  {:04x}  {}", d.path.display(), d.product_id, d.name))
            .collect::<Vec<_>>()
            .join("\n")
    });
    Ok(())
}

fn open(cli: &Cli) -> Result<(DeviceInfo, Maxwell<Hidraw>), Failure> {
    let info = match &cli.device {
        Some(path) => hid::describe(path)?
            .ok_or_else(|| Failure::Error(format!("{} is not an Audeze control interface", path.display())))?,
        None => {
            let mut found = hid::enumerate()?;
            if found.is_empty() {
                return Err(Failure::Error(
                    "no Audeze Maxwell found (is the dongle plugged in? `audezectl list` shows what is detected)"
                        .into(),
                ));
            }
            if found.len() > 1 {
                note(
                    cli,
                    format!(
                        "note: {} Audeze devices found; using {} (choose with --device)",
                        found.len(),
                        found[0].path.display()
                    ),
                );
            }
            found.swap_remove(0)
        }
    };
    if !info.is_known() {
        note(cli, format!("note: unknown product id {:04x}; treating it as a dongle", info.product_id));
    }
    log::debug!("using {} ({}, {:04x})", info.path.display(), info.name, info.product_id);
    let mut m = Maxwell::open(&info)?;
    m.timeout = Duration::from_millis(cli.timeout);
    Ok((info, m))
}

fn status(cli: &Cli, info: &DeviceInfo, m: &mut Maxwell<Hidraw>) -> Outcome {
    let s = m.status()?;
    if cli.json {
        println!("{}", json::status(info, &s));
        return Ok(());
    }
    println!("{}  {}", info.name, info.path.display());
    if let Some(v) = &s.dongle_firmware {
        println!("  {:<17} {v}", "dongle firmware");
    }
    let Some(h) = &s.headset else {
        println!("  headset not connected: switch it on to read its settings");
        return Ok(());
    };
    println!("  {:<17} {}", "headset firmware", h.firmware);
    match &h.battery {
        Ok(b) => println!("  {:<17} {b}%", "battery"),
        Err(e) => println!("  {:<17} error: {e}", "battery"),
    }
    for (setting, v) in &h.settings {
        match v {
            Ok(v) => println!("  {:<17} {v}", setting.name()),
            Err(e) => println!("  {:<17} error: {e}", setting.name()),
        }
    }
    Ok(())
}

fn gains_from_args(args: &[String]) -> Result<Gains, Failure> {
    let values: Vec<f64> = args
        .iter()
        .flat_map(|a| a.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect::<Vec<_>>())
        .map(|s| s.parse::<f64>().map_err(|_| Failure::Error(format!("'{s}' is not a number"))))
        .collect::<Result<_, _>>()?;
    Ok(Gains::from_db(&values)?)
}

fn gains_from_file(path: &Path) -> Result<Gains, Failure> {
    let fail = |m: String| Failure::Error(format!("{}: {m}", path.display()));
    let text = std::fs::read_to_string(path).map_err(|e| fail(e.to_string()))?;
    let doc: Json = serde_json::from_str(&text).map_err(|e| fail(e.to_string()))?;
    let number = |v: &Json| v.as_f64().ok_or_else(|| fail(format!("{v} is not a number")));
    let values: Vec<f64> = if let Some(g) = doc.get("gains").and_then(Json::as_array) {
        g.iter().map(number).collect::<Result<_, _>>()?
    } else if let Some(bands) = doc.get("bands").and_then(Json::as_array) {
        if bands.len() != eq::BAND_FREQS.len() {
            return Err(fail(format!("expected 10 bands, got {}", bands.len())));
        }
        let mut out = Vec::new();
        for (b, f) in bands.iter().zip(eq::BAND_FREQS) {
            if let Some(freq) = b.get("freq_hz")
                && number(freq)? != f64::from(f)
            {
                return Err(fail(format!("band at {freq} Hz where {f} Hz was expected")));
            }
            let enabled = b.get("enabled").is_none_or(|e| e.as_bool() == Some(true));
            out.push(if enabled {
                number(b.get("gain_db").ok_or_else(|| fail("a band has no gain_db".into()))?)?
            } else {
                0.0
            });
        }
        out
    } else {
        return Err(fail("expected a \"gains\" or \"bands\" array".into()));
    };
    Gains::from_db(&values).map_err(|e| fail(e.to_string()))
}

fn eq_dry_run(cli: &Cli, slot: u8, gains: &[String], file: Option<&Path>) -> Outcome {
    let slot = Slot::new(slot)?;
    let gains = match file {
        Some(f) => gains_from_file(f)?,
        None => gains_from_args(gains)?,
    };
    let records = SlotRecords::from_gains(slot, &gains);
    let headroom = eq::headroom_reduction_db(&gains);
    output(
        cli,
        json!({
            "slot": slot.number(),
            "gains": gains.db(),
            "headroom_reduction_db": headroom,
            "ui_key": format!("{:04x}", slot.ui_key()),
            "ui_record": race::hex_compact(&records.ui),
            "coef_key": format!("{:04x}", slot.coef_key()),
            "coefficients": race::hex_compact(&records.coef),
        }),
        || {
            let mut s = "dry run, nothing written\n".to_string();
            if headroom > 0.0 {
                s += &format!("the curve would peak above +12 dB: lowered by {headroom:.1} dB, as Audeze's app does\n");
            }
            s + &format!(
                "NVKEY {:04X} ({} bytes): {}\nNVKEY {:04X} ({} bytes): {}",
                slot.ui_key(),
                records.ui.len(),
                race::hex(&records.ui),
                slot.coef_key(),
                records.coef.len(),
                race::hex(&records.coef)
            )
        },
    );
    Ok(())
}

/// Writes `new` over the slot's current contents, after saving those to a backup file.
fn write_with_backup(
    cli: &Cli,
    info: &DeviceInfo,
    m: &mut Maxwell<Hidraw>,
    new: &SlotRecords,
    activate: bool,
) -> Result<PathBuf, Failure> {
    let slot = new.slot;
    let previous = m.read_slot(slot)?;
    let backup = backup::save(&previous, info)?;
    note(cli, format!("previous contents of {} saved to {}", slot.preset().label(), backup.display()));
    let with_backup =
        |e: Error| Failure::Error(format!("{e} (the slot's previous contents are in {})", backup.display()));
    if previous != *new {
        m.write_slot(new, &previous).map_err(with_backup)?;
    }
    if activate {
        m.reload_preset(slot.preset()).map_err(|e| {
            Failure::Error(format!("{} was saved, but selecting it failed: {e}", slot.preset().label()))
        })?;
    }
    Ok(backup)
}

fn eq_command(cli: &Cli, info: &DeviceInfo, m: &mut Maxwell<Hidraw>, command: &EqCommand) -> Outcome {
    match command {
        EqCommand::Get { slot } => {
            let slot = Slot::new(*slot)?;
            let rec = m.eq_sliders(slot)?;
            output(cli, json::sliders(slot, &rec), || {
                rec.bands
                    .iter()
                    .map(|b| {
                        let label = if b.freq_hz() >= 1000.0 {
                            format!("{} kHz", b.freq_hz() / 1000.0)
                        } else {
                            format!("{} Hz", b.freq_hz())
                        };
                        let n = b.gain_db().abs().round().min(12.0) as usize;
                        let bar = "#".repeat(n);
                        let bar = if b.gain_db() < 0.0 { format!("{bar:>12}|") } else { format!("{:>12}|{bar}", "") };
                        format!("{label:>7}  {:+6.1} dB  {bar}", b.gain_db())
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            });
            Ok(())
        }
        EqCommand::Set { slot, gains, file, no_activate, dry_run: _ } => {
            let slot = Slot::new(*slot)?;
            let gains = match file {
                Some(f) => gains_from_file(f)?,
                None => gains_from_args(gains)?,
            };
            let headroom = eq::headroom_reduction_db(&gains);
            if headroom > 0.0 {
                note(
                    cli,
                    format!("the curve would peak above +12 dB: lowered by {headroom:.1} dB, as Audeze's app does"),
                );
            }
            let backup = write_with_backup(cli, info, m, &SlotRecords::from_gains(slot, &gains), !no_activate)?;
            output(
                cli,
                json!({ "slot": slot.number(), "gains": gains.db(), "activated": !no_activate,
                        "headroom_reduction_db": headroom, "backup": backup }),
                || format!("{} {}", slot.preset().label(), if *no_activate { "saved" } else { "saved and selected" }),
            );
            Ok(())
        }
        EqCommand::Check { slot } => {
            let slots = match slot {
                Some(s) => vec![Slot::new(*s)?],
                None => Slot::ALL.to_vec(),
            };
            let checks = slots.into_iter().map(|s| m.check_eq(s)).collect::<Result<Vec<_>, _>>()?;
            let all = checks.iter().all(eq::EqCheck::matches);
            output(
                cli,
                json!({ "all_match": all, "slots": checks.iter().map(json::check).collect::<Vec<_>>() }),
                || {
                    checks
                        .iter()
                        .map(|c| {
                            let label = c.slot.preset().label();
                            match c.gains {
                                None => format!("{label}: sliders are not a standard 10-band whole-dB record"),
                                Some(g) if c.differing_rates.is_empty() => format!("{label}: matches {:?}", g.db()),
                                Some(g) => {
                                    format!("{label}: rate blocks {:?} differ from {:?}", c.differing_rates, g.db())
                                }
                            }
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                },
            );
            if all { Ok(()) } else { Err(Failure::Reported) }
        }
        EqCommand::Restore { file, no_activate } => {
            let records = backup::load(file)?;
            records.validate().map_err(|e| Failure::Error(format!("{}: {e}", file.display())))?;
            if let Some(g) = UiRecord::decode(&records.ui).ok().and_then(|u| u.gains()) {
                // A record that matches its own sliders is the usual case; anything else is
                // still restored as saved, but say so.
                if !CoefRecord::decode(&eq::coefficients(&g))?
                    .differing_rates(&CoefRecord::decode(&records.coef)?)
                    .is_empty()
                {
                    note(cli, "note: the saved coefficients do not match the saved sliders; restoring them as saved");
                }
            }
            let backup = write_with_backup(cli, info, m, &records, !no_activate)?;
            output(cli, json!({ "slot": records.slot.number(), "restored": true, "backup": backup }), || {
                format!("{} restored", records.slot.preset().label())
            });
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_definition_is_consistent() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }

    #[test]
    fn setting_args_cover_every_setting() {
        let all: Vec<Setting> = SettingArg::value_variants().iter().map(|&a| a.into()).collect();
        assert_eq!(all, Setting::ALL);
        let writable: Vec<Setting> = WritableArg::value_variants().iter().map(|&a| a.into()).collect();
        assert_eq!(writable, Setting::ALL.into_iter().filter(|s| s.writable()).collect::<Vec<_>>());
    }

    #[test]
    fn raw_ids_are_numbers() {
        assert_eq!(
            parse_raw("0901", &["2c".into(), "00".into()]).ok().unwrap().encode(),
            [5, 0x5A, 4, 0, 1, 9, 0x2C, 0]
        );
        assert!(parse_raw("0X1C07", &[]).is_ok());
        assert!(parse_raw("12345", &[]).is_err());
        assert!(parse_raw("", &[]).is_err());
        assert!(parse_raw("0901", &["zz".into()]).is_err());
    }
}
