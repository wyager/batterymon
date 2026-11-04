//! Everything the firmware has observed, shared between the BLE task and the
//! HTTP server.
//!
//! - [`DEVICES`]: one row per BLE advertiser (latest advert + scan response).
//! - [`LOG`]: a ring buffer of text events with increasing sequence numbers,
//!   so a client can poll `/log?since=N` and never miss or repeat a line
//!   (unless it falls more than [`LOG_LINES`] behind).
//! - [`RENOGY`] / [`VICTRON`]: latest results for the devices we care about.

use core::{
    cell::RefCell,
    fmt::{self, Write as _},
};

use bt_hci::param::{AddrKind, BdAddr, LeAdvEventKind};
use embassy_sync::blocking_mutex::{Mutex, raw::CriticalSectionRawMutex};
use embassy_time::Instant;
use heapless::{String, Vec};
use trouble_host::prelude::AdStructure;

use crate::{
    hex::Hex,
    victron::{self, SolarCharger},
};

type Shared<T> = Mutex<CriticalSectionRawMutex, RefCell<T>>;

// ── Event log ──────────────────────────────────────────────────────────────

pub const LOG_LINES: usize = 128;
pub const LINE_CAP: usize = 168;

pub struct LogLine {
    pub seq: u32,
    pub t_ms: u64,
    pub text: String<LINE_CAP>,
}

pub struct EventLog {
    lines: heapless::Deque<LogLine, LOG_LINES>,
    next_seq: u32,
}

impl EventLog {
    const fn new() -> Self {
        Self {
            lines: heapless::Deque::new(),
            next_seq: 1,
        }
    }

    fn push(&mut self, args: fmt::Arguments<'_>) {
        let mut text = String::new();
        // Over-long lines are truncated rather than dropped.
        let _ = TruncatingWriter(&mut text).write_fmt(args);
        if self.lines.is_full() {
            self.lines.pop_front();
        }
        let line = LogLine {
            seq: self.next_seq,
            t_ms: Instant::now().as_millis(),
            text,
        };
        self.next_seq = self.next_seq.wrapping_add(1);
        let _ = self.lines.push_back(line);
    }

    pub fn iter_since(&self, since: u32) -> impl Iterator<Item = &LogLine> {
        self.lines.iter().filter(move |l| l.seq > since)
    }

    pub fn last_seq(&self) -> u32 {
        self.next_seq.wrapping_sub(1)
    }
}

/// Writes as much as fits and silently drops the rest.
struct TruncatingWriter<'a, const N: usize>(&'a mut String<N>);

impl<const N: usize> fmt::Write for TruncatingWriter<'_, N> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for c in s.chars() {
            if self.0.push(c).is_err() {
                break;
            }
        }
        Ok(())
    }
}

pub static LOG: Shared<EventLog> = Mutex::new(RefCell::new(EventLog::new()));

/// Record an event in [`LOG`] and mirror it to the serial log.
#[macro_export]
macro_rules! event {
    ($($arg:tt)*) => {{
        $crate::capture::log_event(format_args!($($arg)*));
    }};
}

pub fn log_event(args: fmt::Arguments<'_>) {
    log::info!("{}", args);
    LOG.lock(|l| l.borrow_mut().push(args));
}

// ── Devices ────────────────────────────────────────────────────────────────

pub const MAX_DEVICES: usize = 48;
pub const MAX_ADV_LEN: usize = 31;
pub const NAME_CAP: usize = 32;
/// Interesting devices log payload changes at most this often (Victron's
/// payload changes every second and would flush everything else out).
const CHANGE_LOG_INTERVAL: embassy_time::Duration = embassy_time::Duration::from_secs(30);

/// Why we care about a device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Interest {
    None,
    /// Name looks like a Renogy product (e.g. `RNG...`, `BT-TH-...`).
    Renogy,
    /// Advertises Victron manufacturer data.
    Victron,
}

#[derive(Clone)]
pub struct Device {
    pub addr: BdAddr,
    pub kind: AddrKind,
    pub rssi: i8,
    pub count: u32,
    pub last_seen: Instant,
    pub name: String<NAME_CAP>,
    pub adv: Vec<u8, MAX_ADV_LEN>,
    pub scan_rsp: Vec<u8, MAX_ADV_LEN>,
    pub interest: Interest,
    last_logged: Option<Instant>,
}

pub struct Devices {
    pub list: Vec<Device, MAX_DEVICES>,
    pub total_reports: u32,
}

pub static DEVICES: Shared<Devices> = Mutex::new(RefCell::new(Devices {
    list: Vec::new(),
    total_reports: 0,
}));

/// Formats a BD address the usual way (most significant byte first).
pub struct Addr<'a>(pub &'a BdAddr);

