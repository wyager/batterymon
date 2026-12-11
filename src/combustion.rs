//! Combustion Inc. BLE advertisement decoding (Predictive Thermometer probes,
//! Giant Grill Gauge, MeatNet repeater nodes such as the Booster).
//!
//! Everything arrives in manufacturer-specific data with company id
//! [`COMPANY_ID`]; nothing is encrypted and no connection is needed. Source:
//! <https://github.com/combustion-inc/combustion-documentation>
//! (`probe_ble_specification.rst`, `meatnet_node_ble_specification.rst`,
//! `gauge_ble_specification.rst`), checked against a probe, a Gauge and a
//! Booster (2026-12-09).
//!
//! The first payload byte is the product type and decides the layout:
//!
//! | type | sender | layout after the type byte |
//! |---|---|---|
//! | 1 | probe | serial u32 LE, 13 B temperatures, mode/id, battery/virtual, (network, unused), overheating, preferences |
//! | 2 | any node, repeating a probe | serial u32 LE, 13 B temperatures, mode/id, battery/virtual, network (hop count), overheating |
//! | 3 | Gauge | serial 10 B ASCII, temperature u16, status flags, battery %, high/low alarm u32, preferences, gauge id |
//! | 4/5/6 | Display / Booster / Engine | serial 10 B ASCII, then undocumented bytes |
//!
//! A node sends its own advert and one type-2 advert per probe it can hear,
//! all from the same address, so one advertiser yields several payloads.
//! Real adverts carry one more trailing byte than the spec's tables (23 bytes
//! after the company id for types 2 and 3); only the documented fields are
//! required here.
//!
//! "Bit 1" in the spec is the least significant bit of the little-endian
//! field.
//!
//! This module only uses `core`, so `scripts/test-host.sh` can run its tests
//! on the build machine.

use core::fmt;

/// Bluetooth SIG company identifier of Combustion Inc.
pub const COMPANY_ID: u16 = 0x09C7;

/// A temperature in hundredths of a degree Celsius.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct CentiCelsius(pub i32);

impl CentiCelsius {
    /// Probe thermistors: 13 bits, 0.05 °C steps from −20 °C.
    const fn from_probe_raw(raw: u16) -> Self {
        Self(raw as i32 * 5 - 2000)
    }

    /// Gauge sensor and alarm set points: 13 bits, 0.1 °C steps from −20 °C.
    const fn from_gauge_raw(raw: u16) -> Self {
        Self(raw as i32 * 10 - 2000)
    }
}

/// Serial number of a probe, printed as the app shows it (8 hex digits).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ProbeSerial(pub u32);

impl fmt::Display for ProbeSerial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:08X}", self.0)
    }
}

/// Serial number of a node (Gauge, Booster, ...): 10 ASCII characters.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct NodeSerial(pub [u8; 10]);

impl fmt::Display for NodeSerial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for &b in &self.0 {
            let c = if b.is_ascii_graphic() { b as char } else { '?' };
            fmt::Write::write_char(f, c)?;
        }
        Ok(())
    }
}

/// How a probe's data reached us.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeSource {
    /// The probe's own advert.
    Direct,
    /// A MeatNet node's copy. `hops` (1..=4) is how many repeater hops the
    /// data had taken when the node sent it.
    Relayed { hops: u8 },
}

/// Which physical sensors the probe currently takes as the food's core and
/// surface and as the ambient temperature. Sensor numbers are 1-based
/// (1 = T1, the tip).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VirtualSensors {
    /// T1..=T6 (values 6 and 7 of the 3-bit field are undefined: `None`).
    pub core: Option<u8>,
    /// T4..=T7.
    pub surface: u8,
    /// T5..=T8.
    pub ambient: u8,
}

impl VirtualSensors {
    /// From the 7-bit field (already shifted down past the battery bit).
    const fn from_bits(v: u8) -> Self {
        let core = v & 0x07;
        Self {
            core: if core <= 5 { Some(core + 1) } else { None },
            surface: ((v >> 3) & 0x03) + 4,
            ambient: ((v >> 5) & 0x03) + 5,
        }
    }
}

/// A Normal-mode reading: all eight thermistors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NormalReading {
    /// T1 (tip) ..= T8 (handle).
    pub temperatures: [CentiCelsius; 8],
    pub virtual_sensors: VirtualSensors,
}

impl NormalReading {
    fn sensor(&self, number: u8) -> Option<CentiCelsius> {
        self.temperatures
            .get(usize::from(number.checked_sub(1)?))
            .copied()
    }

