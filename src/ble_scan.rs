//! Passive BLE advertisement capture.
//!
//! For now this just tracks every advertiser it hears, so we can check the
//! radio works next to Ethernet. Renogy/Victron decoding will build on it.

use core::cell::RefCell;

use bt_hci::param::{BdAddr, LeAdvReportsIter};
use embassy_sync::blocking_mutex::{Mutex, raw::CriticalSectionRawMutex};
use embassy_time::Instant;
use trouble_host::prelude::EventHandler;

/// Maximum number of distinct advertisers tracked. When full, the device
/// heard least recently is replaced.
pub const MAX_DEVICES: usize = 32;
/// Largest legacy advertising payload (31 bytes).
pub const MAX_ADV_LEN: usize = 31;

#[derive(Clone)]
pub struct Device {
    pub addr: BdAddr,
    pub rssi: i8,
    pub count: u32,
    pub last_seen: Instant,
    pub last_data: heapless::Vec<u8, MAX_ADV_LEN>,
}

#[derive(Default)]
pub struct ScanStats {
    pub total_reports: u32,
    pub devices: heapless::Vec<Device, MAX_DEVICES>,
}

impl ScanStats {
    const fn new() -> Self {
        Self {
            total_reports: 0,
            devices: heapless::Vec::new(),
        }
    }

    fn record(&mut self, addr: BdAddr, rssi: i8, data: &[u8], now: Instant) {
        self.total_reports = self.total_reports.wrapping_add(1);
        // Legacy adverts are at most 31 bytes; truncate defensively anyway.
        let data = &data[..data.len().min(MAX_ADV_LEN)];
        let last_data = heapless::Vec::from_slice(data).unwrap_or_default();

        if let Some(d) = self.devices.iter_mut().find(|d| d.addr == addr) {
            d.rssi = rssi;
            d.count = d.count.wrapping_add(1);
            d.last_seen = now;
            d.last_data = last_data;
            return;
        }

        let new = Device {
            addr,
            rssi,
            count: 1,
            last_seen: now,
            last_data,
        };
        log::info!("new BLE device {:02x?} rssi {}", addr.raw(), rssi);
        if let Err(new) = self.devices.push(new) {
            // Full: replace the stalest entry.
            if let Some(oldest) = self.devices.iter_mut().min_by_key(|d| d.last_seen) {
                *oldest = new;
            }
        }
    }
}

/// Shared between the BLE event handler and the HTTP server.
pub static STATS: Mutex<CriticalSectionRawMutex, RefCell<ScanStats>> =
    Mutex::new(RefCell::new(ScanStats::new()));

/// trouble-host event handler that feeds [`STATS`].
pub struct Recorder;

impl EventHandler for Recorder {
    fn on_adv_reports(&self, reports: LeAdvReportsIter<'_>) {
        let now = Instant::now();
        STATS.lock(|s| {
            let mut s = s.borrow_mut();
            for report in reports.flatten() {
                s.record(report.addr, report.rssi, report.data, now);
            }
        });
    }
}