impl fmt::Display for Addr<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let a = self.0.raw();
        write!(
            f,
            "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
            a[5], a[4], a[3], a[2], a[1], a[0]
        )
    }
}

/// Builds a [`BdAddr`] from the usual display order (`11:39:17:a6:19:b3` → `[0x11, ...]`).
pub const fn addr_from_display(b: [u8; 6]) -> BdAddr {
    BdAddr([b[5], b[4], b[3], b[2], b[1], b[0]])
}

fn kind_str(k: AddrKind) -> &'static str {
    match k {
        AddrKind::PUBLIC => "public",
        AddrKind::RANDOM => "random",
        _ => "other",
    }
}

fn parse_name(data: &[u8]) -> Option<&[u8]> {
    AdStructure::decode(data).flatten().find_map(|s| match s {
        AdStructure::CompleteLocalName(n) | AdStructure::ShortenedLocalName(n) => Some(n),
        _ => None,
    })
}

pub fn manufacturer_data(data: &[u8]) -> Option<(u16, &[u8])> {
    AdStructure::decode(data).flatten().find_map(|s| match s {
        AdStructure::ManufacturerSpecificData {
            company_identifier,
            payload,
        } => Some((company_identifier, payload)),
        _ => None,
    })
}

fn classify(name: &str, data: &[u8]) -> Interest {
    if manufacturer_data(data).is_some_and(|(c, _)| c == victron::COMPANY_ID) {
        Interest::Victron
    } else if name.starts_with("RNG") || name.starts_with("BT-TH") || name.starts_with("RBT") {
        Interest::Renogy
    } else {
        Interest::None
    }
}

/// Called for every advertising report.
pub fn record_advert(
    kind: LeAdvEventKind,
    addr_kind: AddrKind,
    addr: BdAddr,
    rssi: i8,
    data: &[u8],
) {
    let now = Instant::now();
    let data = &data[..data.len().min(MAX_ADV_LEN)];
    let is_scan_rsp = kind == LeAdvEventKind::ScanRsp;

    DEVICES.lock(|d| {
        let mut d = d.borrow_mut();
        d.total_reports = d.total_reports.wrapping_add(1);

        let idx = match d.list.iter().position(|x| x.addr == addr) {
            Some(i) => i,
            None => {
                let dev = Device {
                    addr,
                    kind: addr_kind,
                    rssi,
                    count: 0,
                    last_seen: now,
                    name: String::new(),
                    adv: Vec::new(),
                    scan_rsp: Vec::new(),
                    interest: Interest::None,
                    last_logged: None,
                };
                if d.list.push(dev.clone()).is_err() {
                    // Table full: evict the stalest device that isn't one we care about.
                    let Some(i) = d
                        .list
                        .iter()
                        .enumerate()
                        .filter(|(_, x)| x.interest == Interest::None)
                        .min_by_key(|(_, x)| x.last_seen)
                        .map(|(i, _)| i)
                    else {
                        return;
                    };
                    d.list[i] = dev;
                    i
                } else {
                    d.list.len() - 1
                }
            }
        };

        let dev = &mut d.list[idx];
        let first = dev.count == 0;
        dev.rssi = rssi;
        dev.count = dev.count.wrapping_add(1);
        dev.last_seen = now;
        if let Some(n) = parse_name(data) {
            dev.name.clear();
            for &c in n.iter().take(NAME_CAP) {
                let _ = dev.name.push(if c.is_ascii_graphic() || c == b' ' {
                    c as char
                } else {
                    '?'
                });
            }
        }
        let slot = if is_scan_rsp {
            &mut dev.scan_rsp
        } else {
            &mut dev.adv
        };
        let changed = slot.as_slice() != data;
        if changed {
            slot.clear();
            let _ = slot.extend_from_slice(data);
        }
        let interest = classify(&dev.name, data);
        if interest != Interest::None {
            dev.interest = interest;
        }

        // Log every device once, and every payload change of interesting ones.
        let due = dev
            .last_logged
            .is_none_or(|t| now - t >= CHANGE_LOG_INTERVAL);
        if first || (changed && dev.interest != Interest::None && due) {
            dev.last_logged = Some(now);
            let ev = if is_scan_rsp { "rsp" } else { "adv" };
            crate::event!(
                "{} {} {} rssi={} name={:?} interest={:?} data={}",
                ev,
                Addr(&dev.addr),
                kind_str(dev.kind),
                rssi,
                dev.name.as_str(),
                dev.interest,
                Hex(data)
            );
        }
    });
}

