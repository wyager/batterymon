//! Combustion firmware pages.
//!
//! GET  /combustion       every probe, Gauge and node heard, as text

use core::fmt::Write as _;

use batterymon::{
    capture::{COMBUSTION, CombustionState, Heard},
    combustion::{Alarm, CentiCelsius},
    json::{Fixed, Object},
};
use embassy_time::Instant;
use heapless::String;

use super::{Body, age};

pub const FIRMWARE: &str = "combustion";
/// Full tables (8 probes at ~520 bytes, 4 Gauges at ~330, 8 nodes at ~90)
/// come to about 6.2 KB.
pub const BODY_CAP: usize = 8192;

fn celsius(t: CentiCelsius) -> Fixed {
    Fixed::new(t.0.into(), 2)
}

fn heard_age(h: Heard) -> u32 {
    (Instant::now() - h.at).as_secs() as u32
}

/// The variant's part of `GET /`.
pub fn summary(out: &mut Body) {
    let _ = writeln!(out, "\n# combustion");
    text(out);
}

/// Serves the variant's own GET pages. False if `path` isn't one.
pub fn page(path: &str, out: &mut Body) -> bool {
    match path {
        "/combustion" => text(out),
        _ => return false,
    }
    true
}

fn text(out: &mut Body) {
    COMBUSTION.lock(|c| {
        let c = c.borrow();
        let _ = writeln!(
            out,
            "probes {} gauges {} nodes {} decode_errors {} last_error {:?}",
            c.probes.len(),
            c.gauges.len(),
            c.nodes.len(),
            c.decode_errors,
            c.last_error
        );
        for e in c.probes.iter() {
            let p = &e.latest;
            let _ = write!(
                out,
                "probe {} id={} color={} age_s={} reports={} battery_low={} overheating_mask={:#04x}",
                p.serial,
                p.id,
                p.color,
                (Instant::now() - e.updated).as_secs(),
                e.reports,
                p.battery_low,
                p.overheating_mask
            );
            if let Some(h) = e.direct {
                let _ = write!(out, " direct={}s/{}dBm", heard_age(h), h.rssi);
            }
            if let Some((h, hops)) = e.relayed {
                let _ = write!(
                    out,
                    " relayed={}s/{}dBm/{}hop",
                    heard_age(h),
                    h.rssi,
                    hops
                );
            }
            let _ = writeln!(out);
            if let Some((n, at)) = e.normal {
                let _ = write!(out, "  t1..t8_c");
                for t in n.temperatures {
                    let _ = write!(out, " {}", celsius(t));
                }
                let v = n.virtual_sensors;
                let _ = write!(out, " age_s={}\n  core ", (Instant::now() - at).as_secs());
                match v.core {
                    Some(c) => {
                        let _ = write!(out, "T{c}");
                    }
                    None => {
                        let _ = out.push_str("unknown");
                    }
                }
                let _ = writeln!(out, " surface T{} ambient T{}", v.surface, v.ambient);
            }
            if let Some((t, at)) = e.instant_read {
                let _ = writeln!(
                    out,
                    "  instant_read_c {} age_s={}",
                    celsius(t),
                    (Instant::now() - at).as_secs()
                );
            }
        }
        for e in c.gauges.iter() {
            let g = &e.gauge;
            let mut temp: String<12> = String::new();
            match g.temperature {
                Some(t) => {
                    let _ = write!(temp, "{}", celsius(t));
                }
                None => {
                    let _ = temp.push_str("no_sensor");
                }
            }
            let _ = writeln!(
                out,
                "gauge {} id={} temp_c={} age_s={} rssi={} reports={} battery_low={} overheating={} high={:?} low={:?}",
                g.serial,
                g.id,
                temp.as_str(),
                heard_age(e.heard),
                e.heard.rssi,
                e.reports,
                g.battery_low,
                g.overheating,
                g.high_alarm,
                g.low_alarm
            );
        }
        for e in c.nodes.iter() {
            let _ = writeln!(
                out,
                "{} {} age_s={} rssi={} reports={}",
                e.kind.name(),
                e.serial,
                heard_age(e.heard),
                e.heard.rssi,
                e.reports
            );
        }
    });
}

