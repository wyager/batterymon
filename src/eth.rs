//! Ethernet bring-up for the Olimex ESP32-POE-ISO (LAN8720 PHY, RMII).
//!
//! Pinout (see docs/hardware.md):
//! - REF_CLK: ESP32 drives 50 MHz out on GPIO17 (APLL, EMAC_CLK_180)
//! - PHY power enable: GPIO12 (active high)
//! - MDC = GPIO23, MDIO = GPIO18, PHY address 0
//! - RMII data pins are fixed by the ESP32 IOMUX.

use core::{future::Future, pin::Pin, task::Context};

use embassy_time::{Duration, Timer};
use esp_hal::{
    Async,
    ethernet::{
        Ethernet, EthernetDmaStorage, RmiiPinBundle,
        clock::ApllClock,
        mac::{Duplex, LinkState, Speed},
        phy::{MdioBus, Phy, PhyError, generic::GenericPhy},
    },
    gpio::{Level, Output, OutputConfig},
    peripherals,
};
use static_cell::ConstStaticCell;

/// LAN8720 MDIO address on this board (PHYAD strapped to 0).
const PHY_ADDR: u8 = 0;

/// How often to re-read the PHY's link status over MDIO.
const LINK_POLL_INTERVAL: Duration = Duration::from_millis(500);

pub type EthDriver = Ethernet<'static, Async, PolledPhy>;

/// [`GenericPhy`] wakes its caller on every poll (a busy loop under
/// embassy-net). This wrapper rate-limits link polling with an embassy timer.
pub struct PolledPhy {
    inner: GenericPhy,
    timer: Timer,
    cached: LinkState,
}

impl PolledPhy {
    fn new(inner: GenericPhy) -> Self {
        Self {
            inner,
            timer: Timer::after_ticks(0),
            cached: LinkState {
                up: false,
                speed: Speed::_100M,
                duplex: Duplex::Full,
            },
        }
    }
}

impl Phy for PolledPhy {
    fn init<M: MdioBus>(&mut self, mdio: &mut M) -> Result<(), PhyError> {
        self.inner.init(mdio)
    }

    fn poll_link<M: MdioBus>(&mut self, mdio: &mut M, cx: Option<&mut Context<'_>>) -> LinkState {
        if let Some(cx) = cx {
            if Pin::new(&mut self.timer).poll(cx).is_pending() {
                return self.cached;
            }
            self.timer = Timer::after(LINK_POLL_INTERVAL);
            // Register the waker for the next interval.
            let _ = Pin::new(&mut self.timer).poll(cx);
        }
        self.cached = self.inner.poll_link(mdio, None);
        self.cached
    }

    fn address(&self) -> u8 {
        self.inner.address()
    }
}

/// The pins and peripherals Ethernet needs. Taking them by value means
/// nothing else can use them by accident.
pub struct EthPeripherals {
    pub eth: peripherals::ETH<'static>,
    pub phy_power: peripherals::GPIO12<'static>,
    pub ref_clk: peripherals::GPIO17<'static>,
    pub rxd0: peripherals::GPIO25<'static>,
    pub rxd1: peripherals::GPIO26<'static>,
    pub crs_dv: peripherals::GPIO27<'static>,
    pub txd0: peripherals::GPIO19<'static>,
    pub txd1: peripherals::GPIO22<'static>,
    pub tx_en: peripherals::GPIO21<'static>,
    pub mdc: peripherals::GPIO23<'static>,
    pub mdio: peripherals::GPIO18<'static>,
}

/// Keeps the PHY powered. Dropping this would cut power to the PHY, so hold
/// on to it for as long as Ethernet should work.
pub struct PhyPower(#[allow(dead_code, reason = "held for its Drop side effect")] Output<'static>);

static DMA_STORAGE: ConstStaticCell<EthernetDmaStorage<10, 10>> =
    ConstStaticCell::new(EthernetDmaStorage::new());

/// Powers up the PHY and initialises the EMAC. Can only be called once
/// (it takes the static DMA buffers).
pub async fn init(
    p: EthPeripherals,
    mac_addr: [u8; 6],
) -> Result<(EthDriver, PhyPower), esp_hal::ethernet::Error> {
    // The PHY needs a moment after power-up before it answers on MDIO.
    let phy_power = Output::new(p.phy_power, Level::High, OutputConfig::default());
    Timer::after(Duration::from_millis(100)).await;

    let eth = Ethernet::new(
        p.eth,
        DMA_STORAGE.take(),
        mac_addr,
        PolledPhy::new(GenericPhy::new(PHY_ADDR)),
        RmiiPinBundle {
            clock: ApllClock::new(p.ref_clk),
            rxd0: p.rxd0,
            rxd1: p.rxd1,
            rx_dv: p.crs_dv,
            txd0: p.txd0,
            txd1: p.txd1,
            tx_en: p.tx_en,
            mdc: p.mdc,
            mdio: p.mdio,
        },
    )?
    .into_async();

    Ok((eth, PhyPower(phy_power)))
}