/// The best Renogy candidate heard recently (strongest signal).
pub fn renogy_candidate(
    max_age: embassy_time::Duration,
) -> Option<(AddrKind, BdAddr, String<NAME_CAP>)> {
    let now = Instant::now();
    DEVICES.lock(|d| {
        d.borrow()
            .list
            .iter()
            .filter(|x| x.interest == Interest::Renogy && now - x.last_seen < max_age)
            .max_by_key(|x| x.rssi)
            .map(|x| (x.kind, x.addr, x.name.clone()))
    })
}

// ── Victron ────────────────────────────────────────────────────────────────

pub struct VictronState {
    pub addr: Option<BdAddr>,
    pub header: Option<victron::Header>,
    pub decoded: Option<SolarCharger>,
    pub last_error: Option<victron::DecodeError>,
    pub updated: Option<Instant>,
    pub updates: u32,
}

pub static VICTRON: Shared<VictronState> = Mutex::new(RefCell::new(VictronState {
    addr: None,
    header: None,
    decoded: None,
    last_error: None,
    updated: None,
    updates: 0,
}));

// ── Renogy ─────────────────────────────────────────────────────────────────

pub const GATT_DUMP_CAP: usize = 4096;
pub const MAX_MODBUS_RESULTS: usize = 48;
pub const MODBUS_RAW_CAP: usize = 96;

pub struct ModbusResult {
    pub device_id: u8,
    pub start: u16,
    pub count: u16,
    pub raw: Vec<u8, MODBUS_RAW_CAP>,
    pub status: &'static str,
    pub at: Instant,
}

/// Decoded battery values from the registers renogy-bt knows about.
#[derive(Clone, Default, Debug)]
pub struct RenogyBattery {
    /// Millivolts, one per cell.
    pub cell_mv: Vec<u16, 16>,
    /// Tenths of °C.
    pub temps_dc: Vec<i16, 16>,
    /// Centiamps (0.01 A), positive = charging.
    pub current_ca: Option<i16>,
    /// Decivolts (0.1 V).
    pub voltage_dv: Option<u16>,
    /// Milliamp-hours.
    pub remaining_mah: Option<u32>,
    pub capacity_mah: Option<u32>,
    // 5048..=5052, from Renogy's smart-LFP BMS register map (not in
    // renogy-bt). Values seen on the RBT12100LFPTMBT fit: 26 cycles,
    // 15.0 V / 8.8 V (3.75 / 2.2 V per cell), +120 A / -160 A.
    pub cycles: Option<u16>,
    /// Decivolts.
    pub charge_voltage_limit_dv: Option<u16>,
    /// Decivolts.
    pub discharge_voltage_limit_dv: Option<u16>,
    /// Centiamps.
    pub charge_current_limit_ca: Option<i16>,
    /// Centiamps; negative (discharge direction).
    pub discharge_current_limit_ca: Option<i16>,
    pub model: String<20>,
    pub device_id: Option<u16>,
}

pub struct RenogyState {
    pub target: Option<(AddrKind, BdAddr, String<NAME_CAP>)>,
    pub sessions: u32,
    pub sessions_ok: u32,
    pub last_session: Option<Instant>,
    pub last_error: String<96>,
    pub gatt_dump: String<GATT_DUMP_CAP>,
    pub results: Vec<ModbusResult, MAX_MODBUS_RESULTS>,
    pub battery: RenogyBattery,
    pub battery_updated: Option<Instant>,
    /// Modbus id that last answered (the RBT...TM uses 48, not 255).
    pub modbus_id: Option<u8>,
}

pub static RENOGY: Shared<RenogyState> = Mutex::new(RefCell::new(RenogyState {
    target: None,
    sessions: 0,
    sessions_ok: 0,
    last_session: None,
    last_error: String::new(),
    gatt_dump: String::new(),
    results: Vec::new(),
    battery: RenogyBattery {
        cell_mv: Vec::new(),
        temps_dc: Vec::new(),
        current_ca: None,
        voltage_dv: None,
        remaining_mah: None,
        capacity_mah: None,
        cycles: None,
        charge_voltage_limit_dv: None,
        discharge_voltage_limit_dv: None,
        charge_current_limit_ca: None,
        discharge_current_limit_ca: None,
        model: String::new(),
        device_id: None,
    },
    battery_updated: None,
    modbus_id: None,
}));

impl RenogyState {
    pub fn store_result(&mut self, r: ModbusResult) {
        if let Some(e) = self
            .results
            .iter_mut()
            .find(|e| e.start == r.start && e.count == r.count && e.device_id == r.device_id)
        {
            *e = r;
        } else if let Err(r) = self.results.push(r) {
            // Full: replace the oldest.
            if let Some(e) = self.results.iter_mut().min_by_key(|e| e.at) {
                *e = r;
            }
        }
    }
}
