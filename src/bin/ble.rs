//! BLE capture: alternating scan windows and Renogy GATT sessions.
#![allow(
    clippy::large_stack_frames,
    reason = "trouble-host's runner/scan/GATT futures are large. The task future is \
    statically allocated by embassy; only spawning briefly copies it via main's stack."
)]

use core::fmt::Write as _;
use core::sync::atomic::{AtomicBool, Ordering};

use batterymon::{
    capture::{self, Addr, ModbusResult, RENOGY, VICTRON},
    event,
    hex::{Ascii, Hex},
    modbus::{self, ReadRequest},
    victron::{self, AdvertisementKey, SolarCharger},
};
use bt_hci::{controller::ExternalController, param::LeAdvReportsIter};
use embassy_futures::{
    join::join,
    select::{Either, select},
};
use embassy_time::{Duration, Instant, Timer, with_timeout};
use esp_radio::ble::controller::BleConnector;
use heapless::Vec;
use static_cell::StaticCell;
use trouble_host::prelude::*;

use crate::secrets;

const CONNECTIONS_MAX: usize = 1;
/// Signal + ATT, plus one spare.
const L2CAP_CHANNELS_MAX: usize = 3;
const MAX_SERVICES: usize = 16;
const MAX_CHARS_PER_SERVICE: usize = 16;

/// How long to scan between Renogy sessions.
const SCAN_WINDOW: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const SESSION_TIMEOUT: Duration = Duration::from_secs(90);
/// Wait this long for a complete Modbus response.
const MODBUS_TIMEOUT: Duration = Duration::from_millis(2000);
/// Every Nth session also sweeps a wide register range.
const SWEEP_EVERY: u32 = 10;

/// Renogy battery register blocks, from renogy-bt's BatteryClient.
const KNOWN_SECTIONS: [(u16, u16); 5] = [
    (5000, 17), // cell count + cell voltages
    (5017, 17), // temperature sensor count + temperatures
    (5042, 11), // current, voltage, remaining, capacity, cycles, limits
    (5122, 8),  // model string
    (5223, 1),  // device address
];

/// Modbus id of a Renogy battery in hub mode; what the RBT...TM answers to.
const BATTERY_ID: u8 = 48;

/// Set by the HTTP server during an OTA upload so the radio stays quiet.
pub static PAUSE: AtomicBool = AtomicBool::new(false);

type Controller = ExternalController<BleConnector<'static>, 20>;
type Pool = DefaultPacketPool;
type Client<'a> = GattClient<'a, Controller, Pool, MAX_SERVICES>;

/// Feeds every advert into [`capture`], and decodes Victron ones.
struct Recorder;

impl EventHandler for Recorder {
    fn on_adv_reports(&self, reports: LeAdvReportsIter<'_>) {
        for report in reports.flatten() {
            capture::record_advert(
                report.event_kind,
                report.addr_kind,
                report.addr,
                report.rssi,
                report.data,
            );
            // Not filtered by address: the MPPT advertises as
            // ff:39:f7:a6:19:b3, not the 11:39:17:a6:19:b3 the app shows.
            // The key-check byte picks out the device our key belongs to.
            handle_victron(report.addr, report.data);
        }
    }
}

fn handle_victron(addr: BdAddr, data: &[u8]) {
    let Some((company, payload)) = capture::manufacturer_data(data) else {
        return;
    };
    if company != victron::COMPANY_ID {
        return;
    }
    let Some(key) = secrets::VICTRON_KEY.map(AdvertisementKey) else {
        return;
    };
    let mut plain = [0u8; 31];
    let result = victron::decrypt(&key, payload, &mut plain);
    if matches!(result, Err(victron::DecodeError::KeyMismatch))
        && VICTRON.lock(|v| v.borrow().addr.is_some_and(|a| a != addr))
    {
        // Another Victron device, and we've already found ours.
        return;
    }
    let result = result.and_then(|(header, len)| {
        if header.record_type != victron::RECORD_SOLAR_CHARGER {
            return Err(victron::DecodeError::UnsupportedRecord(header.record_type));
        }
        SolarCharger::parse(&plain[..len])
            .map(|d| (header, d))
            .ok_or(victron::DecodeError::TooShort)
    });
    VICTRON.lock(|v| {
        let mut v = v.borrow_mut();
        v.addr = Some(addr);
        match result {
            Ok((header, decoded)) => {
                if v.header.is_none_or(|h| h.iv != header.iv) {
                    v.updates = v.updates.wrapping_add(1);
                }
                let first = v.decoded.is_none();
                v.header = Some(header);
                v.decoded = Some(decoded);
                v.last_error = None;
                v.updated = Some(Instant::now());
                if first {
                    event!(
                        "victron first decode model={:#06x} {:?}",
                        header.model_id,
                        decoded
                    );
                }
            }
            Err(e) => {
                if v.last_error != Some(e) {
                    event!("victron decode error {:?}", e);
                }
                v.last_error = Some(e);
            }
        }
    });
}

