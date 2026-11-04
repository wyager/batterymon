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
   - **Victron**: manufacturer data with company id `0x02E1`. Adverts from
     `11:39:17:a6:19:b3` are decrypted with `keys/victron.key` and decoded as a
     solar charger record (see `src/victron.rs`).
2. **Renogy GATT session** with the strongest Renogy advertiser:
   - connect, map all services/characteristics, read every readable one,
     subscribe to every notify/indicate one;
   - send Modbus read requests (renogy-bt protocol: write to `0xFFD1`, replies as
     notifications) for the known battery blocks 5000/5017/5042/5122/5223. Uses
     device id 255, falls back to 48;
   - every 10th session (and the first), sweep registers 4900..5400 in
     20-register blocks;
   - log every raw request/response and decode the known blocks.

The Renogy battery only takes one BLE connection at a time. While the phone
app is connected, sessions fail with a connect timeout.

## Endpoints (port 80)

| Path | |
|---|---|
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
