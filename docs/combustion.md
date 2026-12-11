# Combustion firmware (`--features combustion`)

A second firmware for the same board (Olimex ESP32-POE-ISO). Instead of the
Renogy battery and the Victron charger it listens for
[Combustion Inc.](https://combustion.inc) thermometers and serves what they
broadcast. Everything shared with the battery firmware (Ethernet, HTTP, OTA
with rollback, watchdog, event log, `/devices`) is the same code.

**Status (2026-12-10): running on a board.** Flashed over USB, updated over
Ethernet (image validated after 60 s), and reading a probe and a Booster. The
decoder (`src/combustion.rs`) was first checked against a probe, a Giant Grill
Gauge and a Booster using a Mac's Bluetooth radio
(`scripts/combustion-scan.py`); those packets are its test vectors. Not yet
seen on the board: a Gauge (it wasn't advertising) and Instant Read adverts.

## What it reads

Combustion devices put their readings in unencrypted adverts (manufacturer
data, company id `0x09C7`), several times a second, so the firmware only
scans (passively: no scan requests, which would cost the devices battery). It
never connects. Spec:
<https://github.com/combustion-inc/combustion-documentation>.

- **Predictive Thermometer probes**: eight thermistors T1 (tip) to T8
  (handle) in 0.05 °C steps, which of them the probe takes as core / surface
  / ambient, probe number and color, low-battery and overheating flags. A
  probe is identified by its serial number (the app shows the same 8 hex
  digits), not its Bluetooth address.
- **Giant Grill Gauge**: its temperature (0.1 °C steps), sensor-present,
  overheating and low-battery flags, high and low alarms.
- **MeatNet nodes** (Booster, Display, Gauge, Engine) also repeat every probe
  they can hear, so a probe out of the board's range still shows up if a node
  in range hears it. Each probe entry says when it was last heard directly
  and when through a node.

Not in the adverts, so not available here: predictions (time remaining), food
safety state, session logs. Those need a connection to the probe or a node.

### Seen on real devices, not in the spec

- Adverts are one byte longer than the spec's tables (23 bytes after the
  company id for every type). Only the documented fields are required.
- A probe that is picked up sends Normal and Instant Read adverts in turn.
  The two are stored separately (`temps_c` and `instant_read_c`, each with
  its own age), so one doesn't blank the other.
- With no probe to repeat, the Booster sends a "repeated probe" advert that
  is all zeros (serial 0). It is ignored.
- The Booster's own advert (product type 5) carries its serial and bytes the
  spec doesn't describe; only the serial is decoded.
- The spec's overheating-sensor bit order contradicts itself, so only "any
  bit set" is reported.

## Endpoints

`/status.json`, `/` and `/combustion` (the same readings as text), plus the
shared `/devices`, `/log`, `/ota`, `/reboot`.

```console
$ curl http://<board>/status.json
{"build":"...","uptime_s":120,"firmware":"combustion",
 "probes":[{"serial":"10021BA9","id":1,"color":0,"age_s":0,
   "temps_age_s":0,"temps_c":[21.25,21.35,21.30,21.25,21.70,21.65,22.00,22.60],
   "core_c":21.25,"surface_c":21.65,"ambient_c":22.60,
   "core_sensor":1,"surface_sensor":6,"ambient_sensor":8,
   "instant_read_age_s":null,"instant_read_c":null,
   "battery_low":false,"overheating":false,
   "direct_age_s":0,"direct_rssi_dbm":-55,
   "relayed_age_s":1,"relayed_rssi_dbm":-50,"relayed_hops":1,"reports":812}],
 "gauges":[{"serial":"G000001C15","id":1,"age_s":0,"rssi_dbm":-57,"temp_c":23.20,
   "overheating":false,"battery_low":false,"battery_pct":100,
   "high_alarm":{"set":false,"tripped":false,"alarming":false,"set_point_c":-20.00},
   "low_alarm":{"set":false,"tripped":false,"alarming":false,"set_point_c":-20.00},
   "reports":240}],
 "nodes":[{"kind":"booster","serial":"CR1000DC4B","age_s":0,"rssi_dbm":-48,"reports":230}],
 "decode_errors":0}
```

- Entries are never dropped: a probe back in its charger stops advertising
  and its `age_s` grows. Treat anything older than a minute as gone.
- `relayed_rssi_dbm` is the node's signal, not the probe's.
- The Gauge always reports `battery_pct` 100 (its coin cells can't be
  gauged); use `battery_low`.
- Up to 8 probes, 4 Gauges and 8 other nodes; a full table gives up its
  stalest entry.

## Building and installing

```sh
FW=combustion scripts/flash.sh 30      # USB: flash and watch the boot log
FW=combustion scripts/ota.sh <ip>      # later updates over Ethernet
scripts/test-host.sh                   # decoder tests, on the build machine
scripts/combustion-scan.py 30          # what this computer's Bluetooth hears
```

Both firmwares build to the same ELF, so `GET /` prints `firmware battery` or
`firmware combustion` and `scripts/ota.sh` refuses to upload one variant to a
board running the other (`FORCE=1` overrides). The first install on a new
board is over USB.