    /// Temperature of the sensor the probe considers the food's core.
    pub fn core(&self) -> Option<CentiCelsius> {
        self.sensor(self.virtual_sensors.core?)
    }

    pub fn surface(&self) -> Option<CentiCelsius> {
        self.sensor(self.virtual_sensors.surface)
    }

    pub fn ambient(&self) -> Option<CentiCelsius> {
        self.sensor(self.virtual_sensors.ambient)
    }
}

/// What an advert's temperature fields hold, which depends on its mode. A
/// probe that is being handled sends Normal and Instant Read adverts in
/// turn, so neither replaces the other.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeReading {
    Normal(NormalReading),
    /// A single fast reading from the tip; the other fields are zero.
    InstantRead(CentiCelsius),
    /// Mode is Error or the reserved value: the fields mean nothing.
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Probe {
    pub serial: ProbeSerial,
    pub reading: ProbeReading,
    /// Color the user picked, 0..=7 (0 yellow, 1 grey, the rest unnamed).
    pub color: u8,
    /// Probe number as the user sees it, 1..=8.
    pub id: u8,
    pub battery_low: bool,
    /// One bit per thermistor that is over its limit. Nonzero means
    /// overheating; the spec contradicts itself on the bit order, so don't
    /// read individual bits.
    pub overheating_mask: u8,
}

/// One of the Gauge's two temperature alarms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Alarm {
    /// The user has set this alarm.
    pub set: bool,
    /// The temperature is past the set point right now.
    pub tripped: bool,
    /// The Gauge is sounding (false once silenced).
    pub alarming: bool,
    pub set_point: CentiCelsius,
}

