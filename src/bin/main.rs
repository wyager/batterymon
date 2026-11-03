#![no_std]
#![no_main]
#![deny(
    clippy::mem_forget,
    reason = "mem::forget is generally not safe to do with esp_hal types, especially those \
    holding buffers for the duration of a data transfer."
)]
#![deny(clippy::large_stack_frames)]

use core::fmt::Write as _;

#[cfg(feature = "ble")]
use batterymon::ble_scan::Recorder;
use batterymon::{
    ble_scan,
    eth::{self, EthDriver, EthPeripherals},
};
#[cfg(feature = "ble")]
use bt_hci::controller::ExternalController;
use embassy_executor::Spawner;
#[cfg(feature = "ble")]
use embassy_futures::join::join;
use embassy_net::{Runner, Stack, StackResources, tcp::TcpSocket};
use embassy_time::{Duration, Instant, Timer};
use esp_backtrace as _;
use esp_hal::{clock::CpuClock, efuse, rng::Rng, timer::timg::TimerGroup};
#[cfg(feature = "ble")]
use esp_radio::ble::controller::BleConnector;
use log::{info, warn};
use static_cell::{ConstStaticCell, StaticCell};
#[cfg(feature = "ble")]
use trouble_host::prelude::*;

extern crate alloc;

#[cfg(feature = "ble")]
const CONNECTIONS_MAX: usize = 1;
#[cfg(feature = "ble")]
const L2CAP_CHANNELS_MAX: usize = 1;
const HTTP_PORT: u16 = 80;

// This creates a default app-descriptor required by the esp-idf bootloader.
esp_bootloader_esp_idf::esp_app_desc!();

/// ESP-IDF convention: the Ethernet MAC is the factory base MAC + 3.
fn ethernet_mac() -> [u8; 6] {
    let mut mac = [0u8; 6];
    mac.copy_from_slice(efuse::base_mac_address().as_bytes());
    mac[5] = mac[5].wrapping_add(3);
    mac
}

