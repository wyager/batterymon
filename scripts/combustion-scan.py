#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.10"
# dependencies = ["bleak"]
# ///
"""Print Combustion Inc. BLE adverts heard by this computer's Bluetooth radio.

For checking src/combustion.rs against real devices without a board. Each
distinct manufacturer-data payload (company 0x09C7, company id stripped: the
same bytes `combustion::decode` takes) is printed once:

    <seconds> <advertiser> rssi=<dBm> <payload hex>

Usage: scripts/combustion-scan.py [seconds]     (default 30)

macOS hides Bluetooth addresses, so the advertiser is CoreBluetooth's
per-machine UUID (first 8 characters). The terminal app needs the Bluetooth
permission (System Settings > Privacy & Security).
"""
import asyncio
import sys
import time

from bleak import BleakScanner

COMPANY_ID = 0x09C7


async def main(seconds: float) -> None:
    start = time.monotonic()
    seen: set[tuple[str, bytes]] = set()

    def on_advert(device, advert) -> None:
        payload = advert.manufacturer_data.get(COMPANY_ID)
        if payload is None:
            return
        key = (device.address, bytes(payload))
        if key in seen:
            return
        seen.add(key)
        print(
            f"{time.monotonic() - start:7.2f} {device.address[:8]} "
            f"rssi={advert.rssi} {bytes(payload).hex()}",
            flush=True,
        )

    async with BleakScanner(on_advert):
        await asyncio.sleep(seconds)


if __name__ == "__main__":
    asyncio.run(main(float(sys.argv[1]) if len(sys.argv) > 1 else 30))
