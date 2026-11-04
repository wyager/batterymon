//! HTTP/1.0 server: capture data for remote analysis, plus OTA.
//!
//! GET  /                 summary
//! GET  /devices          every BLE advertiser with its latest raw payloads
//! GET  /log?since=N      event log lines with seq > N ("seq t_ms text")
//! GET  /gatt             last Renogy GATT discovery dump
//! GET  /renogy           decoded battery values + every raw Modbus exchange
//! GET  /victron          decoded Victron solar charger values
//! PUT  /ota              upload an app image (Authorization: Bearer <token>)
//! POST /reboot           (Authorization: Bearer <token>)
#![allow(
    clippy::large_stack_frames,
    reason = "embassy-net socket futures; as an embassy task this future is \
    statically allocated, and the buffers are in HTTP_BUFFERS"
)]

use core::fmt::Write as _;
use core::sync::atomic::Ordering;

use batterymon::{
    capture::{Addr, DEVICES, LOG, RENOGY, VICTRON},
    event,
    hex::Hex,
    ota::{SECTOR, Upload},
    renogy, victron,
};
use embassy_net::{Stack, tcp::TcpSocket};
use embassy_time::{Duration, Instant, Timer};
use heapless::String;
use log::warn;
use static_cell::ConstStaticCell;

use crate::{BOOT_STATUS, FLASH, ble, secrets};

const PORT: u16 = 80;
const HEAD_CAP: usize = 1024;
pub const BODY_CAP: usize = 4096;
type Body = String<BODY_CAP>;

struct HttpBuffers {
    rx: [u8; 2048],
    tx: [u8; 3072],
    head: [u8; HEAD_CAP],
    body: Body,
    sector: [u8; SECTOR],
}

static HTTP_BUFFERS: ConstStaticCell<HttpBuffers> = ConstStaticCell::new(HttpBuffers {
    rx: [0; 2048],
    tx: [0; 3072],
    head: [0; HEAD_CAP],
    body: String::new(),
    sector: [0; SECTOR],
});

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Method {
    Get,
    Put,
    Post,
    Other,
}

struct Request<'a> {
    method: Method,
    path: &'a str,
    query: &'a str,
    content_length: Option<usize>,
    authorized: bool,
    /// Bytes of the head buffer used by the request line + headers.
    head_len: usize,
}

fn find_head_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn parse_request(buf: &[u8], head_len: usize) -> Option<Request<'_>> {
    let head = core::str::from_utf8(&buf[..head_len]).ok()?;
    let mut lines = head.split("\r\n");
    let mut parts = lines.next()?.split(' ');
    let method = match parts.next()? {
        "GET" => Method::Get,
        "PUT" => Method::Put,
        "POST" => Method::Post,
        _ => Method::Other,
    };
    let target = parts.next()?;
    let (path, query) = target.split_once('?').unwrap_or((target, ""));

    let mut content_length = None;
    let mut authorized = false;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        if name.eq_ignore_ascii_case("content-length") {
            content_length = value.parse().ok();
        } else if name.eq_ignore_ascii_case("authorization")
            && let (Some(token), Some(given)) = (secrets::OTA_TOKEN, value.strip_prefix("Bearer "))
        {
            authorized = ct_eq(token.as_bytes(), given.trim().as_bytes());
        }
    }
    Some(Request {
        method,
        path,
        query,
        content_length,
        authorized,
        head_len,
    })
}

fn query_u32(query: &str, key: &str) -> Option<u32> {
    query
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| *k == key)
        .and_then(|(_, v)| v.parse().ok())
}

/// What to do after the response has been sent.
enum After {
    Nothing,
    Reset,
}