#[allow(
    clippy::large_stack_frames,
    reason = "it's not unusual to allocate larger buffers etc. in main"
)]
#[esp_rtos::main]
async fn main(spawner: Spawner) -> ! {
    esp_println::logger::init_logger_from_env();

    let config = esp_hal::Config::default().with_cpu_clock(CpuClock::max());
    let peripherals = esp_hal::init(config);

    esp_alloc::heap_allocator!(#[esp_hal::ram(reclaimed)] size: 98768);

    let timg0 = TimerGroup::new(peripherals.TIMG0);
    esp_rtos::start(timg0.timer0, peripherals.FROM_CPU_INTR0);
    info!("Embassy initialized");

    // ── Ethernet ────────────────────────────────────────────────────────────
    let mac = ethernet_mac();
    info!("Ethernet MAC {:02x?}", mac);
    let (eth, phy_power) = eth::init(
        EthPeripherals {
            eth: peripherals.ETH,
            phy_power: peripherals.GPIO12,
            ref_clk: peripherals.GPIO17,
            rxd0: peripherals.GPIO25,
            rxd1: peripherals.GPIO26,
            crs_dv: peripherals.GPIO27,
            txd0: peripherals.GPIO19,
            txd1: peripherals.GPIO22,
            tx_en: peripherals.GPIO21,
            mdc: peripherals.GPIO23,
            mdio: peripherals.GPIO18,
        },
        mac,
    )
    .await
    .expect("Ethernet init failed");

    let rng = Rng::new();
    let seed = (u64::from(rng.random()) << 32) | u64::from(rng.random());
    static STACK_RESOURCES: StaticCell<StackResources<4>> = StaticCell::new();
    let (stack, runner) = embassy_net::new(
        eth,
        embassy_net::Config::dhcpv4(Default::default()),
        STACK_RESOURCES.init(StackResources::new()),
        seed,
    );
    spawner.spawn(net_task(runner).expect("spawn net_task"));
    spawner.spawn(http_task(stack).expect("spawn http_task"));

    #[cfg(feature = "ble")]
    spawner.spawn(ble::ble_task(peripherals.BT).expect("spawn ble_task"));
    #[cfg(not(feature = "ble"))]
    {
        let _ = peripherals.BT;
        info!("BLE disabled at compile time");
    }

    // Keeps the PHY powered for the life of the program.
    let _phy_power = phy_power;
    loop {
        Timer::after(Duration::from_secs(3600)).await;
    }
}

/// BLE scanning task. In its own module so the `large_stack_frames` allow
/// also covers the spawn wrapper `#[embassy_executor::task]` generates.
#[cfg(feature = "ble")]
mod ble {
    #![allow(
        clippy::large_stack_frames,
        reason = "trouble-host's runner/scan futures are large. The task future is \
        statically allocated by embassy; only spawning briefly copies it via main's stack."
    )]

    use super::*;

    #[embassy_executor::task]
    pub async fn ble_task(bt: esp_hal::peripherals::BT<'static>) -> ! {
        // ── BLE ─────────────────────────────────────────────────────────────────
        type Controller = ExternalController<BleConnector<'static>, 20>;
        // Static so the ~2 KB of host buffers don't live on the stack.
        static RESOURCES: StaticCell<
            HostResources<Controller, DefaultPacketPool, CONNECTIONS_MAX, L2CAP_CHANNELS_MAX>,
        > = StaticCell::new();

        let transport = BleConnector::new(bt, Default::default()).expect("BLE init");
        let ble_controller: Controller = ExternalController::new(transport);
        let resources = RESOURCES.init_with(HostResources::new);
        let ble = trouble_host::new(ble_controller, resources).build();
        let mut ble_runner = ble.runner();
        let mut scanner = Scanner::new(ble.central());

        let _ = join(ble_runner.run_with_handler(&Recorder), async {
            let config = ScanConfig {
                // Passive: we only need the broadcast payloads, and it doesn't
                // make us transmit.
                active: false,
                ..Default::default()
            };
            let _session = match scanner.scan(&config).await {
                Ok(s) => s,
                Err(e) => {
                    warn!("BLE scan failed to start: {:?}", e);
                    loop {
                        Timer::after(Duration::from_secs(3600)).await;
                    }
                }
            };
            info!("BLE scanning");
            loop {
                Timer::after(Duration::from_secs(10)).await;
                let (reports, devices) =
                    ble_scan::STATS.lock(|s| (s.borrow().total_reports, s.borrow().devices.len()));
                info!("BLE: {} reports from {} devices", reports, devices);
            }
        })
        .await;

        unreachable!("BLE runner exited");
    }
}

#[embassy_executor::task]
async fn net_task(mut runner: Runner<'static, EthDriver>) -> ! {
    runner.run().await
}