#[embassy_executor::task]
pub async fn ble_task(bt: esp_hal::peripherals::BT<'static>) -> ! {
    static RESOURCES: StaticCell<
        HostResources<Controller, Pool, CONNECTIONS_MAX, L2CAP_CHANNELS_MAX>,
    > = StaticCell::new();

    let transport = BleConnector::new(bt, Default::default()).expect("BLE init");
    let controller: Controller = ExternalController::new(transport);
    let resources = RESOURCES.init_with(HostResources::new);
    let stack = trouble_host::new(controller, resources).build();
    let mut runner = stack.runner();

    let _ = join(runner.run_with_handler(&Recorder), capture_loop(&stack)).await;
    unreachable!("BLE runner exited");
}

async fn capture_loop(stack: &Stack<'_, Controller, Pool>) -> ! {
    let mut central = stack.central();
    let scan_config = ScanConfig {
        // Active, so we also get scan responses (which usually carry the name).
        active: true,
        ..Default::default()
    };
    let mut session_no: u32 = 0;

    loop {
        while PAUSE.load(Ordering::Relaxed) {
            Timer::after(Duration::from_secs(1)).await;
        }

        // ── Scan window ──
        let mut scanner = Scanner::new(central);
        match scanner.scan(&scan_config).await {
            Ok(session) => {
                Timer::after(SCAN_WINDOW).await;
                drop(session);
            }
            Err(e) => {
                event!("ble scan start failed: {:?}", e);
                Timer::after(Duration::from_secs(5)).await;
            }
        }
        central = scanner.into_inner();

        if PAUSE.load(Ordering::Relaxed) {
            continue;
        }

        // ── Renogy session ──
        let Some((kind, addr, name)) = capture::renogy_candidate(Duration::from_secs(120)) else {
            event!("renogy: no candidate advertiser seen yet");
            continue;
        };
        let sweep = session_no.is_multiple_of(SWEEP_EVERY);
        session_no = session_no.wrapping_add(1);
        RENOGY.lock(|r| {
            let mut r = r.borrow_mut();
            r.target = Some((kind, addr, name.clone()));
            r.sessions = r.sessions.wrapping_add(1);
        });
        event!(
            "renogy session {} -> {} {:?} sweep={}",
            session_no,
            Addr(&addr),
            name.as_str(),
            sweep
        );

        let target = Address { kind, addr };
        let result = with_timeout(
            SESSION_TIMEOUT,
            renogy_session(stack, &mut central, target, sweep),
        )
        .await;
        let msg: Result<(), &str> = match result {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(e),
            Err(_) => Err("session timeout"),
        };
        RENOGY.lock(|r| {
            let mut r = r.borrow_mut();
            r.last_session = Some(Instant::now());
            r.last_error.clear();
            match msg {
                Ok(()) => r.sessions_ok = r.sessions_ok.wrapping_add(1),
                Err(e) => {
                    let _ = r.last_error.push_str(e);
                }
            }
        });
        match msg {
            Ok(()) => event!("renogy session ok"),
            Err(e) => event!("renogy session failed: {}", e),
        }
    }
}

fn uuid_fmt(u: &Uuid, out: &mut impl core::fmt::Write) {
    let _ = match u {
        Uuid::Uuid16(b) => write!(out, "{:04x}", u16::from_le_bytes(*b)),
        Uuid::Uuid32(b) => write!(out, "{:08x}", u32::from_le_bytes(*b)),
        Uuid::Uuid128(b) => {
            // Stored little-endian; print in the usual big-endian form.
            let mut r = *b;
            r.reverse();
            write!(
                out,
                "{}-{}-{}-{}-{}",
                Hex(&r[0..4]),
                Hex(&r[4..6]),
                Hex(&r[6..8]),
                Hex(&r[8..10]),
                Hex(&r[10..16])
            )
        }
    };
}

struct UuidDisplay<'a>(&'a Uuid);
impl core::fmt::Display for UuidDisplay<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        uuid_fmt(self.0, f);
        Ok(())
    }
}

fn is_short(u: &Uuid, v: u16) -> bool {
    matches!(u, Uuid::Uuid16(b) if u16::from_le_bytes(*b) == v)
}

