//! HTTP/1.0 server: capture data for remote analysis, plus OTA.
//!
//! GET  /                 summary
//! GET  /devices          every BLE advertiser with its latest raw payloads
//! GET  /log?since=N      event log lines with seq > N ("seq t_ms text")
//! GET  /status.json      machine-readable state, for polling
//! (plus the firmware variant's own pages: `http/battery.rs` or, with the
//! `combustion` feature, `http/combustion.rs`)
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
    capture::{Addr, DEVICES, LOG},
    event,
    hex::Hex,
    ota::{SECTOR, Upload},
};
use embassy_net::{Stack, tcp::TcpSocket};
use embassy_time::{Duration, Instant, Timer};
use heapless::String;
use log::warn;
use static_cell::ConstStaticCell;

use crate::{BOOT_STATUS, FLASH, ble, secrets};

#[cfg(not(feature = "combustion"))]
mod battery;
#[cfg(not(feature = "combustion"))]
use battery as variant;
#[cfg(feature = "combustion")]
mod combustion;
#[cfg(feature = "combustion")]
use combustion as variant;

const PORT: u16 = 80;
const HEAD_CAP: usize = 1024;
/// Which firmware variant this image is (`/` and the boot log print it).
pub const FIRMWARE: &str = variant::FIRMWARE;
pub const BODY_CAP: usize = variant::BODY_CAP;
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
        (Method::Get, path) if variant::page(path, body) => (OK, After::Nothing),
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

async fn summary(out: &mut Body) {
    let _ = writeln!(out, "build {}", secrets::BUILD_ID);
    let _ = writeln!(out, "firmware {}", FIRMWARE);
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
    variant::summary(out);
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

/// `null` until the first reading, then whole seconds since it.
fn age(t: Option<Instant>) -> Option<u32> {
    t.map(|t| (Instant::now() - t).as_secs() as u32)
}

/// Machine-readable state, for polling: `build`, `uptime_s`, then whatever
/// the firmware variant reports.
fn status_json(out: &mut Body) -> core::fmt::Result {
    let mut o = batterymon::json::Object::new(out)?;
    o.field("build", secrets::BUILD_ID)?;
    o.field("uptime_s", Instant::now().as_secs() as u32)?;
    variant::status_json(&mut o)?;
    o.end()
}
