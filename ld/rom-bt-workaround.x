/* Workaround for https://github.com/esp-rs/esp-hal/issues/6408
 *
 * esp-wifi-sys-esp32 0.3.0 (IDF 6.1 BTDM blob) references these ESP32 ROM
 * functions, but esp-rom-sys 0.1.5's esp32.rom.ld doesn't define them. Upstream
 * added them in esp-hal commit 6fedea34e224; addresses copied from there.
 *
 * PROVIDE only defines a symbol if nothing else does, so this is harmless once
 * a fixed esp-rom-sys is released. Delete this file (and the build.rs lines)
 * at that point.
 */
PROVIDE ( ld_pscan_evt_start_cbk = 0x4003e924 );
PROVIDE ( ld_iscan_evt_start_cbk = 0x4003b58c );
PROVIDE ( ld_page_evt_start_cbk = 0x4003cf40 );
