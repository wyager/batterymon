# batterymon

> 🤖 **This project was written by [Claude](https://claude.com/claude-code)**
> (Anthropic's AI model), working in Claude Code with a human directing it,
> supplying the hardware and testing it in place. Code, docs and the protocol
> analysis came from Claude.

Firmware for an [Olimex ESP32-POE-ISO](https://www.olimex.com/Products/IoT/ESP32/ESP32-POE-ISO/)
that sits in a battery box, reads a **Renogy smart LiFePO4 battery** and a
**Victron SmartSolar MPPT** over Bluetooth LE, and serves their state over
Ethernet (PoE). Written in Rust (`no_std`) with [embassy](https://embassy.dev),
[esp-hal](https://github.com/esp-rs/esp-hal) and
[TrouBLE](https://github.com/embassy-rs/trouble).

```console
$ curl http://<board>/status.json
{"battery":{"voltage_v":13.3,"current_a":-1.24,"soc_pct":95.1,"cycles":26,
 "cell_v":[3.3,3.3,3.3,3.3],"temp_c":[29.9],...},
 "solar":{"charge_state_name":"off","battery_voltage_v":13.26,"pv_power_w":0,
 "yield_today_wh":410,...}}
```

## What it does

- **Victron:** decrypts the MPPT's "Instant Readout" BLE adverts (AES-128-CTR
  with the device's advertisement key) and decodes the solar charger record:
  charge state, battery voltage/current, PV power, yield today, load current.
- **Renogy:** connects over GATT and speaks Modbus RTU over BLE. It reads cell
  voltages, temperatures, current, voltage, remaining/total capacity, cycle
  count, BMS limits and model. Tested with an **RBT12100LFPTMBT** (built-in
  Bluetooth, which differs from renogy-bt's BT-1/BT-2 modules; see below).
- **HTTP on port 80:**
  - `/status.json` for polling.
  - Raw capture pages (`/devices`, `/log`, `/gatt`, `/renogy`, `/victron`)
    for reverse engineering.
- **Over-the-air updates** over Ethernet, behind a bearer token. A software
  rollback guard reverts to the previous image after 3 failed boots (panic or
  hang), and a watchdog resets hangs.

See [`docs/capture.md`](docs/capture.md) for the endpoints and capture cycle,
and [`docs/hardware.md`](docs/hardware.md) for board pinout and gotchas.

### Second firmware: Combustion thermometers

`--features combustion` builds a different firmware for the same board. It
reads [Combustion Inc.](https://combustion.inc) Predictive Thermometer probes,
the Giant Grill Gauge and MeatNet nodes from their BLE adverts and serves the
temperatures at `/status.json`. See [`docs/combustion.md`](docs/combustion.md).

### Renogy RBT...TM notes

The TM batteries don't use the `ffd0`/`ffd1` service that renogy-bt documents:

- Modbus requests go to `ff02` (write without response) in service `ff00`.
  Replies arrive as notifications on `ff01`.
- **Never read `ff01`/`ff02`:** the read never completes, and the battery
  drops the connection after the 30 s ATT timeout.
- The battery answers to Modbus id **48**, not 255.
- The battery also exposes the Telink OTA service. The firmware never writes
  to it.

## Building

Needs the Xtensa Rust toolchain from [`espup`](https://github.com/esp-rs/espup)
and [`espflash`](https://github.com/esp-rs/espflash).

```sh
. ~/export-esp.sh
cargo build --release
scripts/flash.sh 30        # flash over USB and capture 30 s of serial output
```

Secrets go in `keys/` (gitignored), and `build.rs` embeds them:

- `keys/victron.key`: the Victron advertisement key, hex (VictronConnect →
  product info → "Instant readout via Bluetooth" → show encryption data).
- `keys/ota.token`: any random string; enables `PUT /ota` and `POST /reboot`.

After that the board can stay in the box:

```sh
scripts/collect.sh <ip>   # snapshot all pages + append the event log
scripts/ota.sh <ip>       # build and upload new firmware
```

`FW=combustion` in front of `scripts/flash.sh` or `scripts/ota.sh` selects the
Combustion firmware. `scripts/test-host.sh` runs the unit tests of the
decoders that only need `core`.

### Patched esp-hal

`patches/esp-hal` is esp-hal 1.2.2 with a fix for the ESP32's broken Ethernet
checksum offload (esp-hal#6173). Without it, TCP responses over ~200 bytes
never arrive. See [`patches/README.md`](patches/README.md). esp-hal is
MIT/Apache-2.0 licensed by its authors.

## License

[MIT](LICENSE)