#[embassy_executor::task]
pub async fn http_task(stack: Stack<'static>) -> ! {
    stack.wait_config_up().await;
    if let Some(cfg) = stack.config_v4() {
        event!("net up ip={} gateway={:?}", cfg.address, cfg.gateway);
    }

    let HttpBuffers {
        rx,
        tx,
        head,
        body,
        sector,
    } = HTTP_BUFFERS.take();

    loop {
        let mut socket = TcpSocket::new(stack, rx, tx);
        socket.set_timeout(Some(Duration::from_secs(10)));
        if let Err(e) = socket.accept(PORT).await {
            warn!("accept: {:?}", e);
            continue;
        }

        // Read until the end of the headers.
        let mut filled = 0;
        let head_len = loop {
            if let Some(end) = find_head_end(&head[..filled]) {
                break Some(end);
            }
            if filled == head.len() {
                break None;
            }
            match socket.read(&mut head[filled..]).await {
                Ok(0) | Err(_) => break None,
                Ok(n) => filled += n,
            }
        };

        body.clear();
        let (status, after) = match head_len.and_then(|l| parse_request(&head[..filled], l)) {
            None => ("400 Bad Request", After::Nothing),
            Some(req) => {
                let leftover = &head[req.head_len..filled];
                route(&req, leftover, &mut socket, body, sector).await
            }
        };

        let mut resp_head: String<160> = String::new();
        let _ = write!(
            resp_head,
            "HTTP/1.0 {}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            status,
            body.len()
        );
        let wrote = async {
            write_all(&mut socket, resp_head.as_bytes()).await?;
            write_all(&mut socket, body.as_bytes()).await?;
            socket.flush().await
        }
        .await;
        if let Err(e) = wrote {
            warn!("http write: {:?}", e);
        }

        // Graceful close: FIN, then drain until the peer closes (or timeout),
        // so unacked data isn't discarded.
        socket.close();
        let mut sink = [0u8; 64];
        while let Ok(n) = socket.read(&mut sink).await {
            if n == 0 {
                break;
            }
        }
        socket.abort();
        let _ = socket.flush().await;

        if let After::Reset = after {
            event!("rebooting");
            Timer::after(Duration::from_millis(500)).await;
            esp_hal::system::software_reset();
        }
    }
}

async fn route(
    req: &Request<'_>,
    leftover: &[u8],
    socket: &mut TcpSocket<'_>,
    body: &mut Body,
    sector: &mut [u8; SECTOR],
) -> (&'static str, After) {
    const OK: &str = "200 OK";
    match (req.method, req.path) {
        (Method::Get, "/") => {
            summary(body).await;
            (OK, After::Nothing)
        }
        (Method::Get, "/status.json") => {
            if status_json(body).is_err() {
                body.clear();
                let _ = body.push_str("{\"error\":\"response too large\"}");
                return ("500 Internal Server Error", After::Nothing);
            }
            (OK, After::Nothing)
        }
        (Method::Get, "/devices") => {
            devices(body);
            (OK, After::Nothing)
        }
        (Method::Get, "/log") => {
            log_page(body, query_u32(req.query, "since").unwrap_or(0));
            (OK, After::Nothing)
        }
        (Method::Get, "/gatt") => {
            RENOGY.lock(|r| {
                let _ = body.push_str(&r.borrow().gatt_dump);
            });
            (OK, After::Nothing)
        }
        (Method::Get, "/renogy") => {
            renogy_page(body);
            (OK, After::Nothing)
        }
        (Method::Get, "/victron") => {
            victron_page(body);
            (OK, After::Nothing)
        }
        (Method::Post, "/reboot") => {
            if !req.authorized {
                let _ = body.push_str("unauthorized\n");
                return ("401 Unauthorized", After::Nothing);
            }
            let _ = body.push_str("rebooting\n");
            (OK, After::Reset)
        }
        (Method::Put, "/ota") => {
            if !req.authorized {
                let _ = body.push_str("unauthorized\n");
                return ("401 Unauthorized", After::Nothing);
            }
            let Some(len) = req.content_length else {
                let _ = body.push_str("Content-Length required\n");
                return ("411 Length Required", After::Nothing);
            };
            ble::PAUSE.store(true, Ordering::Relaxed);
            let result = receive_ota(socket, leftover, len, sector).await;
            ble::PAUSE.store(false, Ordering::Relaxed);
            match result {
                Ok(slot) => {
                    event!("ota: wrote {} bytes to {:?}; rebooting into it", len, slot);
                    let _ = writeln!(body, "ok {} bytes -> {:?}, rebooting", len, slot);
                    (OK, After::Reset)
                }
                Err(e) => {
                    event!("ota failed: {}", e);
                    let _ = writeln!(body, "ota failed: {}", e);
                    ("500 Internal Server Error", After::Nothing)
                }
            }
        }
        _ => {
            let _ = body.push_str("not found\n");
            ("404 Not Found", After::Nothing)
        }
    }
}