fn props_str(p: &CharacteristicProps) -> heapless::String<48> {
    use CharacteristicProp as P;
    let mut s = heapless::String::new();
    for (prop, name) in [
        (P::Broadcast, "bcast"),
        (P::Read, "read"),
        (P::WriteWithoutResponse, "write_nr"),
        (P::Write, "write"),
        (P::Notify, "notify"),
        (P::Indicate, "indicate"),
    ] {
        if p.any(&[prop]) {
            if !s.is_empty() {
                let _ = s.push('|');
            }
            let _ = s.push_str(name);
        }
    }
    s
}

/// Where to send Modbus requests.
#[derive(Clone, Copy)]
struct WriteTarget {
    handle: u16,
    with_response: bool,
    rank: WriteRank,
}

/// Characteristics known to take Modbus requests. Variants are ordered worst
/// to best, so the highest rank seen wins. Deliberately no "any writable"
/// fallback: the TM also exposes the Telink OTA service
/// (00010203-0405-0607-0809-0a0b0c0d1912), and writing Modbus frames into a
/// firmware-update characteristic could brick its BLE module.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum WriteRank {
    /// 0xFF02, the write half of the 0xFF00 service the RBT...TM exposes
    /// (0xFF01 there is read|notify).
    Ff02,
    /// 0xFFD1 in service 0xFFD0, what renogy-bt uses for BT-1/BT-2 modules.
    Ffd1,
}

impl WriteRank {
    fn of(chr_uuid: &Uuid) -> Option<Self> {
        if is_short(chr_uuid, 0xFFD1) {
            Some(Self::Ffd1)
        } else if is_short(chr_uuid, 0xFF02) {
            Some(Self::Ff02)
        } else {
            None
        }
    }
}

/// Bluetooth SIG services are 0x18xx (GAP, GATT, device info, ...).
fn is_standard_service(u: &Uuid) -> bool {
    matches!(u, Uuid::Uuid16(b) if u16::from_le_bytes(*b) & 0xFF00 == 0x1800)
}

async fn renogy_session(
    stack: &Stack<'_, Controller, Pool>,
    central: &mut Central<'_, Controller, Pool>,
    target: Address,
    sweep: bool,
) -> Result<(), &'static str> {
    let config = ConnectConfig {
        scan_config: ScanConfig {
            filter_accept_list: &[target],
            ..Default::default()
        },
        connect_params: Default::default(),
    };
    let conn = match with_timeout(CONNECT_TIMEOUT, central.connect(&config)).await {
        Ok(Ok(c)) => c,
        Ok(Err(e)) => {
            event!("renogy connect error {:?}", e);
            return Err("connect error");
        }
        Err(_) => return Err("connect timeout (is the Renogy app connected?)"),
    };
    event!("renogy connected");

    let client: Client<'_> = match GattClient::new(stack, &conn).await {
        Ok(c) => c,
        Err(e) => {
            event!("gatt client error {:?}", e);
            return Err("gatt client init failed");
        }
    };

    let result = match select(client.task(), session_body(&client, sweep)).await {
        Either::First(r) => {
            event!("gatt task ended early: {:?}", r);
            Err("disconnected")
        }
        Either::Second(r) => r,
    };
    conn.disconnect();
    result
}