/// Minimal HTTP/1.0 status page so we can check Ethernet from another machine.
#[allow(
    clippy::large_stack_frames,
    reason = "embassy-net socket futures; as an embassy task this future is \
    statically allocated, and the buffers are in HTTP_BUFFERS"
)]
#[embassy_executor::task]
async fn http_task(stack: Stack<'static>) -> ! {
    stack.wait_link_up().await;
    info!("Ethernet link up, waiting for DHCP");
    stack.wait_config_up().await;
    if let Some(cfg) = stack.config_v4() {
        info!("IP {} gateway {:?}", cfg.address, cfg.gateway);
    }

    let HttpBuffers { rx, tx, req, body } = HTTP_BUFFERS.take();
    loop {
        let mut socket = TcpSocket::new(stack, rx, tx);
        socket.set_timeout(Some(Duration::from_secs(5)));
        if let Err(e) = socket.accept(HTTP_PORT).await {
            warn!("accept: {:?}", e);
            continue;
        }
        let t0 = Instant::now();
        info!("HTTP connection from {:?}", socket.remote_endpoint());
        // Read (and ignore) the request; we serve the same page for any path.
        let n = match socket.read(req).await {
            Ok(n) => n,
            Err(e) => {
                warn!("HTTP read: {:?}", e);
                0
            }
        };
        let page = Page::from_request(&req[..n]);
        info!("HTTP read {} bytes, page {:?}", n, page);

        body.clear();
        match page {
            Page::Status => render_status(body),
            Page::Tiny => {
                let _ = body.push_str("ok\n");
            }
            Page::Pad(len) => {
                for _ in 0..len {
                    let _ = body.push('x');
                }
            }
        }
        let mut head: heapless::String<128> = heapless::String::new();
        let _ = write!(
            head,
            "HTTP/1.0 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        let wrote = async {
            write_all(&mut socket, head.as_bytes()).await?;
            write_all(&mut socket, body.as_bytes()).await?;
            socket.flush().await
        }
        .await;
        if let Err(e) = wrote {
            warn!("HTTP write: {:?}", e);
        }

        // Graceful close: send FIN, then drain until the peer closes too (or
        // the socket timeout fires), so unacked data isn't thrown away.
        socket.close();
        let mut sink = [0u8; 64];
        while let Ok(n) = socket.read(&mut sink).await {
            if n == 0 {
                break;
            }
        }
        info!(
            "HTTP done in {} ms, state {:?}",
            t0.elapsed().as_millis(),
            socket.state()
        );
        socket.abort();
        let _ = socket.flush().await;
    }
}

/// Response body capacity. The status page needs ~60 bytes per BLE device.
const BODY_CAP: usize = 3072;
/// Largest `/pad/<n>` body.
const MAX_PAD: usize = BODY_CAP;

/// HTTP server buffers. Static so they stay off the task's stack/future.
struct HttpBuffers {
    rx: [u8; 512],
    tx: [u8; 2048],
    req: [u8; 512],
    body: heapless::String<BODY_CAP>,
}

static HTTP_BUFFERS: ConstStaticCell<HttpBuffers> = ConstStaticCell::new(HttpBuffers {
    rx: [0; 512],
    tx: [0; 2048],
    req: [0; 512],
    body: heapless::String::new(),
});

/// Pages the HTTP server knows. `/tiny` and `/pad/<n>` exist to test
/// different frame sizes.
#[derive(Debug, Clone, Copy)]
enum Page {
    Status,
    Tiny,
    /// `n` bytes of padding (capped at [`MAX_PAD`]).
    Pad(usize),
}

impl Page {
    fn from_request(req: &[u8]) -> Self {
        if req.starts_with(b"GET /tiny") {
            Page::Tiny
        } else if let Some(rest) = req.strip_prefix(b"GET /pad/") {
            let digits = rest.iter().take_while(|b| b.is_ascii_digit());
            let n = digits.fold(0usize, |n, d| {
                n.saturating_mul(10).saturating_add(usize::from(d - b'0'))
            });
            Page::Pad(n.min(MAX_PAD))
        } else {
            Page::Status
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

fn render_status(out: &mut heapless::String<BODY_CAP>) {
    let now = Instant::now();
    let _ = writeln!(out, "uptime_s {}", now.as_secs());
    ble_scan::STATS.lock(|s| {
        let s = s.borrow();
        let _ = writeln!(out, "ble_reports {}", s.total_reports);
        let _ = writeln!(out, "ble_devices {}", s.devices.len());
        for d in s.devices.iter() {
            // BdAddr is little-endian on the wire; print it the usual way.
            let a = d.addr.raw();
            let _ = writeln!(
                out,
                "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} rssi {} count {} age_s {}",
                a[5],
                a[4],
                a[3],
                a[2],
                a[1],
                a[0],
                d.rssi,
                d.count,
                (now - d.last_seen).as_secs()
            );
        }
    });
}