async fn write_all(
    socket: &mut TcpSocket<'_>,
    mut buf: &[u8],
) -> Result<(), embassy_net::tcp::Error> {
    while !buf.is_empty() {
        let n = socket.write(buf).await?;
        buf = &buf[n..];
    }
    Ok(())
}

/// Streams the request body into the inactive OTA slot, one sector at a time.
async fn receive_ota(
    socket: &mut TcpSocket<'_>,
    leftover: &[u8],
    len: usize,
    sector: &mut [u8; SECTOR],
) -> Result<esp_bootloader_esp_idf::partitions::AppPartitionSubType, heapless::String<96>> {
    let err = |e: &dyn core::fmt::Debug| {
        let mut s = heapless::String::new();
        let _ = write!(s, "{:?}", e);
        s
    };
    let t0 = Instant::now();
    let mut upload = {
        let mut flash = FLASH.lock().await;
        let ctx = flash.as_mut().ok_or_else(|| err(&"flash unavailable"))?;
        Upload::begin(ctx, len).map_err(|e| err(&e))?
    };
    event!("ota: receiving {} bytes into {:?}", len, upload.slot);

    let mut pending = leftover;
    let mut received = 0usize;
    while received < len {
        // Fill one sector (or the final partial one).
        let want = (len - received).min(SECTOR);
        let mut fill = 0;
        while fill < want {
            if !pending.is_empty() {
                let n = pending.len().min(want - fill);
                sector[fill..fill + n].copy_from_slice(&pending[..n]);
                pending = &pending[n..];
                fill += n;
                continue;
            }
            match socket.read(&mut sector[fill..want]).await {
                Ok(0) => return Err(err(&"connection closed early")),
                Ok(n) => fill += n,
                Err(e) => return Err(err(&e)),
            }
        }
        let mut flash = FLASH.lock().await;
        let ctx = flash.as_mut().ok_or_else(|| err(&"flash unavailable"))?;
        upload.write(ctx, &sector[..want]).map_err(|e| err(&e))?;
        received += want;
    }

    let mut flash = FLASH.lock().await;
    let ctx = flash.as_mut().ok_or_else(|| err(&"flash unavailable"))?;
    let slot = upload.finish(ctx).map_err(|e| err(&e))?;
    event!("ota: {} bytes in {} ms", len, t0.elapsed().as_millis());
    Ok(slot)
}

fn age_s(t: Option<Instant>) -> i64 {
    t.map(|t| (Instant::now() - t).as_secs() as i64)
        .unwrap_or(-1)
}

async fn summary(out: &mut Body) {
    let _ = writeln!(out, "build {}", secrets::BUILD_ID);
    let _ = writeln!(out, "uptime_s {}", Instant::now().as_secs());
    let _ = writeln!(out, "boot {:?}", BOOT_STATUS.try_get());
    {
        let mut flash = FLASH.lock().await;
        if let Some(ctx) = flash.as_mut() {
            let _ = writeln!(
                out,
                "ota_slot {:?} ota_state {:?}",
                ctx.selected_slot(),
                ctx.ota_state()
            );
        }
    }
    let _ = writeln!(out, "victron_key {}", secrets::VICTRON_KEY.is_some());
    let _ = writeln!(out, "ota_enabled {}", secrets::OTA_TOKEN.is_some());
    DEVICES.lock(|d| {
        let d = d.borrow();
        let _ = writeln!(
            out,
            "ble_reports {} devices {}",
            d.total_reports,
            d.list.len()
        );
    });
    let _ = writeln!(out, "log_last_seq {}", LOG.lock(|l| l.borrow().last_seq()));
    let _ = writeln!(out, "\n# victron");
    victron_page(out);
    let _ = writeln!(out, "\n# renogy");
    renogy_summary(out);
}

fn devices(out: &mut Body) {
    let now = Instant::now();
    DEVICES.lock(|d| {
        let d = d.borrow();
        let _ = writeln!(out, "# addr kind rssi count age_s interest name adv rsp");
        for x in d.list.iter() {
            let _ = writeln!(
                out,
                "{} {:?} {} {} {} {:?} {:?} adv={} rsp={}",
                Addr(&x.addr),
                x.kind,
                x.rssi,
                x.count,
                (now - x.last_seen).as_secs(),
                x.interest,
                x.name.as_str(),
                Hex(&x.adv),
                Hex(&x.scan_rsp)
            );
        }
    });
}

