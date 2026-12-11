//! Combustion firmware: scan only. Probes, the Gauge and MeatNet nodes put
//! all their readings in unencrypted adverts, so nothing is connected to.

use core::sync::atomic::Ordering;

use batterymon::{capture, combustion, event};
use embassy_time::{Duration, Timer};
use trouble_host::prelude::*;

use super::{Controller, PAUSE, Pool};

/// The scan is stopped and started again this often. The battery firmware's
/// 30 s scan / stop / scan cycle is the only pattern proven on this board,
/// so this keeps to it rather than leaving one scan running for weeks.
const SCAN_WINDOW: Duration = Duration::from_secs(30);

/// Called for every advertising report.
pub fn on_advert(_addr: BdAddr, rssi: i8, data: &[u8]) {
    // Not keyed by address: a node sends its own advert and a copy of each
    // probe's from one address, and a probe is identified by its serial.
    if let Some((combustion::COMPANY_ID, payload)) = capture::manufacturer_data(data) {
        capture::record_combustion(rssi, payload);
    }
}

pub async fn capture_loop(stack: &Stack<'_, Controller, Pool>) -> ! {
    let mut central = stack.central();
    let scan_config = ScanConfig {
        // Passive: the readings are in the adverts. An active scan would make
        // every device in range answer with a scan response, which costs the
        // probe and the coin-cell Gauge battery for nothing.
        active: false,
        ..Default::default()
    };

    loop {
        while PAUSE.load(Ordering::Relaxed) {
            Timer::after(Duration::from_secs(1)).await;
        }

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
    }
}