async fn session_body(client: &Client<'_>, sweep: bool) -> Result<(), &'static str> {
    // ── Discovery ──
    let services = client.services().await.map_err(|e| {
        event!("gatt services error {:?}", e);
        "service discovery failed"
    })?;

    let mut dump: heapless::String<{ capture::GATT_DUMP_CAP }> = heapless::String::new();
    let mut write_target: Option<WriteTarget> = None;
    let mut read_buf = [0u8; 64];

    for svc in services.iter() {
        let range = svc.handle_range();
        let _ = writeln!(
            dump,
            "svc {} handles {}..={}",
            UuidDisplay(&svc.uuid()),
            range.start(),
            range.end()
        );
        event!(
            "gatt svc {} {}..={}",
            UuidDisplay(&svc.uuid()),
            range.start(),
            range.end()
        );

        let chars: Vec<Characteristic<[u8]>, MAX_CHARS_PER_SERVICE> =
            match client.characteristics(svc).await {
                Ok(c) => c,
                Err(e) => {
                    event!("gatt chars error {:?}", e);
                    continue;
                }
            };
        for c in chars.iter() {
            let props = props_str(&c.props);
            let _ = writeln!(
                dump,
                "  chr {} handle={} props={} cccd={:?}",
                UuidDisplay(&c.uuid),
                c.handle,
                props.as_str(),
                c.cccd_handle
            );
            event!(
                "gatt chr {} handle={} props={} cccd={:?}",
                UuidDisplay(&c.uuid),
                c.handle,
                props.as_str(),
                c.cccd_handle
            );

            // Only read standard (0x18xx) services. The RBT...TM never
            // answers reads of its vendor characteristics (0xFF01, 0xFF02):
            // the ATT read times out after 30 s and the battery disconnects.
            let readable = c.props.any(&[CharacteristicProp::Read]);
            if readable && !is_standard_service(&svc.uuid()) {
                let _ = writeln!(dump, "    value (read skipped: vendor service)");
            } else if readable {
                match client.read_handle(c.handle, &mut read_buf).await {
                    Ok(n) => {
                        let v = &read_buf[..n];
                        let _ = writeln!(dump, "    value hex={} ascii=\"{}\"", Hex(v), Ascii(v));
                        event!(
                            "gatt read {} hex={} ascii=\"{}\"",
                            c.handle,
                            Hex(v),
                            Ascii(v)
                        );
                    }
                    Err(e) => event!("gatt read {} error {:?}", c.handle, e),
                }
            }

            // Subscribe to everything that notifies; one catch-all listener
            // below receives them all.
            if let Some(cccd) = c.cccd_handle {
                let val: u16 = if c.props.any(&[CharacteristicProp::Notify]) {
                    0x0001
                } else if c.props.any(&[CharacteristicProp::Indicate]) {
                    0x0002
                } else {
                    0
                };
                if val != 0
                    && let Err(e) = client.write_handle(cccd, &val.to_le_bytes()).await
                {
                    event!("gatt subscribe {} error {:?}", c.handle, e);
                }
            }

            let writable = c.props.any(&[
                CharacteristicProp::Write,
                CharacteristicProp::WriteWithoutResponse,
            ]);
            if writable
                && let Some(rank) = WriteRank::of(&c.uuid)
                && write_target.is_none_or(|t| rank > t.rank)
            {
                write_target = Some(WriteTarget {
                    handle: c.handle,
                    with_response: c.props.any(&[CharacteristicProp::Write]),
                    rank,
                });
            }
        }
    }
    if let Some(t) = write_target {
        let _ = writeln!(dump, "modbus write target handle={} {:?}", t.handle, t.rank);
        event!("renogy write target handle={} {:?}", t.handle, t.rank);
    }
    RENOGY.lock(|r| {
        let mut r = r.borrow_mut();
        r.gatt_dump.clear();
        let _ = r.gatt_dump.push_str(&dump);
    });

    let Some(wt) = write_target else {
        return Err("no 0xFFD1/0xFF02 write characteristic");
    };
    let mut listener = client.listen_all().map_err(|_| "listen_all failed")?;

    // ── Modbus ──
    // Start with the id that answered last time. The RBT...TM answers to 48
    // (the battery id in hub mode), not the 255 renogy-bt uses.
    let preferred = RENOGY.lock(|r| r.borrow().modbus_id).unwrap_or(BATTERY_ID);
    let fallback = if preferred == BATTERY_ID {
        modbus::BROADCAST_ID
    } else {
        BATTERY_ID
    };
    let mut device_id = preferred;
    let mut any_ok = false;
    for (i, &(start, count)) in KNOWN_SECTIONS.iter().enumerate() {
        let mut ok = modbus_read(
            client,
            &mut listener,
            wt,
            ReadRequest {
                device_id,
                start,
                count,
            },
        )
        .await;
        if i == 0 && !ok {
            device_id = fallback;
            event!("renogy: no valid reply from id {}, trying id {}", preferred, fallback);
            ok = modbus_read(
                client,
                &mut listener,
                wt,
                ReadRequest {
                    device_id,
                    start,
                    count,
                },
            )
            .await;
        }
        if i == 0 && ok {
            RENOGY.lock(|r| r.borrow_mut().modbus_id = Some(device_id));
        }
        any_ok |= ok;
        Timer::after(Duration::from_millis(200)).await;
    }

    if sweep {
        // 4900..5000 answers "illegal address" on the RBT...TM.
        event!("renogy: register sweep 5000..5400");
        for start in (5000u16..5400).step_by(20) {
            modbus_read(
                client,
                &mut listener,
                wt,
                ReadRequest {
                    device_id,
                    start,
                    count: 20,
                },
            )
            .await;
            Timer::after(Duration::from_millis(200)).await;
        }
    }

    if any_ok {
        Ok(())
    } else {
        Err("no valid Modbus responses")
    }
}

/// Sends one request, collects notification fragments until a complete frame
/// arrives (or timeout), logs and stores the raw exchange. Returns whether a
/// valid response was decoded.
async fn modbus_read(
    client: &Client<'_>,
    listener: &mut NotificationListener<'_, 512>,
    wt: WriteTarget,
    req: ReadRequest,
) -> bool {
    let frame = req.encode();
    let sent = if wt.with_response {
        client.write_handle(wt.handle, &frame).await
    } else {
        client
            .write_handle_without_response(wt.handle, &frame)
            .await
    };
    if let Err(e) = sent {
        event!("modbus write error {:?}", e);
        return false;
    }

    let mut buf: Vec<u8, { capture::MODBUS_RAW_CAP }> = Vec::new();
    let deadline = Instant::now() + MODBUS_TIMEOUT;
    while !modbus::frame_complete(&buf) {
        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        match with_timeout(left, listener.next()).await {
            Ok(n) => {
                let data = n.as_ref();
                // Ignore notifications that can't be the start of our reply.
                if buf.is_empty() && data.first() != Some(&req.device_id) {
                    event!("notify handle={} (unsolicited) {}", n.handle(), Hex(data));
                    continue;
                }
                let _ = buf.extend_from_slice(&data[..data.len().min(buf.capacity() - buf.len())]);
            }
            Err(_) => break,
        }
    }

    let parsed = modbus::parse_read_response(&req, &buf);
    let status: &'static str = match &parsed {
        Ok(_) => "ok",
        Err(modbus::ResponseError::Incomplete) if buf.is_empty() => "no_response",
        Err(modbus::ResponseError::Incomplete) => "incomplete",
        Err(modbus::ResponseError::BadCrc) => "bad_crc",
        Err(modbus::ResponseError::Exception(_)) => "exception",
        Err(modbus::ResponseError::UnexpectedFunction(_)) => "unexpected_function",
        Err(modbus::ResponseError::WrongLength { .. }) => "wrong_length",
    };
    event!(
        "modbus id={} start={} count={} req={} resp={} status={} {:?}",
        req.device_id,
        req.start,
        req.count,
        Hex(&frame),
        Hex(&buf),
        status,
        parsed.as_ref().err()
    );

    if let Ok(resp) = &parsed {
        decode_known(&req, resp);
    }
    RENOGY.lock(|r| {
        r.borrow_mut().store_result(ModbusResult {
            device_id: req.device_id,
            start: req.start,
            count: req.count,
            raw: buf.clone(),
            status,
            at: Instant::now(),
        })
    });
    parsed.is_ok()
}

