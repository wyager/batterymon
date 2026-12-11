//! Battery-box firmware pages: Renogy battery + Victron solar charger.
//!
//! GET  /gatt             last Renogy GATT discovery dump
//! GET  /renogy           decoded battery values + every raw Modbus exchange
//! GET  /victron          decoded Victron solar charger values

use core::fmt::Write as _;

use batterymon::{
    capture::{Addr, RENOGY, VICTRON},
    hex::Hex,
    json::Object,
    renogy, victron,
};
use embassy_time::Instant;
use heapless::String;

use super::{Body, age};
use crate::secrets;

pub const FIRMWARE: &str = "battery";
pub const BODY_CAP: usize = 4096;

fn age_s(t: Option<Instant>) -> i64 {
    t.map(|t| (Instant::now() - t).as_secs() as i64)
        .unwrap_or(-1)
}

/// The variant's part of `GET /`.
pub fn summary(out: &mut Body) {
    let _ = writeln!(out, "victron_key {}", secrets::VICTRON_KEY.is_some());
    let _ = writeln!(out, "\n# victron");
    victron_page(out);
    let _ = writeln!(out, "\n# renogy");
    renogy_summary(out);
}

/// Serves the variant's own GET pages. False if `path` isn't one.
pub fn page(path: &str, out: &mut Body) -> bool {
    match path {
        "/gatt" => RENOGY.lock(|r| {
            let _ = out.push_str(&r.borrow().gatt_dump);
        }),
        "/renogy" => renogy_page(out),
        "/victron" => victron_page(out),
        _ => return false,
    }
    true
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

/// Machine-readable state of both devices, for polling. Quantities are in
/// base SI units (V, A, Ah, °C, W, Wh); missing values are `null`.
/// `*.age_s` says how old the reading is (a poller should treat it as
/// stale past a few minutes).
pub fn status_json(o: &mut Object<'_, Body>) -> core::fmt::Result {
    use batterymon::json::Fixed;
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
    Ok(())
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
