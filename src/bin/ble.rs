//! BLE: the scanner shared by both firmware variants. What is done with the
//! adverts, and whether anything is connected to, is up to the variant
//! (`ble/battery.rs` or, with the `combustion` feature, `ble/combustion.rs`).
#![allow(
    clippy::large_stack_frames,
    reason = "trouble-host's runner/scan/GATT futures are large. The task future is \
    statically allocated by embassy; only spawning briefly copies it via main's stack."
)]

use core::sync::atomic::AtomicBool;

use batterymon::capture;
use bt_hci::{controller::ExternalController, param::LeAdvReportsIter};
use embassy_futures::join::join;
use esp_radio::ble::controller::BleConnector;
use static_cell::StaticCell;
use trouble_host::prelude::*;

#[cfg(not(feature = "combustion"))]
mod battery;
#[cfg(not(feature = "combustion"))]
use battery as variant;
#[cfg(feature = "combustion")]
mod combustion;
#[cfg(feature = "combustion")]
use combustion as variant;

const CONNECTIONS_MAX: usize = 1;
/// Signal + ATT, plus one spare.
const L2CAP_CHANNELS_MAX: usize = 3;

/// Set by the HTTP server during an OTA upload so the radio stays quiet.
pub static PAUSE: AtomicBool = AtomicBool::new(false);

type Controller = ExternalController<BleConnector<'static>, 20>;
type Pool = DefaultPacketPool;

/// Feeds every advert into [`capture`] and to the firmware variant.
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
            variant::on_advert(report.addr, report.rssi, report.data);
        }
    }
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

    let _ = join(
        runner.run_with_handler(&Recorder),
        variant::capture_loop(&stack),
    )
    .await;
    unreachable!("BLE runner exited");
}