/// Decodes the register blocks renogy-bt documents into [`capture::RenogyBattery`].
fn decode_known(req: &ReadRequest, resp: &modbus::ReadResponse<'_>) {
    let reg = |i| resp.register(i);
    let u32_at = |i| Some((u32::from(reg(i)?) << 16) | u32::from(reg(i + 1)?));
    RENOGY.lock(|r| {
        let mut r = r.borrow_mut();
        let b = &mut r.battery;
        match req.start {
            5000 => {
                b.cell_mv.clear();
                let n = usize::from(reg(0).unwrap_or(0)).min(16);
                for i in 0..n {
                    // 0.1 V units per renogy-bt.
                    if let Some(v) = reg(1 + i) {
                        let _ = b.cell_mv.push(v.saturating_mul(100));
                    }
                }
            }
            5017 => {
                b.temps_dc.clear();
                let n = usize::from(reg(0).unwrap_or(0)).min(16);
                for i in 0..n {
                    if let Some(v) = reg(1 + i) {
                        let _ = b.temps_dc.push(v as i16);
                    }
                }
            }
            5042 => {
                b.current_ca = reg(0).map(|v| v as i16);
                b.voltage_dv = reg(1);
                b.remaining_mah = u32_at(2);
                b.capacity_mah = u32_at(4);
                b.cycles = reg(6);
                b.charge_voltage_limit_dv = reg(7);
                b.discharge_voltage_limit_dv = reg(8);
                b.charge_current_limit_ca = reg(9).map(|v| v as i16);
                b.discharge_current_limit_ca = reg(10).map(|v| v as i16);
            }
            5122 => {
                b.model.clear();
                // NUL- or space-padded ASCII.
                for &c in resp.data.iter().take(16) {
                    if c == 0 {
                        break;
                    }
                    let printable = c.is_ascii_graphic() || c == b' ';
                    let _ = b.model.push(if printable { c as char } else { '?' });
                }
                let trimmed = b.model.trim_end().len();
                b.model.truncate(trimmed);
            }
            5223 => b.device_id = reg(0),
            _ => return,
        }
        r.battery_updated = Some(Instant::now());
    });
}