fn log_page(out: &mut Body, since: u32) {
    LOG.lock(|l| {
        let l = l.borrow();
        for line in l.iter_since(since) {
            // Stop before a line would be cut off; the client continues
            // from the last seq it received.
            if out.capacity() - out.len() < line.text.len() + 32 {
                break;
            }
            let _ = writeln!(out, "{} {} {}", line.seq, line.t_ms, line.text);
        }
    });
}

fn renogy_summary(out: &mut Body) {
    RENOGY.lock(|r| {
        let r = r.borrow();
        match &r.target {
            Some((kind, addr, name)) => {
                let _ = writeln!(out, "target {} {:?} {:?}", Addr(addr), kind, name.as_str());
            }
            None => {
                let _ = writeln!(out, "target none");
            }
        }
        let _ = writeln!(
            out,
            "sessions {} ok {} last_age_s {} last_error {:?} modbus_id {:?}",
            r.sessions,
            r.sessions_ok,
            age_s(r.last_session),
            r.last_error.as_str(),
            r.modbus_id
        );
        let reg = &r.registers;
        let _ = writeln!(out, "battery_age_s {}", age_s(r.battery_updated));
        let _ = writeln!(
            out,
            "voltage_dv {:?} current_ca {:?} remaining_mah {:?} capacity_mah {:?}",
            reg.get(renogy::VOLTAGE),
            reg.get_i16(renogy::CURRENT),
            reg.get_u32(renogy::REMAINING),
            reg.get_u32(renogy::CAPACITY)
        );
        let _ = writeln!(out, "(full decode: /status.json)");
    });
}

fn renogy_page(out: &mut Body) {
    renogy_summary(out);
    RENOGY.lock(|r| {
        let r = r.borrow();
        let _ = writeln!(out, "\n# modbus: id start count status age_s raw");
        for m in r.results.iter() {
            let _ = writeln!(
                out,
                "{} {} {} {} {} {}",
                m.device_id,
                m.start,
                m.count,
                m.status,
                (Instant::now() - m.at).as_secs(),
                Hex(&m.raw)
            );
        }
    });
}

fn victron_page(out: &mut Body) {
    VICTRON.lock(|v| {
        let v = v.borrow();
        let _ = write!(out, "addr ");
        match &v.addr {
            Some(a) => {
                let _ = write!(out, "{}", Addr(a));
            }
            None => {
                let _ = write!(out, "none");
            }
        }
        let _ = writeln!(
            out,
            " updates {} age_s {} last_error {:?} header {:?}",
            v.updates,
            age_s(v.updated),
            v.last_error,
            v.header
        );
        let _ = writeln!(out, "record_hex {}", Hex(&v.plaintext));
        if let Some(d) = v.decoded {
            if let Some(s) = d.charge_state {
                let _ = writeln!(
                    out,
                    "charge_state {} ({})",
                    s,
                    victron::charge_state_name(s)
                );
            }
            let _ = writeln!(out, "charger_error {:?}", d.charger_error);
            if let Some(cv) = d.battery_voltage_cv {
                let _ = writeln!(
                    out,
                    "battery_v {}.{:02}",
                    cv / 100,
                    (cv % 100).unsigned_abs()
                );
            }
            if let Some(da) = d.battery_current_da {
                let sign = if da < 0 { "-" } else { "" };
                let a = da.unsigned_abs();
                let _ = writeln!(out, "battery_a {}{}.{}", sign, a / 10, a % 10);
            }
            let _ = writeln!(out, "pv_w {:?}", d.pv_power_w);
            let _ = writeln!(out, "yield_today_wh {:?}", d.yield_today_wh);
            let _ = writeln!(out, "load_da {:?}", d.load_current_da);
        }
    });
}

/// `null` until the first reading, then whole seconds since it.
fn age(t: Option<Instant>) -> Option<u32> {
    t.map(|t| (Instant::now() - t).as_secs() as u32)
}

