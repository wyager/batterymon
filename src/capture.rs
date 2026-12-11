//! Everything the firmware has observed, shared between the BLE task and the
//! HTTP server.
//!
//! - [`DEVICES`]: one row per BLE advertiser (latest advert + scan response).
//! - [`LOG`]: a ring buffer of text events with increasing sequence numbers,
//!   so a client can poll `/log?since=N` and never miss or repeat a line
//!   (unless it falls more than [`LOG_LINES`] behind).
//! - [`RENOGY`] / [`VICTRON`]: latest results for the devices we care about
//!   (battery firmware).
//! - [`COMBUSTION`]: latest reading per thermometer (`combustion` firmware).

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
    combustion::{
        self, Advert, CentiCelsius, Gauge, NodeKind, NodeSerial, NormalReading, Probe,
        ProbeReading, ProbeSource,
    },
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
    /// Advertises Combustion Inc. manufacturer data.
    Combustion,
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
    let company = manufacturer_data(data).map(|(c, _)| c);
    if company == Some(victron::COMPANY_ID) {
        Interest::Victron
    } else if company == Some(combustion::COMPANY_ID) {
        Interest::Combustion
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
        // Not Combustion's: every advert differs (a node cycles through its
        // own and each probe's), and `record_combustion` logs what matters.
        let log_changes = matches!(dev.interest, Interest::Renogy | Interest::Victron);
        let due = dev
            .last_logged
            .is_none_or(|t| now - t >= CHANGE_LOG_INTERVAL);
        if first || (changed && log_changes && due) {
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
    /// Decrypted record bytes, including any undocumented trailing bits.
    pub plaintext: Vec<u8, 16>,
    pub last_error: Option<victron::DecodeError>,
    pub updated: Option<Instant>,
    pub updates: u32,
}

pub static VICTRON: Shared<VictronState> = Mutex::new(RefCell::new(VictronState {
    addr: None,
    header: None,
    decoded: None,
    plaintext: Vec::new(),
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

pub struct RenogyState {
    pub target: Option<(AddrKind, BdAddr, String<NAME_CAP>)>,
    pub sessions: u32,
    pub sessions_ok: u32,
    pub last_session: Option<Instant>,
    pub last_error: String<96>,
    pub gatt_dump: String<GATT_DUMP_CAP>,
    pub results: Vec<ModbusResult, MAX_MODBUS_RESULTS>,
    /// Every register read so far; decode with [`crate::renogy`].
    pub registers: crate::renogy::Registers,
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
    registers: crate::renogy::Registers::new(),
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

// ── Combustion ─────────────────────────────────────────────────────────────

pub const MAX_PROBES: usize = 8;
pub const MAX_GAUGES: usize = 4;
pub const MAX_NODES: usize = 8;

/// When and how strongly we last received something.
#[derive(Clone, Copy)]
pub struct Heard {
    pub at: Instant,
    pub rssi: i8,
}

pub struct ProbeEntry {
    /// The newest advert of any mode, whichever way it reached us (for the
    /// id, color and battery flag).
    pub latest: Probe,
    pub updated: Instant,
    /// The newest Normal-mode reading. Kept apart from `instant_read`: a
    /// probe being handled sends both kinds in turn.
    pub normal: Option<(NormalReading, Instant)>,
    pub instant_read: Option<(CentiCelsius, Instant)>,
    /// Last advert from the probe itself.
    pub direct: Option<Heard>,
    /// Last copy from a MeatNet node (the RSSI is the node's, not the
    /// probe's), and the hop count it carried.
    pub relayed: Option<(Heard, u8)>,
    pub reports: u32,
}

pub struct GaugeEntry {
    pub gauge: Gauge,
    pub heard: Heard,
    pub reports: u32,
}

/// A node that only announces itself (Booster, Display, Engine).
pub struct NodeEntry {
    pub kind: NodeKind,
    pub serial: NodeSerial,
    pub heard: Heard,
    pub reports: u32,
}

pub struct CombustionState {
    pub probes: Vec<ProbeEntry, MAX_PROBES>,
    pub gauges: Vec<GaugeEntry, MAX_GAUGES>,
    pub nodes: Vec<NodeEntry, MAX_NODES>,
    pub decode_errors: u32,
    pub last_error: Option<combustion::DecodeError>,
}

pub static COMBUSTION: Shared<CombustionState> = Mutex::new(RefCell::new(CombustionState {
    probes: Vec::new(),
    gauges: Vec::new(),
    nodes: Vec::new(),
    decode_errors: 0,
    last_error: None,
}));

/// Returns the entry `matches` picks, or a new one built by `new`. A full
/// table gives up its stalest entry (`heard_at`). The bool is true for a
/// new entry.
fn entry_for<T, const N: usize>(
    list: &mut Vec<T, N>,
    matches: impl Fn(&T) -> bool,
    heard_at: impl Fn(&T) -> Instant,
    new: impl FnOnce() -> T,
) -> (&mut T, bool) {
    if let Some(i) = list.iter().position(&matches) {
        return (&mut list[i], false);
    }
    let i = match list.push(new()) {
        Ok(()) => list.len() - 1,
        Err(fresh) => {
            let stalest = list
                .iter()
                .enumerate()
                .min_by_key(|(_, e)| heard_at(e))
                .map_or(0, |(i, _)| i);
            list[stalest] = fresh;
            stalest
        }
    };
    (&mut list[i], true)
}

/// Decodes one Combustion manufacturer-data payload (without the company
/// id) and stores it in [`COMBUSTION`]. Logs each device once, and probe
/// low-battery changes.
pub fn record_combustion(rssi: i8, payload: &[u8]) {
    let heard = Heard {
        at: Instant::now(),
        rssi,
    };
    let advert = combustion::decode(payload);
    COMBUSTION.lock(|c| {
        let mut c = c.borrow_mut();
        match advert {
            Err(e) => {
                c.decode_errors = c.decode_errors.wrapping_add(1);
                if c.last_error != Some(e) {
                    crate::event!("combustion decode error {:?} data={}", e, Hex(payload));
                }
                c.last_error = Some(e);
            }
            // Nothing to record: the node has no probe to repeat.
            Ok(Advert::NoProbeToRelay) => {}
            Ok(Advert::Probe { source, probe }) => {
                let (e, new) = entry_for(
                    &mut c.probes,
                    |e| e.latest.serial == probe.serial,
                    |e| e.updated,
                    || ProbeEntry {
                        latest: probe,
                        updated: heard.at,
                        normal: None,
                        instant_read: None,
                        direct: None,
                        relayed: None,
                        reports: 0,
                    },
                );
                if new {
                    crate::event!(
                        "combustion probe {} id={} {:?} rssi={} {:?}",
                        probe.serial,
                        probe.id,
                        source,
                        rssi,
                        probe.reading
                    );
                } else if e.latest.battery_low != probe.battery_low {
                    crate::event!(
                        "combustion probe {} battery_low={}",
                        probe.serial,
                        probe.battery_low
                    );
                }
                e.latest = probe;
                e.updated = heard.at;
                e.reports = e.reports.wrapping_add(1);
                match probe.reading {
                    ProbeReading::Normal(n) => e.normal = Some((n, heard.at)),
                    ProbeReading::InstantRead(t) => e.instant_read = Some((t, heard.at)),
                    ProbeReading::Unavailable => {}
                }
                match source {
                    ProbeSource::Direct => e.direct = Some(heard),
                    ProbeSource::Relayed { hops } => e.relayed = Some((heard, hops)),
                }
            }
            Ok(Advert::Gauge(gauge)) => {
                let (e, new) = entry_for(
                    &mut c.gauges,
                    |e| e.gauge.serial == gauge.serial,
                    |e| e.heard.at,
                    || GaugeEntry {
                        gauge,
                        heard,
                        reports: 0,
                    },
                );
                if new {
                    crate::event!(
                        "combustion gauge {} id={} rssi={} temp={:?}",
                        gauge.serial,
                        gauge.id,
                        rssi,
                        gauge.temperature
                    );
                }
                e.gauge = gauge;
                e.heard = heard;
                e.reports = e.reports.wrapping_add(1);
            }
            Ok(Advert::Node { kind, serial }) => {
                let (e, new) = entry_for(
                    &mut c.nodes,
                    |e| e.serial == serial,
                    |e| e.heard.at,
                    || NodeEntry {
                        kind,
                        serial,
                        heard,
                        reports: 0,
                    },
                );
                if new {
                    crate::event!("combustion {} {} rssi={}", kind.name(), serial, rssi);
                }
                e.kind = kind;
                e.heard = heard;
                e.reports = e.reports.wrapping_add(1);
            }
        }
    });
}