impl Alarm {
    const fn from_bits(v: u16) -> Self {
        Self {
            set: v & 0x0001 != 0,
            tripped: v & 0x0002 != 0,
            alarming: v & 0x0004 != 0,
            set_point: CentiCelsius::from_gauge_raw((v >> 3) & 0x1FFF),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gauge {
    pub serial: NodeSerial,
    /// `None` when the Gauge reports no sensor connected.
    pub temperature: Option<CentiCelsius>,
    pub overheating: bool,
    pub battery_low: bool,
    /// Always 100 on current firmware (the coin cells can't be gauged); use
    /// `battery_low`.
    pub battery_percent: u8,
    pub high_alarm: Alarm,
    pub low_alarm: Alarm,
    /// Gauge number as the user sees it (stored zero-based).
    pub id: u16,
}

/// The nodes whose own advert we don't decode beyond the serial number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeKind {
    Display,
    Booster,
    Engine,
}

impl NodeKind {
    pub fn name(self) -> &'static str {
        match self {
            NodeKind::Display => "display",
            NodeKind::Booster => "booster",
            NodeKind::Engine => "engine",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Advert {
    Probe {
        source: ProbeSource,
        probe: Probe,
    },
    Gauge(Gauge),
    /// A node's "repeated probe" advert with serial 0 and every field zero.
    /// Not in the spec; the Booster sends it when it has no probe to repeat.
    NoProbeToRelay,
    /// A node announcing itself.
    Node {
        kind: NodeKind,
        serial: NodeSerial,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// Shorter than the documented layout for its product type.
    TooShort {
        product_type: u8,
        len: usize,
    },
    /// A product type the spec doesn't list (0 is "unknown").
    UnknownProductType(u8),
    Empty,
}

const PROBE_SERIAL: usize = 1;
const PROBE_TEMPS: usize = 5;
const PROBE_MODE_ID: usize = 18;
const PROBE_BATTERY_VIRTUAL: usize = 19;
const PROBE_NETWORK: usize = 20;
const PROBE_OVERHEATING: usize = 21;
/// Type, serial, temperatures, mode/id, battery/virtual, network, overheating.
const PROBE_MIN_LEN: usize = 22;

const NODE_SERIAL: usize = 1;
const NODE_MIN_LEN: usize = 11;
const GAUGE_TEMP: usize = 11;
const GAUGE_FLAGS: usize = 13;
const GAUGE_BATTERY: usize = 14;
const GAUGE_ALARMS: usize = 15;
const GAUGE_ID: usize = 20;
/// Type, serial, temperature, flags, battery, alarms, preferences, id.
const GAUGE_MIN_LEN: usize = 21;

/// Decodes manufacturer-specific data, without the two company-id bytes.
pub fn decode(payload: &[u8]) -> Result<Advert, DecodeError> {
    let &product_type = payload.first().ok_or(DecodeError::Empty)?;
    let need = |min: usize| {
        if payload.len() < min {
            Err(DecodeError::TooShort {
                product_type,
                len: payload.len(),
            })
        } else {
            Ok(())
        }
    };
    let node_serial = || {
        let mut s = [0u8; 10];
        s.copy_from_slice(&payload[NODE_SERIAL..NODE_SERIAL + 10]);
        NodeSerial(s)
    };
    let node = |kind| {
        need(NODE_MIN_LEN)?;
        Ok(Advert::Node {
            kind,
            serial: node_serial(),
        })
    };
    match product_type {
        1 | 2 => {
            need(PROBE_MIN_LEN)?;
            let source = if product_type == 1 {
                ProbeSource::Direct
            } else {
                ProbeSource::Relayed {
                    hops: (payload[PROBE_NETWORK] & 0x03) + 1,
                }
            };
            let probe = decode_probe(payload);
            if product_type == 2 && probe.serial == ProbeSerial(0) {
                return Ok(Advert::NoProbeToRelay);
            }
            Ok(Advert::Probe { source, probe })
        }
        3 => {
            need(GAUGE_MIN_LEN)?;
            let raw = u16::from_le_bytes([payload[GAUGE_TEMP], payload[GAUGE_TEMP + 1]]) & 0x1FFF;
            let flags = payload[GAUGE_FLAGS];
            let sensor_present = flags & 0x01 != 0;
            let alarms = u32::from_le_bytes([
                payload[GAUGE_ALARMS],
                payload[GAUGE_ALARMS + 1],
                payload[GAUGE_ALARMS + 2],
                payload[GAUGE_ALARMS + 3],
            ]);
            Ok(Advert::Gauge(Gauge {
                serial: node_serial(),
                temperature: sensor_present.then_some(CentiCelsius::from_gauge_raw(raw)),
                overheating: flags & 0x02 != 0,
                battery_low: flags & 0x04 != 0,
                battery_percent: payload[GAUGE_BATTERY],
                high_alarm: Alarm::from_bits(alarms as u16),
                low_alarm: Alarm::from_bits((alarms >> 16) as u16),
                id: u16::from(payload[GAUGE_ID]) + 1,
            }))
        }
        4 => node(NodeKind::Display),
        5 => node(NodeKind::Booster),
        6 => node(NodeKind::Engine),
        other => Err(DecodeError::UnknownProductType(other)),
    }
}

/// `payload` is at least [`PROBE_MIN_LEN`] long.
fn decode_probe(payload: &[u8]) -> Probe {
    let serial = ProbeSerial(u32::from_le_bytes([
        payload[PROBE_SERIAL],
        payload[PROBE_SERIAL + 1],
        payload[PROBE_SERIAL + 2],
        payload[PROBE_SERIAL + 3],
    ]));
    // 8 x 13 bits, little-endian, T1 in the lowest bits.
    let mut packed = [0u8; 16];
    packed[..13].copy_from_slice(&payload[PROBE_TEMPS..PROBE_TEMPS + 13]);
    let packed = u128::from_le_bytes(packed);
    let raw = |i: usize| ((packed >> (13 * i)) & 0x1FFF) as u16;

    let mode_id = payload[PROBE_MODE_ID];
    let battery_virtual = payload[PROBE_BATTERY_VIRTUAL];
    let reading = match mode_id & 0x03 {
        0 => ProbeReading::Normal(NormalReading {
            temperatures: core::array::from_fn(|i| CentiCelsius::from_probe_raw(raw(i))),
            virtual_sensors: VirtualSensors::from_bits(battery_virtual >> 1),
        }),
        1 => ProbeReading::InstantRead(CentiCelsius::from_probe_raw(raw(0))),
        _ => ProbeReading::Unavailable,
    };
    Probe {
        serial,
        reading,
        color: (mode_id >> 2) & 0x07,
        id: ((mode_id >> 5) & 0x07) + 1,
        battery_low: battery_virtual & 0x01 != 0,
        overheating_mask: payload[PROBE_OVERHEATING],
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::{string::ToString, vec::Vec};

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    fn probe(s: &str) -> (ProbeSource, Probe) {
        match decode(&hex(s)) {
            Ok(Advert::Probe { source, probe }) => (source, probe),
            other => panic!("not a probe: {other:?}"),
        }
    }

    fn normal(p: &Probe) -> NormalReading {
        match p.reading {
            ProbeReading::Normal(n) => n,
            other => panic!("not a normal reading: {other:?}"),
        }
    }

    fn centi(v: [i32; 8]) -> [CentiCelsius; 8] {
        v.map(CentiCelsius)
    }

    // The payloads below were captured on 2026-12-09 from a probe (lying on a
    // desk, then held in a hand), a Giant Grill Gauge and a Booster.
    const DIRECT: &str = "01a91b0210396367e88c9c21348206d2a01a00e0000004";
    const VIA_BOOSTER: &str = "02a91b0210396367e88c9c21348206d2a01a00e0400000";
    const VIA_GAUGE: &str = "02a91b0210370367e08c9b01348206d2a81a00e0000000";
    const GAUGE: &str = "0347303030303031433135b00101640000000001000000";
    const BOOSTER: &str = "0543523130303044433442010000000000000000000000";

    #[test]
    fn probe_direct() {
        let (source, p) = probe(DIRECT);
        assert_eq!(source, ProbeSource::Direct);
        assert_eq!(p.serial.to_string(), "10021BA9");
        assert_eq!((p.id, p.color), (1, 0));
        assert!(!p.battery_low);
        assert_eq!(p.overheating_mask, 0);
        let n = normal(&p);
        assert_eq!(
            n.temperatures,
            centi([2125, 2135, 2130, 2125, 2170, 2165, 2200, 2260])
        );
        // 0xe0: battery ok, core T1, surface T6, ambient T8.
        assert_eq!(
            n.virtual_sensors,
            VirtualSensors {
                core: Some(1),
                surface: 6,
                ambient: 8
            }
        );
        assert_eq!(n.core(), Some(CentiCelsius(2125)));
        assert_eq!(n.surface(), Some(CentiCelsius(2165)));
        assert_eq!(n.ambient(), Some(CentiCelsius(2260)));
    }

    #[test]
    fn probe_relayed_by_gauge_and_booster() {
        // The Booster's copy of the `DIRECT` reading (network byte 0x40:
        // reserved bits set, hop count field 0).
        let (source, p) = probe(VIA_BOOSTER);
        assert_eq!(source, ProbeSource::Relayed { hops: 1 });
        assert_eq!(p, probe(DIRECT).1);

        // A later reading, repeated by the Gauge.
        let (source, p) = probe(VIA_GAUGE);
        assert_eq!(source, ProbeSource::Relayed { hops: 1 });
        assert_eq!(
            normal(&p).temperatures,
            centi([2115, 2120, 2120, 2115, 2160, 2165, 2200, 2265])
        );
    }

    #[test]
    fn relayed_hop_count() {
        let mut p = hex(VIA_BOOSTER);
        p[PROBE_NETWORK] = 0x02;
        assert!(matches!(
            decode(&p),
            Ok(Advert::Probe {
                source: ProbeSource::Relayed { hops: 3 },
                ..
            })
        ));
    }

    #[test]
    fn instant_read_alternates_with_normal() {
        // Consecutive adverts from the probe while it was held: a Normal one
        // and an Instant Read one (0x0378 -> 24.4 °C, the Normal one's T1).
        let (_, n) = probe("01a91b021078c36ffc0dc0b1381447e2a81b00c0000004");
        assert_eq!(
            normal(&n).temperatures,
            centi([2440, 2470, 2475, 2480, 2535, 2530, 2525, 2425])
        );
        let (_, i) = probe("01a91b02107803000000000000000000000001c0000004");
        assert_eq!(i.reading, ProbeReading::InstantRead(CentiCelsius(2440)));
        assert_eq!(i.serial, n.serial);
        // ...and the Booster's copy of the Instant Read one.
        let (source, r) = probe("02a91b02107803000000000000000000000001c0000000");
        assert_eq!(source, ProbeSource::Relayed { hops: 1 });
        assert_eq!(r, i);
    }

    #[test]
    fn probe_modes_id_and_color() {
        let mut p = hex(DIRECT);
        // Instant read, color 5, id 3 (stored as 2): 0b010_101_01.
        p[PROBE_MODE_ID] = 0b0101_0101;
        let Ok(Advert::Probe { probe, .. }) = decode(&p) else {
            panic!("not a probe");
        };
        assert_eq!(probe.reading, ProbeReading::InstantRead(CentiCelsius(2125)));
        assert_eq!((probe.id, probe.color), (3, 5));

        for mode in [2, 3] {
            p[PROBE_MODE_ID] = mode;
            let Ok(Advert::Probe { probe, .. }) = decode(&p) else {
                panic!("not a probe");
            };
            assert_eq!(probe.reading, ProbeReading::Unavailable);
        }
    }

    #[test]
    fn probe_temperature_range_and_flags() {
        // All thermistor bits set: 8191 * 0.05 - 20 = 389.55 °C.
        let mut raw = hex("01a91b0210ffffffffffffffffffffffffff0001000000");
        raw[PROBE_OVERHEATING] = 0x81;
        let Ok(Advert::Probe { probe: p, .. }) = decode(&raw) else {
            panic!("not a probe");
        };
        assert_eq!(normal(&p).temperatures, centi([38955; 8]));
        assert!(p.battery_low);
        assert_eq!(p.overheating_mask, 0x81);
        // Virtual sensor bits all zero: core T1, surface T4, ambient T5.
        assert_eq!(
            normal(&p).virtual_sensors,
            VirtualSensors {
                core: Some(1),
                surface: 4,
                ambient: 5
            }
        );

        // All zero: -20 °C. Core field 7 is undefined.
        let (_, p) = probe("01a91b021000000000000000000000000000000e000000");
        assert_eq!(normal(&p).temperatures, centi([-2000; 8]));
        assert_eq!(normal(&p).virtual_sensors.core, None);
        assert_eq!(normal(&p).core(), None);
    }

    #[test]
    fn node_with_no_probe() {
        // What the Booster sent once the probe was back in its charger.
        let empty = "0200000000000000000000000000000000000000000000";
        assert_eq!(decode(&hex(empty)), Ok(Advert::NoProbeToRelay));
        // A probe's own advert is never taken for one.
        let mut p = hex(empty);
        p[0] = 1;
        assert!(matches!(decode(&p), Ok(Advert::Probe { .. })));
    }

    #[test]
    fn gauge() {
        let Ok(Advert::Gauge(g)) = decode(&hex(GAUGE)) else {
            panic!("not a gauge");
        };
        assert_eq!(g.serial.to_string(), "G000001C15");
        // 0x01b0 = 432 -> 23.2 °C.
        assert_eq!(g.temperature, Some(CentiCelsius(2320)));
        assert!(!g.overheating && !g.battery_low);
        assert_eq!(g.battery_percent, 100);
        assert!(!g.high_alarm.set && !g.low_alarm.set);
        assert_eq!(g.id, 1);
    }

    #[test]
    fn gauge_flags_and_alarms() {
        let mut p = hex(GAUGE);
        // No sensor, overheating, low battery.
        p[GAUGE_FLAGS] = 0b110;
        // High alarm: set + alarming at 150.0 °C (raw 1700); low alarm: set +
        // tripped at 0.0 °C (raw 200).
        let high: u16 = (1700 << 3) | 0b101;
        let low: u16 = (200 << 3) | 0b011;
        p[GAUGE_ALARMS..GAUGE_ALARMS + 2].copy_from_slice(&high.to_le_bytes());
        p[GAUGE_ALARMS + 2..GAUGE_ALARMS + 4].copy_from_slice(&low.to_le_bytes());
        p[GAUGE_ID] = 255;
        let Ok(Advert::Gauge(g)) = decode(&p) else {
            panic!("not a gauge");
        };
        assert_eq!(g.temperature, None);
        assert!(g.overheating && g.battery_low);
        assert_eq!(
            g.high_alarm,
            Alarm {
                set: true,
                tripped: false,
                alarming: true,
                set_point: CentiCelsius(15000)
            }
        );
        assert_eq!(
            g.low_alarm,
            Alarm {
                set: true,
                tripped: true,
                alarming: false,
                set_point: CentiCelsius(0)
            }
        );
        assert_eq!(g.id, 256);
    }

    #[test]
    fn booster_announces_itself() {
        let Ok(Advert::Node { kind, serial }) = decode(&hex(BOOSTER)) else {
            panic!("not a node");
        };
        assert_eq!(kind, NodeKind::Booster);
        assert_eq!(serial.to_string(), "CR1000DC4B");
    }

    #[test]
    fn rejects_short_and_unknown() {
        assert_eq!(decode(&[]), Err(DecodeError::Empty));
        assert_eq!(decode(&[0, 1, 2]), Err(DecodeError::UnknownProductType(0)));
        assert_eq!(decode(&[9; 23]), Err(DecodeError::UnknownProductType(9)));
        let p = hex(DIRECT);
        for len in 1..PROBE_MIN_LEN {
            assert_eq!(
                decode(&p[..len]),
                Err(DecodeError::TooShort {
                    product_type: 1,
                    len
                })
            );
        }
        assert!(decode(&p[..PROBE_MIN_LEN]).is_ok());
        let g = hex(GAUGE);
        assert!(decode(&g[..GAUGE_MIN_LEN - 1]).is_err());
        assert!(decode(&g[..GAUGE_MIN_LEN]).is_ok());
        let b = hex(BOOSTER);
        assert!(decode(&b[..NODE_MIN_LEN - 1]).is_err());
        assert!(decode(&b[..NODE_MIN_LEN]).is_ok());
    }
}
