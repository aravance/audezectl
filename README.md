# audezectl

Control Audeze Maxwell headsets from Linux: battery, firmware, EQ presets and custom EQ,
sidetone, chat mix, noise filter, volume limiter, voice prompts, earcup balance and auto
power-off. It talks to the USB dongle through `/dev/hidraw`; no daemon, no vendor software.

- `audezectl`: command line, with JSON output for scripts.
- `audezectl-tray`: a tray icon (StatusNotifierItem: waybar, KDE, GNOME with the AppIndicator
  extension) with the battery level and every setting in its menu.
- `audezectl-core`: the Rust library both are built on.

The protocol was taken from Audeze's Android app and cross-checked against
[audezeforlinux](https://github.com/junaydirfan/audezeforlinux),
[HeadsetControl](https://github.com/Sapd/HeadsetControl) and
[maxwell-peq](https://github.com/Aquaspaces/maxwell-peq). See [docs/PROTOCOL.md](docs/PROTOCOL.md),
which also lists what has and has not been verified on hardware.

## Install

On Arch Linux, build and install the `audezectl-git` package with `makepkg -si`. It installs both
programs, the udev rule, the systemd user unit and a desktop entry. Then:

```sh
systemctl --user enable --now audezectl-tray.service
```

From source:

```sh
cargo build --release
install -Dm755 target/release/audezectl target/release/audezectl-tray -t ~/.local/bin/

# let your user open the headset without root
audezectl udev-rule | sudo tee /etc/udev/rules.d/70-audezectl.rules
sudo udevadm control --reload
# then unplug and replug the dongle
```

Needs Linux 5.11 or newer.

## Tray

```sh
audezectl-tray            # --interval 30 (seconds between full reads), --low-battery 15 (%), -v
```

The icon is white, to match a monochrome panel: a headset with a battery bar (amber at 40% or
less, red at 20% or less) and a dot while the microphone is muted. It fades while the headset is
off or no dongle is plugged in. Hovering shows the EQ, sidetone and chat mix. The menu holds the
EQ, sidetone and its level, chat mix, noise filter, volume limiter, voice prompts, L/R balance and
auto power-off. Left-click refreshes. A notification appears at the low-battery threshold, again
at 5%, and when a change fails. The dongle can be unplugged and the headset switched off and on;
the tray follows. The icon lights up as soon as the headset is on, and the tooltip says so while
the settings are read. Power, mic mute, chat mix and the noise filter update within a second or
two; battery and the rest at every full read.

Start it with your session:

- **Hyprland**: add `exec-once = audezectl-tray` to `hyprland.conf`.
- **systemd user session** (uwsm, KDE, GNOME): the package installs a user unit; run
  `systemctl --user enable --now audezectl-tray.service`. From source, copy
  `packaging/audezectl-tray.service` to `~/.config/systemd/user/` and point `ExecStart` at your
  binary.
- **XDG autostart**: `cp packaging/audezectl-tray.desktop ~/.config/autostart/`.

## Command line

```console
$ audezectl status
Maxwell (PlayStation dongle)  /dev/hidraw22
  dongle firmware   v1.0.1.51
  headset firmware  v1.0.1.51
  battery           89%
  preset            audeze (1)
  sidetone          on
  sidetone-level    5/31
  chat-mix          10/20
  mic-mute          unmuted
  noise-filter      high
  volume-limiter    on
  voice-prompts     7/15
  earcup-balance    0
  auto-off          15 min
  headset-type      playstation

$ audezectl set sidetone off
$ audezectl set chat-mix 14
$ audezectl preset bass-boost
$ audezectl battery
```

| Setting | Values |
|---|---|
| `preset` | `audeze`, `treble-boost`, `bass-boost`, `immersive`, `competition`, `footsteps`, `custom1`..`custom4`, or 1..10 |
| `sidetone` | `on`, `off` |
| `sidetone-level` | 0..max (31 on the Maxwell) |
| `chat-mix` | 0..20, 10 = even |
| `noise-filter` | `off`, `low`, `high` |
| `volume-limiter` | `on`, `off` (original Maxwell only) |
| `voice-prompts` | 0..15, 0 = off |
| `earcup-balance` | -6 (left) .. 6 (right) |
| `auto-off` | 5, 10, 15, 30, 45, 60, 90, 120, 240, 360 minutes, or 0 = never |
| `mic-mute`, `headset-type` | read only |

`set` reads the value back and fails if the headset does not report what was written.

### Custom EQ

Four custom slots (Audeze's app calls them Preset 1..4), ten bands from 32 Hz to 16 kHz, whole
dB from -12 to +12:

```console
$ audezectl eq get 1
$ audezectl eq set 1 4 3 1 0 0 0 1 2 3 2          # saves to Preset 1 and switches to it
$ audezectl eq set 2 --file profile.json --no-activate
$ audezectl eq set 1 4,3,1,0,0,0,1,2,3,2 --dry-run  # print the records, touch nothing
$ audezectl eq check                               # do the stored curves match the sliders?
$ audezectl eq restore ~/.local/state/audezectl/backups/eq-slot1-<...>.json
```

Curves are computed the way Audeze's apps compute them: the records match ones read from
headsets byte for byte. Before writing, audezectl checks that the headset stores presets where
expected, saves the slot's current contents under `$XDG_STATE_HOME/audezectl/backups/`, reads
everything back, and puts the old records back if a write fails.

### Scripting

`--json` prints one JSON document per run; keys are snake_case:

```sh
audezectl --json battery                       # {"battery":89}
audezectl --json status | jq .headset.settings.chat_mix
```

Exit status: 0 success, 1 failure (message on stderr, or `{"error": ...}` with `--json`),
2 bad arguments. `eq check` exits 1 when a slot does not match.

### Protocol work

```sh
audezectl -v status                   # log every RACE packet
audezectl -vv battery                 # log every HID report
audezectl raw 0901 2c 00              # request 0x0901, payload 2c 00, to the headset
audezectl raw --to dongle 1c07 00     # ... or to the dongle
```

## Supported hardware

| Device | USB id | State |
|---|---|---|
| Maxwell, PlayStation dongle | `3329:4b19` | tested: every read, every write except the volume limiter, custom EQ save and restore, tray |
| Maxwell, Xbox dongle | `3329:4b18` | same protocol, untested |
| Maxwell on USB-C | `3329:4b1a`, `3329:4b1e` | same protocol, untested |
| Maxwell 2 (incl. ANC) | `3329:4b28`, `4b29`, `4b2a`, `4b2e`, `4ba8`, `4ba9` | same protocol, untested; volume limiter not writable |

Penrose headsets (Avnera chip) are not supported. Firmware updates are not implemented on
purpose.

## Troubleshooting

- **"the dongle does not answer, not even for itself"**: the dongle sometimes wedges: it keeps
  playing audio but stops answering. Unplug it and plug it back in.
- **"no reply ... is the headset switched on"**: switch it on or bring it in range.
- **"the device is busy"**: another audezectl or the tray is mid-operation; try again. Other
  tools (HeadsetControl, Audeze's app in a VM) do not take the lock and can garble replies
  while they run.
- **"permission denied"**: install the udev rule (above) and replug the dongle.

## Development

```
crates/core   protocol, typed API, simulated headset (feature "mock")
crates/cli    audezectl
crates/tray   audezectl-tray
```

```sh
cargo test --workspace     # includes EQ golden records and a simulated headset
cargo clippy --workspace --all-targets
```

`re/` (ignored by git) holds the pulled APK, its decompiled sources and the reference projects;
docs/PROTOCOL.md explains how to regenerate them.

## License

Copyright 2026 Alex Avance. Licensed under the Apache License, Version 2.0; see
[LICENSE](LICENSE).
