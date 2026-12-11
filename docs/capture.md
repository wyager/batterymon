# Capture firmware: what it collects and how to get it

This describes the default (battery box) firmware. The Combustion thermometer
variant shares the endpoints marked below and is described in
[`combustion.md`](combustion.md).

The board is meant to sit in the box (PoE only, no USB) and collect everything
needed to work out the Renogy and Victron data. Pull the data and update the
firmware over Ethernet.

## What it does

Repeats this cycle:

1. **30 s active BLE scan.** Records every advertiser (address, RSSI, name,
   raw advert and scan-response bytes). Logs each device once, plus payload
   changes (at most every 30 s) for devices we care about:
   - **Renogy**: name starts with `RNG`, `BT-TH` or `RBT`.
   - **Victron**: manufacturer data with company id `0x02E1`. Decrypted with
     `keys/victron.key` and decoded as a solar charger record (see
     `src/victron.rs`). Matched by the key-check byte, not by address: the
     SmartSolar advertises from `ff:39:f7:a6:19:b3`, not the MAC the app shows.
2. **Renogy GATT session** with the strongest Renogy advertiser:
   - connect, map all services/characteristics, read the readable ones in
     standard (0x18xx) services, subscribe to every notify/indicate one;
   - read every documented register (5000..5052, 5100..5141, 5200..5229) with
     Modbus function 0x03 in 20-register requests (renogy-bt framing, replies
     as notifications). Writes go only to `0xFFD1` (BT-1/BT-2 modules) or
     `0xFF02` (RBT...TM). Uses the id that answered last time (48 for the TM),
     falling back to 255;
   - log every raw request/response and cache the registers; `/status.json`
     decodes them (`src/renogy.rs`).

Register map: "Lithium Iron Battery BMS Modbus Protocol V1.7" (Suzhou RongSi /
Renogy, 2020), linked from renogy-bt:
<https://github.com/cyrils/renogy-bt/files/12444500/Lithium.Iron.Battery.BMS.Modbus.Protocol.V1.7.zh-CN.en.1.pdf>.
The 5200 block is writable on the battery (thresholds, shutdown, device id).
The firmware only ever reads.

### RBT12100LFPTMBT (what we found)

- GATT: `1800`, `1801`, `180a`, then vendor service `ff00` with `ff01`
  (read|notify, Modbus replies) and `ff02` (read|write_nr, Modbus requests),
  and the Telink OTA service `00010203-0405-0607-0809-0a0b0c0d1912`.
- **Reading `ff01`/`ff02` never completes**: the ATT read times out after 30 s
  and the battery disconnects. Never read them, and never write to the Telink
  OTA service.
- Modbus id 48. 4900..4999 → exception 2 (illegal address); 5000..5260 answer.
- Cell voltages are 0.1 V resolution (all four read 3.3 V).
- Identity strings: serial = model = `RBT12100LFPTMBT`, manufacturer `DGJBD`,
  software `D4` (the app's "VD4"), mainline `21`, manufacture `20`, protocol `1`.
- Doesn't match the doc: cell voltage alarms (5100) read `0xaa` (cells 1-4
  "above upper limit") while status1 shows no over-voltage; cell limits
  5200..5203 read 375/350/310/23, which fits no single unit. Both are exposed
  raw. Environment/heater temperature counts are 0 (their registers read 25.0).

### Victron Instant Readout limits

The solar charger advert carries only: charge state, error, battery voltage
(0.01 V), battery current (**0.1 A**), yield today (0.01 kWh), PV power (W) and
load current (0.1 A). **No PV voltage or PV current**, and the remaining bits of
the record are padding (`record_hex` in `/status.json` shows them). The app
gets PV voltage and 0.01 A current over a GATT connection. To get them here,
either read the charger's VE.Direct port over a UART (documented text
protocol, mV/mA resolution), or reverse engineer Victron's GATT protocol.

The Renogy battery only takes one BLE connection at a time. While the phone
app is connected, sessions fail with a connect timeout.

## Endpoints (port 80)

| Path | |
|---|---|
| `GET /status.json` | **for polling**: battery + solar readings in SI units, `null` if unknown, `age_s` per device |
| `GET /` | build id, `firmware battery`, boot/OTA state, Victron + Renogy summary |
| `GET /devices` | every advertiser with raw `adv=`/`rsp=` hex |
| `GET /log?since=N` | event lines `seq t_ms text` with seq > N (128-line ring) |
| `GET /gatt` | last Renogy GATT dump |
| `GET /renogy` | decoded battery values + latest raw Modbus reply per block |
| `GET /victron` | decoded solar charger values |
| | *(shared with the Combustion variant: `/`, `/status.json`, `/devices`, `/log`, `/ota`, `/reboot`)* |
| `PUT /ota` | firmware image, `Authorization: Bearer $(cat keys/ota.token)` |
| `POST /reboot` | same auth |

## Scripts

- `scripts/collect.sh <ip> [poll_s]`: snapshots all pages into
  `captures/<timestamp>/` and appends new log lines to `captures/events.log`
  (picks up where it left off, and starts over after a reboot; `captures/` is
  gitignored). Each line is `<boot_epoch> <seq> <t_ms> <text>`, so a line's
  wall-clock time is `boot_epoch + t_ms/1000`.
- `scripts/ota.sh <ip>`: builds, packages (`espflash save-image`) and uploads.
  Takes about 6 s for 460 KB.
- `scripts/flash.sh [s]`: USB flash + serial capture (bench only).

## OTA safety

`src/ota.rs`. An uploaded image boots in state `New`. A counter in RTC memory
counts boots, and if the image doesn't keep the network up for 60 s within 3
boots, the board marks it invalid and switches back to the previous slot. Panics
reset the chip (`custom_halt`), and an RTC watchdog (60 s, fed by `health_task`)
resets hangs. Both cases were tested on hardware (2026-11-03): `--features
crash-test` (panic at boot) and `--features hang-test` (busy loop) both rolled
back to the previous image after 3 attempts.

Not covered: an image that boots fine and keeps the network up for 60 s but
later breaks the network for good. Validate new images on the bench first if
they touch Ethernet.
