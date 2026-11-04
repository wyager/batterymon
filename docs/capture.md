# Capture firmware: what it collects and how to get it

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
   - send Modbus read requests (renogy-bt framing, replies as notifications)
     for battery blocks 5000/5017/5042(11 regs)/5122/5223. Writes go only to
     `0xFFD1` (BT-1/BT-2 modules) or `0xFF02` (RBT...TM). Uses the id that
     answered last time (48 for the TM), falling back to 255;
   - every 10th session (and the first), sweep registers 5000..5400 in
     20-register blocks;
   - log every raw request/response and decode the known blocks.

### RBT12100LFPTMBT (what we found)

- GATT: `1800`, `1801`, `180a`, then vendor service `ff00` with `ff01`
  (read|notify, Modbus replies) and `ff02` (read|write_nr, Modbus requests),
  and the Telink OTA service `00010203-0405-0607-0809-0a0b0c0d1912`.
- **Reading `ff01`/`ff02` never completes**: the ATT read times out after 30 s
  and the battery disconnects. Never read them, and never write to the Telink
  OTA service.
- Modbus id 48. 4900..4999 → exception 2 (illegal address); 5000..5260 answer.
- Cell voltages are 0.1 V resolution (all four read 3.3 V).

The Renogy battery only takes one BLE connection at a time. While the phone
app is connected, sessions fail with a connect timeout.

## Endpoints (port 80)

| Path | |
|---|---|
| `GET /status.json` | **for polling**: battery + solar readings in SI units, `null` if unknown, `age_s` per device |
| `GET /` | build id, boot/OTA state, Victron + Renogy summary |
| `GET /devices` | every advertiser with raw `adv=`/`rsp=` hex |
| `GET /log?since=N` | event lines `seq t_ms text` with seq > N (128-line ring) |
| `GET /gatt` | last Renogy GATT dump |
| `GET /renogy` | decoded battery values + latest raw Modbus reply per block |
| `GET /victron` | decoded solar charger values |
| `PUT /ota` | firmware image, `Authorization: Bearer $(cat keys/ota.token)` |
| `POST /reboot` | same auth |

## Scripts

- `scripts/collect.sh <ip> [poll_s]`: snapshots all pages into
  `captures/<timestamp>/` and appends new log lines to `captures/events.log`
  (picks up where it left off, and starts over after a reboot; `captures/` is
  gitignored). Each line is `<boot_epoch> <seq> <t_ms> <text>`, so a line's
  wall-clock time is `boot_epoch + t_ms/1000`.
- `scripts/find.sh [prefix] [first] [last]`: finds the board by probing HTTP
  status pages (default 10.20.7.100-200).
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
