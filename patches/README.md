# Vendored crate patches

## esp-hal (1.2.2 + ESP32 Ethernet checksum fix)

On ESP32 (seen on chip rev v3.1), the EMAC's hardware checksum offload is broken.
TX-inserted TCP checksums are wrong for anything beyond small segments, so peers
drop the frames. RX verification also misreports valid frames. Symptom: TCP
handshakes and tiny responses work, responses over a few hundred bytes never
arrive, and ping fails.

- Upstream issue: https://github.com/esp-rs/esp-hal/issues/6173
- Fixed on esp-hal `main` (chip properties `ethernet.{tx,rx}_checksum_offload = false`
  for esp32) but not in any release as of 1.2.2.
- Same finding in esp-emac 0.4.1:
  https://github.com/jethub-iot/esp-emac-rs/blob/main/CHANGELOG.md

The first commit adding `patches/esp-hal` is a pristine copy of the crates.io 1.2.2
source. The following commit is the patch itself; `git log -p patches/esp-hal`
shows it.

Remove this directory and the `[patch.crates-io]` entry in `Cargo.toml` once
esp-hal publishes a release with the fix.