/// Machine-readable state of both devices, for polling. Quantities are in
/// base SI units (V, A, Ah, °C, W, Wh); missing values are `null`.
/// `*.age_s` says how old the reading is (a poller should treat it as
/// stale past a few minutes).
fn status_json(out: &mut Body) -> core::fmt::Result {
    use batterymon::json::{Fixed, Object};
    let mut o = Object::new(out)?;
    o.field("build", secrets::BUILD_ID)?;
    o.field("uptime_s", Instant::now().as_secs() as u32)?;

    RENOGY.lock(|r| {
        let r = r.borrow();
        o.object("battery", |j| battery_json(j, &r))
    })?;

    VICTRON.lock(|v| {
        let v = v.borrow();
        let d = v.decoded;
        o.object("solar", |j| {
            j.field("age_s", age(v.updated))?;
            j.field("model_id", v.header.map(|h| h.model_id))?;
            let state = d.and_then(|d| d.charge_state);
            j.field("charge_state", state)?;
            j.field("charge_state_name", state.map(victron::charge_state_name))?;
            j.field("charger_error", d.and_then(|d| d.charger_error))?;
            j.field(
                "battery_voltage_v",
                d.and_then(|d| d.battery_voltage_cv)
                    .map(|v| Fixed::new(v.into(), 2)),
            )?;
            j.field(
                "battery_current_a",
                d.and_then(|d| d.battery_current_da)
                    .map(|v| Fixed::new(v.into(), 1)),
            )?;
            j.field("pv_power_w", d.and_then(|d| d.pv_power_w))?;
            j.field("yield_today_wh", d.and_then(|d| d.yield_today_wh))?;
            j.field(
                "load_current_a",
                d.and_then(|d| d.load_current_da)
                    .map(|v| Fixed::new(v.into(), 1)),
            )?;
            let mut hex: String<32> = String::new();
            let _ = write!(hex, "{}", Hex(&v.plaintext));
            j.field(
                "record_hex",
                (!v.plaintext.is_empty()).then_some(hex.as_str()),
            )
        })
    })?;
    o.end()
}

