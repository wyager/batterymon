# Hardware notes: Olimex ESP32-POE-ISO

## SoC
- ESP32-WROOM-32 (classic ESP32, dual-core Xtensa LX6). Needs the Xtensa Rust
  toolchain (`espup install`), target `xtensa-esp32-none-elf`.
- Has BLE (Bluetooth Low Energy) + Wi-Fi radio, plus a built-in Ethernet MAC.

## Programming / reset (no human needed)
- Micro-USB goes to a CH340 USB-UART bridge with the standard DTR/RTS -> EN/GPIO0
  auto-reset circuit. `espflash` can put the chip in bootloader mode, flash it,
  reset it and show logs over USB alone. No JTAG and no button presses needed.
- The ISO variant has 3 kV isolation between the PoE/Ethernet side and the ESP32,
  so USB and PoE can be connected **at the same time** (the non-ISO ESP32-POE can't).
- macOS has a built-in CH34x driver; the port shows up as `/dev/cu.usbserial-*` or
  `/dev/cu.wchusbserial*`.
- Olimex says the board is unreliable above 115200 baud. If flashing at higher
  speeds is flaky, use `espflash flash --baud 115200`.
- Don't drive GPIO3 (U0RXD) as an output: it back-powers the CH340.
- JTAG (GPIO12-15) is mostly unusable here: GPIO12 is the PHY power enable.
  Debugging is printf-style over USB serial (`esp-println`).

## Ethernet
- PHY: LAN8720 (the LAN87xx family), MDIO address 0.
- MDC = GPIO23, MDIO = GPIO18, PHY power enable = GPIO12 (drive high).
- RMII REF_CLK: the ESP32 *outputs* 50 MHz on GPIO17 (APLL, `EMAC_CLK_180`).
  WROVER variants use GPIO0 instead.
- RMII data pins are fixed on the ESP32: TXD0=19, TXD1=22, TX_EN=21, RXD0=25,
  RXD1=26, CRS_DV=27.
- esp-hal >= 1.2.0 has a native EMAC driver (`esp_hal::ethernet`) with an
  embassy-net adapter. We use `clock::ApllClock::new(GPIO17)` + `GenericPhy::new(0)`
  (see `src/eth.rs`).
- **Verified on hardware (2026-11-03):** link up at 100M, DHCP works, and HTTP
  works with BLE scanning running at the same time (50/50 status pages, 20/20
  3 KB multi-segment responses). The APLL/Wi-Fi warning in esp-hal's docs doesn't
  seem to affect BLE.
- **Checksum offload is broken on this chip (rev v3.1).** esp-hal 1.2.2 offloads
  IP/TCP checksums to the EMAC. The checksums it inserts are wrong for anything
  beyond small frames: handshakes and tiny responses work, responses over
  ~200 bytes never arrive. We use a patched esp-hal; see `patches/README.md`.
- Ping from another subnet gets no reply, though TCP works. Probably the router
  filtering ICMP between VLANs. Not verified from the same subnet.

## Free GPIOs on the UEXT/EXT headers
See the Olimex schematic (Rev. B or later) before using any other pins.
