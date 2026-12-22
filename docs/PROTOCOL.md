# Audeze Maxwell control protocol

What audezectl knows about the protocol, and where each fact comes from:

- **APK**: Audeze's Android app, `com.audeze.penrose` 1.0.119 (versionCode 119), decompiled
  with jadx 1.5.6. Class names below are from that build. The app bundles Airoha's SDK, so
  command names come from Airoha (`com.airoha.libbase.RaceCommand.constant.RaceId`). Its native
  EQ library (`libnative-peq.so`, arm64) was read as disassembly.
- **afl**: [audezeforlinux](https://github.com/junaydirfan/audezeforlinux) at `e158a4e`.
- **HC**: [HeadsetControl](https://github.com/Sapd/HeadsetControl)
  `lib/devices/audeze_maxwell_device.hpp`.
- **mpeq**: [maxwell-peq](https://github.com/Aquaspaces/maxwell-peq) at `8d8465c`: `PROOF.md`
  and `crates/maxwell-core/tests/golden/compile.json` (output of Audeze's
  `AirohaPeqLibrary.dll`, SHA-256 `322ac114…`).
- **HW**: checked on a Maxwell PlayStation dongle (`3329:4B19`), dongle and headset firmware
  `v1.0.1.51`, on 2026-12-21.

The decompiled sources are not committed; see [Reproducing](#reproducing).

## What has been verified on hardware

| Item | HW status |
|---|---|
| HID framing, routes, RACE framing | used for every command below |
| Reading every setting, battery, firmware versions, NVKEY records | verified |
| Writing sidetone on/off, sidetone level, chat mix, noise filter, voice prompts, earcup balance, auto-off, preset | verified (read back; sidetone and presets also by ear) |
| Writing the volume limiter | **not run on HW** (switching it off raises the amplifier gain) |
| Custom EQ save: table check, reclaim, NVKEY writes with 15 ms pacing, read-back, preset reload, restore from backup | verified on Preset 4 |
| EQ coefficient generator | the record written to the headset equals Audeze's own (`a6be633b…`, see [Custom EQ](#custom-eq)) |
| Tray menu: preset and sidetone changes through DBusMenu | verified |
| Chat mix direction, earcup balance direction | not checked by ear |

## Hardware

The Android app drives two headset families:

| Headset | Chip | App transport | Notes |
|---|---|---|---|
| Penrose | Avnera | USB/BT (`avnera/*`) | Not handled by audezectl |
| Maxwell | Airoha (RACE) | Bluetooth via the Airoha SDK (`airoho/*`); USB only to update the dongle's firmware (`usb/maxwell/*`) | audezectl talks to the dongle over USB |

On a PC everything goes through the dongle's HID interface, which relays RACE packets to the
headset over the 2.4 GHz link.

### USB ids

Vendor `0x3329` (Audeze LLC).

| PID | Device | Source |
|---|---|---|
| `4B19` | Maxwell, PlayStation dongle | APK (`MAXWELL_PS_DONGLE_PRODUCT_ID`), HW |
| `4B18` | Maxwell, Xbox dongle | APK (`MAXWELL_XBOX_DONGLE_PRODUCT_ID`) |
| `4B1A`, `4B1E` | Maxwell headset on USB-C | afl, HC |
| `4B28`, `4B29`, `4B2A`, `4B2E` | Maxwell 2 dongles / USB-C | afl |
| `4BA8`, `4BA9` | Maxwell 2 ANC dongles | afl |

## Transport: HID reports

The control interface is the HID interface whose report descriptor contains vendor usage page
`0xFF13` (HW: interface 0 of the 4B19 dongle, next to 5 audio interfaces). It declares output
report `0x06` and input report `0x07`, 61 bytes each, plus consumer-control (`0x0C`) and
telephony (`0x05`) reports for the media keys and the mic. There is an interrupt-IN endpoint
only, so commands go out with `SET_REPORT` and replies are polled with `GET_REPORT`:

- Linux: `write()` to `/dev/hidrawN` sends `SET_REPORT` with wValue `0x0206`; the
  `HIDIOCGINPUT(62)` ioctl sends `GET_REPORT` with wValue `0x0107`. Replies do not arrive as
  interrupt reports (HW: `read()` sees nothing while `GET_REPORT` returns them). Needs
  Linux 5.11+.
- The APK (`MaxwellDongleManagerImpl.writeCmd` / `readHidCommand`) uses wValue `0x0106` and
  `0x0207`: report types swapped relative to the HID spec. The firmware evidently ignores the
  report type.

```
06 <len> <route> <RACE bytes, up to 59> <zero padding to 62 bytes>   output
07 <len> <route> <RACE bytes, up to 59> <stale bytes>                input
```

- `len`: number of valid RACE bytes. An input report with `len = 0` means "nothing new"; the
  bytes after `len` are leftovers and must be ignored.
- `route`: `0x00` = the device on the cable (the dongle, or the headset on USB-C); `0x80` =
  relay to the headset. Replies carry the route of their request (HW), and audezectl only
  accepts a reply on the route it asked on. The APK names both values
  (`HID_COMMAND_DONGLE = 0`, `HID_COMMAND_HEADSET = -128`) but only ever sends `0x00`: it
  uses USB solely to update the dongle. Relaying with `0x80` is established by HC, afl and HW.
- RACE packets form a byte stream: one report can carry several packets and a packet can span
  several reports (an 844-byte NVKEY read spans 15).
- A long packet must be paced. HW: an 852-byte NVKEY write sent as 15 back-to-back reports got
  no reply and changed nothing; with 15 ms between reports it was acknowledged and stored.
  4-report packets work either way. 15 ms is the APK's `DELAY_USB_COMMAND_SHORT`; audezectl
  waits that long between the reports of every multi-report packet.

Timing: the APK waits 100 ms between polls (`DELAY_USB_COMMAND`); HC uses 50 ms and a 1.25 s
timeout, as audezectl does, reading back to back while data flows.

### Stuck dongle

HW, first thing on 2026-12-21: the dongle accepted writes but every `GET_REPORT` came back
with `len = 0`, even for requests addressed to the dongle itself. Replugging fixed it. afl and
HC report the same thing (HC issues #460, #573). audezectl reports this as
"the dongle does not answer, not even for itself".

### Sharing the dongle

Replies carry no sequence number, so two programs polling the same node steal each other's
replies (mpeq observed this with Audeze's own app running). audezectl and audezectl-tray take
an advisory `flock` on the hidraw node for each request, and for whole sequences such as an
EQ save. Programs that do not lock (HC, mpeq, Audeze's app in a VM) can still interfere.

## RACE packets

```
<head> <kind> <length le16> <id le16> <payload>
```

- `head`: `0x05`; `0x15` for the firmware-update family (the APK's `FOTA_REQUEST_HEADER`, which
  jadx prints as `FotaStatusCode.FOTA_ERRCODE_BATTERY_LOW` = 0x15).
- `kind`: `0x5A` request (expects a response), `0x5B` response, `0x5C` request without
  response / device notification, `0x5D` indication (`RaceType`).
- `length` counts the id and the payload.

The app builds requests as hex strings, `"055A" + length + id + payload`
(`CreateCommandHelperKt.createAirohaCmdSettings`), and parses replies by scanning for `05 5B`,
`05 5D`, `15 5B`, `15 5D` (`AirohoParseCommandHelper`).

### Unsolicited packets

HW (4B19): the dongle announces the headset's link on its own route (`0x00`).

```
05 5D 0E 00 B1 2C 00 02 01 01 xx xx xx xx xx xx 80 01    connected
05 5C 03 00 80 2C 03
05 5D 0E 00 B1 2C 00 02 00 01 xx xx xx xx xx xx FF 00    disconnected
05 5C 03 00 80 2C 01
```

`0x2C80` carries 3 for connected and 1 for disconnected. `0x2CB1` comes with it; the bytes shown
as `xx` look like a Bluetooth address and are left out, and its other fields are not decoded.

- One to two seconds after either event the dongle resets: it leaves the USB bus for about 2 s and
  returns, often under another hidraw number. Reads fail with `EPROTO` meanwhile.
- After a reset the dongle may replay a backlog of old replies and events, so an event is a cue to
  read the state, not the state itself.
- Nothing was announced for mic mute, chat mix, noise filter or charging; those have to be read.
  The volume wheel sends ordinary media keys (interrupt report `0x0C`).
- A read of one setting takes about 120 ms (15 reads each of four settings: 116-123 ms); an idle
  `GET_REPORT` takes 0.2 ms.
- Reading settings does not hold off auto power-off: set to 5 min, with the tray reading about three
  settings a second and no audio playing, the headset switched off 5 min 0 s after connecting.

## Commands

| Id | Airoha name | Used for |
|---|---|---|
| `0x0900` | `RACE_HOSTAUDIO_MMI_SET_ENUM` | write a setting |
| `0x0901` | `RACE_HOSTAUDIO_MMI_GET_ENUM` | read a setting |
| `0x09FD` | `RACE_HOSTAUDIO_PEQ_SAVE_STATUS` | SDK EQ save path (not used) |
| `0x0A00` / `0x0A01` | `RACE_NVKEY_READFULLKEY` / `WRITEFULLKEY` | SDK EQ save path (not used) |
| `0x0A03` | `RACE_NVKEY_RECLAIM` | check that a record fits before writing it |
| `0x0A09` | `RACE_RELOAD_NVKEY_TO_RAM` | not used |
| `0x0A0C` | `RACE_NVKEY_READFULLKEY_RETURN_NVID` | read an NVKEY record |
| `0x0A0D` | `RACE_NVKEY_WRITEFULLKEY_RETURN_NVID` | write an NVKEY record |
| `0x0CD6` | `RACE_BLUETOOTH_TWS_GET_BATTERY` | battery level |
| `0x0E03` | `DSP_REALTIME_PEQ` | load EQ coefficients without saving (not used) |
| `0x1009` | (none) | "is Bluetooth the active channel" (APK `isActiveBtChanel`) |
| `0x1101` | `RACE_MMI_KEY_COMMAND` | inject a key event; payload `95 00` = factory reset (not used) |
| `0x1C07` | `RACE_FOTA_GET_VERSION` | firmware version |
| `0x2C82` | `RACE_SET_MMI_COMMON_CONFIG` | write a parameter |
| `0x2C83` | `RACE_GET_MMI_COMMON_CONFIG` | read a parameter |

The two bytes after a setting key or parameter (`<key> 00`) are a little-endian 16-bit module
id: Airoha's own stages (`PeqStageGetPeqGrpIdx`, `MmiStage*`) build them that way.

The dongle's own command set in the APK (`MaxwellDongleControlsManagerImpl`) is firmware update
only (`0x1C00`-`0x1C0A`, storage `0x04xx`). audezectl does not update firmware.

### Request and reply layouts

Payloads only (after the id). All seen on HW.

| Command | Request | Reply |
|---|---|---|
| read setting | `<key> 00` | `5B`: `<key> 00 <status> <value>` |
| write setting | `<key> 00 <value>` | `5B`: `<key> 00 <status>` |
| read parameter | `<param> 00` | `5B`: `<status> <param> 00 <value...>` |
| write parameter | `<param> 00 <value...>` | `5B`: `<status> <param> 00` |
| battery | `00` | `5B`: `<status>`, then `5D`: `<status> <role> <percent>` |
| firmware version | `00` | `5B`: `<status>`, then `5D`: `<status> <role> <len> <ASCII>` |
| NVKEY read | `<key le16> <max len le16>` | `5B`: `<status> <key le16> <len le16> <data>` |
| NVKEY write | `<key le16> <data>` | `5B`: `<status> <key le16>` (HW: `05 5B 05 00 0D 0A 00 2F E4`) |
| reclaim | `<size le16>` | `5B`: `<flag>`; **non-zero = fits** |

`status` is `0x00` for success. Reclaim is the exception: Airoha's SDK treats a non-zero reply
as success (`PeqStageReclaimNvkey`), and mpeq's firmware research found it only reads capacity
counters, so it checks for room rather than making it.

## Settings

| Setting | Command / key | Encoding | Source | HW |
|---|---|---|---|---|
| EQ preset | enum `0x00` | 1 Audeze, 2 Treble Boost, 3 Bass Boost, 4 Immersive, 5 Competition, 6 Footsteps, 7-10 Preset 1-4 | APK `EqualizerViewModel` (the app numbers custom presets 101-104 internally, `AirohaHeadsetEqualizerImpl`) | read |
| Voice prompt level | enum `0x20` | 0-15, 0 = off | APK (`fragment_settings.xml`: `max="15"`), HC | read (7) |
| Mic mute | enum `0x22` | `00` muted, `FF` unmuted | APK `getMicMute`, HC | read |
| Noise filter | enum `0x24` | 0 off, 1 low, 2 high | HC (not in the Android app) | read (2) |
| Earcup balance | enum `0x25` | `0x80` centre, `0x86` (slider's left end) .. `0x7A` (right end) | APK `EarcupBalanceMapperImplKt` | read; physical direction unverified |
| Volume limiter | enum `0x28` | write `88` on, `8E` off; read `87`/`88` on, `8D`/`8E` off | APK `getInEuropeState` / `setInEuropeState` | read (`88`) |
| Headset type | enum `0x2B` | 1 PlayStation, 2 Xbox | APK `getHeadsetType` | read |
| Sidetone level | enum `0x2C` | 0..max | APK, HC | read, **written** |
| Sidetone max | enum `0x2D` | 31 | APK, HC | read |
| Auto power-off | param `0x01` | `<enabled le16> <seconds le16>`, twice; the app offers 5, 10, 15, 30, 45, 60, 90, 120, 240, 360 min or never | APK `setAutoShutDown`, `SettingsFragment` | read (900 s) |
| Sidetone gain | param `0x06` | i16; reads `e3 ff` (-29) | RE review on HW | read; not used |
| Sidetone on/off | param `0x07` | 1 on, 0 off | APK, Airoha `MmiStageSetSidetoneState`, HW | read, **written** |
| Chat mix | param `0x0B` | 0-20, 10 = even; 0 = game side per HC | APK (`AIROHO_MIX_MAX = 20`), HC | read (10); direction unverified |

audezectl only writes the auto-off values the app offers, and only changes the volume limiter
on an original Maxwell: a Maxwell 2 reads a placeholder (`0x80`) there (afl), and `0x8E` raises
the amplifier gain.

### Sidetone

Parameter `0x07` is 1 when sidetone is on. Airoha's `MmiStageSetSidetoneState` writes
`on ? 1 : 0`. Audeze's app arrives at the same thing through two inversions:
`AirohaHeadsetControlsManagerImpl.getSideTone` reports "disabled" (`== 1` → `false`, negated),
and the control screen shows and writes the negation of that (`ControlFragment`: the switch
shows `!value`, toggling calls `setSideTone(!checked)`). HW, by ear: audible while the
parameter read 1 at level 31/31; writing 0 silenced it; writing 1 brought it back.

HC reports that *any* write of this parameter toggles sidetone on an original Maxwell. The HW
test only wrote values that differed from the current state, which cannot tell "set" from
"toggle", so audezectl writes it only when the state needs to change: correct either way.

HC also reports that writing the sidetone level switches sidetone on. Not tested: it was
already on.

## Custom EQ

Custom presets 7-10 are stored in NVKEY records, slot `s` = 0..3:

| Key | Content | Size |
|---|---|---|
| `0xEF00 + s` | slider record | 185 bytes |
| `0xE42C + s` | biquad coefficients | 844 bytes |
| `0xEF10 + s` | "UI ext" record (category 101-104, bands, rate) | written by the SDK path only |

Only the coefficients change the sound (afl).

### Where the keys come from

Airoha's SDK finds them through two tables (`AirohaPeqMgr`, `PeqStageReadAudiPath`,
`PeqStageReadPeqSubset`). On the AB158x family their keys are `NVKEY_AUDIO_PATH = 0xE401` and
`NVKEY_AUDIO_GROUP_BASE = 0xE402`, and coefficient keys start at `0xE410`
(`0xE42C` = `0xE410` + 28; on other chips the bases are `0xF233`/`0xF234`/`0xF260`).

- `0xE401`: `u16 count`, then `{ u16 path, u16 group table key }`; the SDK edits path 0.
- group table (`0xE402` on the Maxwell): `u16 groups`, then for each group `u16 entries` and
  entries of `{ u16 index, u16 coefficient key }`. Group `n` belongs to preset `n + 1`. HW:
  ten groups; Audeze (1) has `0xE410` and `0xE42A` (the per-source tuning), presets 2-6 one
  key each, presets 7-10 exactly `0xE42C`-`0xE42F`. Airoha's SDK writes the same layout when
  it creates a group (`01 00` `01 00 00 00` `<key>`).

Before writing, audezectl reads both tables and refuses unless path 0's group table parses
exactly and the slot's preset group holds the slot's coefficient key alone, and unless both of
the slot's current records decode as EQ records.

### Saving

The Android app saves custom presets through Airoha's generic PEQ manager over Bluetooth
(`AirohaPeqMgr.setEQSetting`): it reads the tables above, appends the coefficient key to the
group table if missing, writes the coefficients and the UI ext record with `0x0A01`, reports
`0x09FD`, and loads the curve live with `0x0E03`. Audeze's desktop app writes the two keys
directly (afl, mpeq). audezectl follows the desktop app, after the table check above:

1. read both records; the CLI saves them to `$XDG_STATE_HOME/audezectl/backups/`;
2. check the tables and records, and that the slot still holds what was read;
3. reclaim (check room), write the coefficients, read them back and compare;
4. reclaim, write the slider record, read it back;
5. if anything fails once writing has started, write both previous records back, and report
   if that fails too;
6. select the preset, switching to another slot first if it is already active so the DSP
   reloads, with voice prompts muted meanwhile (the app does this around EQ updates,
   `AirohaHeadsetEqualizerImpl.updateBand`).

### Slider record (`PeqUiDataStru`)

```
<keep rescale u8 = 1> <rescale value 4 bytes = 0>
10 x { <enable u8 = 1> <type u8 = 2> <freq x100 i32> <gain dB x100 i32> <bandwidth x100 i32> <Q x100 i32> }
```

All little-endian. Type 2 is a peaking filter (Airoha `PeqBandInfo`: 0 and 1 pass filters,
2 peaking, 3 low shelf, 4 high shelf). Bands are 32, 64, 125, 250, 500, 1k, 2k, 4k, 8k, 16k Hz
with Q = 2, so bandwidth = f / 2 (APK `toEQIDParams`: `setBandType(2)`, `setQValue(2.0f)`).
Sliders are whole dB from -12 to +12 (`AudezeBandsConverterKt`); audezectl accepts whole dB
only.

### Coefficient record

```
<rate count le16 = 4> <00 00>
4 x { <rate id le16> <word count le16 = 0x67> <stage count le16 = 10>
      10 x { b0 b1 b2 a1 a2 }   (a0 = 1)
      <output gain word> }
```

Rate ids (`com.airoha.libpeq.constant.Rate`): 1 = 44.1 kHz, 2 = 48 kHz, 5 = 88.2 kHz,
6 = 96 kHz (`AirohaPeqMgr.genSaveCoefPayload`, `CoefParamStruct`). The Android app iterates a
`HashMap` when it writes the blocks, so their order may vary; `eq check` matches them by id.

Words are signed 24-bit fixed point with 23/22/23/22/23 fractional bits for b0/b1/b2/a1/a2
and 18 for the gain, stored as two little-endian u16s: the top 16 bits, then the low 8 bits
shifted up (`ff 7f 00 ff` = `0x7FFFFF`); +1.0 saturates to `0x7FFFFF`.

Airoha computes them in `libnative-peq.so` (`NativePeq.generateCofe` / `changeRescaleCofe`).
audezectl reproduces it as follows (RE review of the disassembly; constants at `0x2ca88` (2π)
and `0x2ca90` (1.19)):

- RBJ peaking biquads at the band centres, Q = 2, stages ordered by gain, highest first; equal
  gains keep frequency order. The native comparison truncates gain differences to integers,
  one reason audezectl accepts whole dB only.
- Every stage's numerator is divided by `m = max(|b0|, |b1|/2, |b2|)`: down for boosts, **up
  for cuts**. The output gain is `1.19 × Π m`, and stage 0 is also divided by 1.19.
- Rounding is `floor(x + 0.5)`.
- When the cascade would peak at or above +12.04 dB, stage 0 is also divided by
  `peak / 4`, holding the peak at +12 dB. **Not checked against vendor output**: no known
  record exercises it. audezectl estimates the peak on a dense frequency grid.
- The output gain is capped at 8 (+18.06 dB). The disassembly also has a guard on an
  intermediate response that audezectl does not reproduce; it only matters for extreme curves.

Checked byte for byte:

| Record | Source | Gains |
|---|---|---|
| `a6be633b…` | a custom preset read from a Maxwell, regenerated by Audeze's DLL (mpeq `PROOF.md`); HW: written by audezectl to Preset 4 and read back identical | 3 5 7 4 -4 -2 3 0 5 0 |
| `4568df99…` | saved by Audeze's Windows app on a Maxwell (afl issue #11) | 5 3 1 2 6 2 1 3 6 7 |
| `60dad9fc…` | factory flat record (afl, Maxwell 2; HW: all four slots of the 4B19) | flat |
| 11 cases | Audeze's DLL output (mpeq `compile.json`, peak filters, no preamp) | various |

audezectl 0.1 and audezeforlinux clamp `m` to at least 1, so their curves with cuts differ from
Audeze's (`d0b4db08…` instead of `a6be633b…` for the first row). afl's "cut" test vector was
generated by afl itself. The difference is gain-neutral but changes the fixed-point precision.

## Comparison with audezeforlinux

They agree on the framing, the RACE layer, the commands and most encodings. Differences:

| Topic | afl | Here |
|---|---|---|
| EQ coefficients | clamps the stage normalisation, Q 1.41 by default | Audeze's algorithm (normalises cuts up), Q 2 |
| First 2 bytes of an EQ band | "band tag `0x0201`" | enable flag `01` + type `02` (peaking), from `PeqBandInfo` |
| `0x0A03` | "storage capacity query" | the same thing; Airoha calls it `RACE_NVKEY_RECLAIM` |
| Earcup balance (`0x25`), headset type (`0x2B`), auto-off choices | not covered | from the APK |
| Volume limiter | `<= 136` read as on | APK: `87`/`88` on, `8D`/`8E` off, anything else unknown |
| EQ write guard | none | checks the `0xE401`/group tables and the current records first |

## Reproducing

```sh
# the app is com.audeze.penrose
adb shell pm path com.audeze.penrose
adb pull <each path printed> re/apk/
jadx -d re/jadx re/apk/base.apk
unzip re/apk/split_config.arm64_v8a.apk 'lib/*' -d re/lib   # native EQ library
```

Starting points under `re/jadx/sources/com/embodyvr/immerse/immerse/`:

- `airoho/controls/AirohaHeadsetControlsManagerImpl.java`: every setting
- `airoho/equalizer/AirohaHeadsetEqualizerImpl.java`: EQ
- `feature/control/ControlFragment.java`: what the control screen shows and writes
- `usb/maxwell/MaxwellDongleManagerImpl.java`: HID framing
- `../../../airoha/libbase/RaceCommand/constant/RaceId.java`: command names
- `../../../airoha/libpeq/`: EQ record formats and the SDK's save path

`audezectl -vv <command>` prints every report, and `audezectl raw <id> <payload>` sends any
request. `raw` takes the command id as a number (`2c83`), not in wire byte order (`83 2c`).