fn battery_json<W: core::fmt::Write>(
    j: &mut batterymon::json::Object<'_, W>,
    r: &batterymon::capture::RenogyState,
) -> core::fmt::Result {
    use batterymon::json::Fixed;
    use renogy as R;
    let reg = &r.registers;
    let deci = |v: u16| Fixed::new(v.into(), 1);
    let deci_signed = |v: u16| Fixed::new((v as i16).into(), 1);
    let centi_signed = |v: i16| Fixed::new(v.into(), 2);
    let milli = |v: u32| Fixed::new(v.into(), 3);

    j.field("age_s", age(r.battery_updated))?;

    // Identity
    let model = reg.ascii::<20>(R::MODEL.0, R::MODEL.1);
    j.field("model", model.as_deref())?;
    let serial = reg.ascii::<20>(R::SERIAL.0, R::SERIAL.1);
    j.field("serial", serial.as_deref())?;
    let manufacturer = reg.ascii::<24>(R::MANUFACTURER.0, R::MANUFACTURER.1);
    j.field("manufacturer", manufacturer.as_deref())?;
    let sw = reg.ascii::<8>(R::SOFTWARE_VERSION.0, R::SOFTWARE_VERSION.1);
    j.field("software_version", sw.as_deref())?;
    let mfg = reg.ascii::<8>(R::MANUFACTURE_VERSION.0, R::MANUFACTURE_VERSION.1);
    j.field("manufacture_version", mfg.as_deref())?;
    let main = reg.ascii::<8>(R::MAINLINE_VERSION.0, R::MAINLINE_VERSION.1);
    j.field("mainline_version", main.as_deref())?;
    let proto = reg.ascii::<8>(R::PROTOCOL_VERSION.0, R::PROTOCOL_VERSION.1);
    j.field("protocol_version", proto.as_deref())?;
    j.field("device_id", reg.get(R::DEVICE_ID))?;

    // Measurements
    let voltage = reg.get(R::VOLTAGE);
    let current = reg.get_i16(R::CURRENT);
    j.field("voltage_v", voltage.map(deci))?;
    j.field("current_a", current.map(centi_signed))?;
    // V (0.1) x A (0.01) = W with 3 decimals.
    let power = voltage
        .zip(current)
        .map(|(v, c)| Fixed::new(i64::from(v) * i64::from(c), 3));
    j.field("power_w", power)?;
    let remaining = reg.get_u32(R::REMAINING);
    let capacity = reg.get_u32(R::CAPACITY);
    j.field("remaining_ah", remaining.map(milli))?;
    j.field("capacity_ah", capacity.map(milli))?;
    let soc = match (remaining, capacity) {
        (Some(rem), Some(cap)) if cap > 0 => Some(Fixed::new(
            (i64::from(rem) * 1000 / i64::from(cap)).min(1000),
            1,
        )),
        _ => None,
    };
    j.field("soc_pct", soc)?;
    j.field("cycles", reg.get(R::CYCLES))?;
    j.array(
        "cell_v",
        reg.counted(R::CELL_COUNT, 16)
            .into_iter()
            .flatten()
            .map(deci),
    )?;
    j.array(
        "cell_temp_c",
        reg.counted(R::CELL_TEMP_COUNT, 16)
            .into_iter()
            .flatten()
            .map(deci_signed),
    )?;
    j.field("bms_temp_c", reg.get(R::BMS_TEMP).map(deci_signed))?;
    j.array(
        "env_temp_c",
        reg.counted(R::ENV_TEMP_COUNT, 2)
            .into_iter()
            .flatten()
            .map(deci_signed),
    )?;
    j.array(
        "heater_temp_c",
        reg.counted(R::HEATER_TEMP_COUNT, 2)
            .into_iter()
            .flatten()
            .map(deci_signed),
    )?;

    // Limits the BMS currently asks the charger to respect.
    j.field(
        "charge_voltage_limit_v",
        reg.get(R::CHARGE_VOLTAGE_LIMIT).map(deci),
    )?;
    j.field(
        "discharge_voltage_limit_v",
        reg.get(R::DISCHARGE_VOLTAGE_LIMIT).map(deci),
    )?;
    j.field(
        "charge_current_limit_a",
        reg.get_i16(R::CHARGE_CURRENT_LIMIT).map(centi_signed),
    )?;
    j.field(
        "discharge_current_limit_a",
        reg.get_i16(R::DISCHARGE_CURRENT_LIMIT).map(centi_signed),
    )?;

    // Status
    let flags = |j: &mut batterymon::json::Object<'_, W>, key, addr, table| match reg.get(addr) {
        Some(w) => j.array(key, R::active(w, table)),
        None => j.field(key, Option::<u8>::None),
    };
    flags(j, "protection", R::STATUS1, R::STATUS1_FLAGS)?;
    flags(j, "warning", R::STATUS2, R::STATUS2_FLAGS)?;
    flags(
        j,
        "charge_discharge",
        R::CHARGE_DISCHARGE_STATUS,
        R::CHARGE_DISCHARGE_FLAGS,
    )?;
    match reg.get(R::STATUS3) {
        Some(w) => j.array("cell_voltage_errors", R::cell_errors(w))?,
        None => j.field("cell_voltage_errors", Option::<u8>::None)?,
    }
    j.object("raw_status", |k| {
        k.field("cell_voltage_alarms", reg.get_u32(R::CELL_VOLTAGE_ALARMS))?;
        k.field("cell_temp_alarms", reg.get_u32(R::CELL_TEMP_ALARMS))?;
        k.field("other_alarms", reg.get_u32(R::OTHER_ALARMS))?;
        k.field("status1", reg.get(R::STATUS1))?;
        k.field("status2", reg.get(R::STATUS2))?;
        k.field("status3", reg.get(R::STATUS3))?;
        k.field("charge_discharge", reg.get(R::CHARGE_DISCHARGE_STATUS))
    })?;

    // Protection thresholds (5200..)
    j.object("thresholds", |k| {
        for &(addr, name, unit) in R::LIMITS.iter() {
            let v = reg.get(addr);
            match unit {
                R::Unit::DeciVolt => k.field(name, v.map(deci))?,
                R::Unit::DeciCelsius => k.field(name, v.map(deci_signed))?,
                R::Unit::CentiAmp => k.field(name, v.map(|v| centi_signed(v as i16)))?,
                R::Unit::Raw => k.field(name, v)?,
            }
        }
        Ok(())
    })?;

    j.field("sessions", r.sessions)?;
    j.field("sessions_ok", r.sessions_ok)?;
    j.field(
        "last_error",
        (!r.last_error.is_empty()).then_some(r.last_error.as_str()),
    )
}