/// Machine-readable state of every device heard, for polling. Temperatures
/// are °C; missing values are `null`. `age_s` says how old a reading is: the
/// devices advertise several times a second while awake, so past a minute
/// the device is off, in its charger or out of range (entries are kept, not
/// dropped).
pub fn status_json(o: &mut Object<'_, Body>) -> core::fmt::Result {
    o.field("firmware", FIRMWARE)?;
    COMBUSTION.lock(|c| {
        let c = c.borrow();
        combustion_json(o, &c)
    })
}

fn combustion_json(o: &mut Object<'_, Body>, c: &CombustionState) -> core::fmt::Result {
    o.objects("probes", c.probes.iter(), |j, e| {
        let p = &e.latest;
        let mut serial: String<8> = String::new();
        let _ = write!(serial, "{}", p.serial);
        j.field("serial", serial.as_str())?;
        j.field("id", p.id)?;
        j.field("color", p.color)?;
        // Any advert from or about this probe.
        j.field("age_s", age(Some(e.updated)))?;
        // T1 (tip) ..= T8 (handle), from the last Normal-mode advert.
        let normal = e.normal.map(|(n, _)| n);
        j.field("temps_age_s", age(e.normal.map(|(_, at)| at)))?;
        match normal {
            Some(n) => j.array("temps_c", n.temperatures.map(celsius))?,
            None => j.field("temps_c", Option::<u8>::None)?,
        }
        j.field("core_c", normal.and_then(|n| n.core()).map(celsius))?;
        j.field("surface_c", normal.and_then(|n| n.surface()).map(celsius))?;
        j.field("ambient_c", normal.and_then(|n| n.ambient()).map(celsius))?;
        // Which of T1..T8 the three above are.
        j.field("core_sensor", normal.and_then(|n| n.virtual_sensors.core))?;
        j.field("surface_sensor", normal.map(|n| n.virtual_sensors.surface))?;
        j.field("ambient_sensor", normal.map(|n| n.virtual_sensors.ambient))?;
        // The tip's fast reading; only sent while the probe is being handled.
        j.field("instant_read_age_s", age(e.instant_read.map(|(_, at)| at)))?;
        j.field("instant_read_c", e.instant_read.map(|(t, _)| celsius(t)))?;
        j.field("battery_low", p.battery_low)?;
        j.field("overheating", p.overheating_mask != 0)?;
        // Last advert from the probe itself, and last copy from a MeatNet
        // node (that RSSI is the node's).
        j.field("direct_age_s", e.direct.map(heard_age))?;
        j.field("direct_rssi_dbm", e.direct.map(|h| h.rssi))?;
        j.field("relayed_age_s", e.relayed.map(|(h, _)| heard_age(h)))?;
        j.field("relayed_rssi_dbm", e.relayed.map(|(h, _)| h.rssi))?;
        j.field("relayed_hops", e.relayed.map(|(_, hops)| hops))?;
        j.field("reports", e.reports)
    })?;
    o.objects("gauges", c.gauges.iter(), |j, e| {
        let g = &e.gauge;
        let mut serial: String<10> = String::new();
        let _ = write!(serial, "{}", g.serial);
        j.field("serial", serial.as_str())?;
        j.field("id", g.id)?;
        j.field("age_s", heard_age(e.heard))?;
        j.field("rssi_dbm", e.heard.rssi)?;
        // null: no sensor connected.
        j.field("temp_c", g.temperature.map(celsius))?;
        j.field("overheating", g.overheating)?;
        j.field("battery_low", g.battery_low)?;
        j.field("battery_pct", g.battery_percent)?;
        j.object("high_alarm", |k| alarm_json(k, &g.high_alarm))?;
        j.object("low_alarm", |k| alarm_json(k, &g.low_alarm))?;
        j.field("reports", e.reports)
    })?;
    o.objects("nodes", c.nodes.iter(), |j, e| {
        let mut serial: String<10> = String::new();
        let _ = write!(serial, "{}", e.serial);
        j.field("kind", e.kind.name())?;
        j.field("serial", serial.as_str())?;
        j.field("age_s", heard_age(e.heard))?;
        j.field("rssi_dbm", e.heard.rssi)?;
        j.field("reports", e.reports)
    })?;
    o.field("decode_errors", c.decode_errors)
}

fn alarm_json(j: &mut Object<'_, Body>, a: &Alarm) -> core::fmt::Result {
    j.field("set", a.set)?;
    j.field("tripped", a.tripped)?;
    j.field("alarming", a.alarming)?;
    j.field("set_point_c", celsius(a.set_point))
}
