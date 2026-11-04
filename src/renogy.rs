//! Renogy smart LiFePO4 battery registers.
//!
//! Source: "Lithium Iron Battery BMS Modbus Protocol V1.7" (Suzhou RongSi /
//! Renogy, 2020), checked against an RBT12100LFPTMBT. Everything here is
//! read-only: the firmware only ever sends function 0x03. The 5200 block is
//! writable on the battery (limits, shutdown, device id); never write it.

use heapless::String;

pub const FIRST: u16 = 5000;
/// 5000..=5229.
pub const LEN: usize = 230;

/// Register blocks to read each session, as `(start, count)`. Reserved gaps
/// (5053..5099, 5142..5199) read as zero on the TM, so they're skipped.
pub const BLOCKS: [(u16, u16); 3] = [(5000, 53), (5100, 42), (5200, 30)];
/// Registers per request. 20 is known to work over BLE on the TM.
pub const MAX_READ: u16 = 20;

/// The latest value of every register we've read.
pub struct Registers {
    values: [u16; LEN],
    valid: [u32; LEN.div_ceil(32)],
}

impl Registers {
    pub const fn new() -> Self {
        Self {
            values: [0; LEN],
            valid: [0; LEN.div_ceil(32)],
        }
    }

    fn index(addr: u16) -> Option<usize> {
        let i = usize::from(addr.checked_sub(FIRST)?);
        (i < LEN).then_some(i)
    }

    /// Stores a read response (`data` = big-endian register bytes).
    pub fn store(&mut self, start: u16, data: &[u8]) {
        for (k, b) in data.chunks_exact(2).enumerate() {
            let Some(i) = start.checked_add(k as u16).and_then(Self::index) else {
                continue;
            };
            self.values[i] = u16::from_be_bytes([b[0], b[1]]);
            self.valid[i / 32] |= 1 << (i % 32);
        }
    }

    pub fn get(&self, addr: u16) -> Option<u16> {
        let i = Self::index(addr)?;
        (self.valid[i / 32] & (1 << (i % 32)) != 0).then_some(self.values[i])
    }

    pub fn get_i16(&self, addr: u16) -> Option<i16> {
        self.get(addr).map(|v| v as i16)
    }

    /// Two registers, high word first.
    pub fn get_u32(&self, addr: u16) -> Option<u32> {
        Some((u32::from(self.get(addr)?) << 16) | u32::from(self.get(addr + 1)?))
    }

    /// `regs` registers of ASCII, NUL/space-padded. Non-printable bytes
    /// become `?`. `None` if any register is missing.
    pub fn ascii<const N: usize>(&self, addr: u16, regs: u16) -> Option<String<N>> {
        let mut s = String::new();
        for r in addr..addr + regs {
            for c in self.get(r)?.to_be_bytes() {
                if c == 0 {
                    continue;
                }
                let printable = c.is_ascii_graphic() || c == b' ';
                let _ = s.push(if printable { c as char } else { '?' });
            }
        }
        let trimmed = s.trim_end().len();
        s.truncate(trimmed);
        Some(s)
    }

    /// Up to 16 values: a count register followed by the values.
    pub fn counted(&self, count_addr: u16, max: u16) -> Option<impl Iterator<Item = u16> + '_> {
        let n = self.get(count_addr)?.min(max);
        Some((1..=n).filter_map(move |i| self.get(count_addr + i)))
    }
}

impl Default for Registers {
    fn default() -> Self {
        Self::new()
    }
}

// ── Register addresses ──────────────────────────────────────────────────────

pub const CELL_COUNT: u16 = 5000; // then 0.1 V per cell, up to 16
pub const CELL_TEMP_COUNT: u16 = 5017; // then 0.1 °C per sensor, up to 16
pub const BMS_TEMP: u16 = 5035; // 0.1 °C
pub const ENV_TEMP_COUNT: u16 = 5036; // then 0.1 °C, up to 2
pub const HEATER_TEMP_COUNT: u16 = 5039; // then 0.1 °C, up to 2
pub const CURRENT: u16 = 5042; // 0.01 A, signed, + = charging
pub const VOLTAGE: u16 = 5043; // 0.1 V
pub const REMAINING: u16 = 5044; // u32, mAh
pub const CAPACITY: u16 = 5046; // u32, mAh
pub const CYCLES: u16 = 5048;
pub const CHARGE_VOLTAGE_LIMIT: u16 = 5049; // 0.1 V
pub const DISCHARGE_VOLTAGE_LIMIT: u16 = 5050; // 0.1 V
pub const CHARGE_CURRENT_LIMIT: u16 = 5051; // 0.01 A
pub const DISCHARGE_CURRENT_LIMIT: u16 = 5052; // 0.01 A, signed

/// u32 each, 2 bits per cell/sensor: 00 normal, 01 below lower limit,
/// 10 above upper limit, 11 other. The TM reports 0x000000aa for cell
/// voltages (cells 1-4 "above upper limit") while status1 shows no cell
/// over-voltage, so treat these as unverified.
pub const CELL_VOLTAGE_ALARMS: u16 = 5100;
pub const CELL_TEMP_ALARMS: u16 = 5102;
pub const OTHER_ALARMS: u16 = 5104;
pub const STATUS1: u16 = 5106;
pub const STATUS2: u16 = 5107;
pub const STATUS3: u16 = 5108;
pub const CHARGE_DISCHARGE_STATUS: u16 = 5109;

pub const SERIAL: (u16, u16) = (5110, 8);
pub const MANUFACTURE_VERSION: (u16, u16) = (5118, 1);
pub const MAINLINE_VERSION: (u16, u16) = (5119, 2);
pub const PROTOCOL_VERSION: (u16, u16) = (5121, 1);
pub const MODEL: (u16, u16) = (5122, 8);
pub const SOFTWARE_VERSION: (u16, u16) = (5130, 2);
pub const MANUFACTURER: (u16, u16) = (5132, 10);

pub const DEVICE_ID: u16 = 5223;

/// How to scale a configuration register.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unit {
    /// 0.1 V
    DeciVolt,
    /// 0.1 °C, signed
    DeciCelsius,
    /// 0.01 A
    CentiAmp,
    /// Unscaled. Used for the cell voltage limits: the doc says 0.1 V, but
    /// the TM reports 375/350/310/23, which fits neither 0.1 V nor 0.01 V
    /// for all four.
    Raw,
}

/// Protection/warning thresholds (5200..=5221), as `(addr, json name, unit)`.
pub const LIMITS: [(u16, &str, Unit); 22] = [
    (5200, "cell_over_voltage_raw", Unit::Raw),
    (5201, "cell_high_voltage_raw", Unit::Raw),
    (5202, "cell_low_voltage_raw", Unit::Raw),
    (5203, "cell_under_voltage_raw", Unit::Raw),
    (5204, "charge_over_temp_c", Unit::DeciCelsius),
    (5205, "charge_high_temp_c", Unit::DeciCelsius),
    (5206, "charge_low_temp_c", Unit::DeciCelsius),
    (5207, "charge_under_temp_c", Unit::DeciCelsius),
    (5208, "charge_over2_current_a", Unit::CentiAmp),
    (5209, "charge_over1_current_a", Unit::CentiAmp),
    (5210, "charge_high_current_a", Unit::CentiAmp),
    (5211, "module_over_voltage_v", Unit::DeciVolt),
    (5212, "module_high_voltage_v", Unit::DeciVolt),
    (5213, "module_low_voltage_v", Unit::DeciVolt),
    (5214, "module_under_voltage_v", Unit::DeciVolt),
    (5215, "discharge_over_temp_c", Unit::DeciCelsius),
    (5216, "discharge_high_temp_c", Unit::DeciCelsius),
    (5217, "discharge_low_temp_c", Unit::DeciCelsius),
    (5218, "discharge_under_temp_c", Unit::DeciCelsius),
    (5219, "discharge_over2_current_a", Unit::CentiAmp),
    (5220, "discharge_over1_current_a", Unit::CentiAmp),
    (5221, "discharge_high_current_a", Unit::CentiAmp),
];

// ── Status flags ────────────────────────────────────────────────────────────

/// `(bit, name)` for each documented flag of a status register.
pub type Flags = &'static [(u8, &'static str)];

/// 5106. Protections ("trigger") and MOSFET state.
pub const STATUS1_FLAGS: Flags = &[
    (15, "module_under_voltage"),
    (14, "charge_over_temp"),
    (13, "charge_under_temp"),
    (12, "discharge_over_temp"),
    (11, "discharge_under_temp"),
    (10, "discharge_over_current1"),
    (9, "charge_over_current1"),
    (8, "cell_over_voltage"),
    (7, "cell_under_voltage"),
    (6, "module_over_voltage"),
    (5, "discharge_over_current2"),
    (4, "charge_over_current2"),
    (3, "using_battery_module_power"),
    (2, "discharge_mosfet_on"),
    (1, "charge_mosfet_on"),
    (0, "short_circuit"),
];

/// 5107. Warnings.
pub const STATUS2_FLAGS: Flags = &[
    (15, "effective_charge_current"),
    (14, "effective_discharge_current"),
    (13, "heater_on"),
    (11, "fully_charged"),
    (8, "buzzer_on"),
    (7, "discharge_high_temp"),
    (6, "discharge_low_temp"),
    (5, "charge_high_temp"),
    (4, "charge_low_temp"),
    (3, "module_high_voltage"),
    (2, "module_low_voltage"),
    (1, "cell_high_voltage"),
    (0, "cell_low_voltage"),
];

/// 5109.
pub const CHARGE_DISCHARGE_FLAGS: Flags = &[
    (7, "charge_enabled"),
    (6, "discharge_enabled"),
    (5, "charge_immediately"),
    (4, "charge_immediately2"),
    (3, "full_charge_request"),
];

/// Names of the set flags in `word`.
pub fn active(word: u16, flags: Flags) -> impl Iterator<Item = &'static str> {
    flags
        .iter()
        .filter(move |(bit, _)| word & (1 << bit) != 0)
        .map(|&(_, name)| name)
}

/// 5108: bit n set = cell n+1 voltage error. Returns 1-based cell numbers.
pub fn cell_errors(status3: u16) -> impl Iterator<Item = u8> {
    (0..16u8)
        .filter(move |b| status3 & (1 << b) != 0)
        .map(|b| b + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_and_read_back() {
        let mut r = Registers::new();
        r.store(5042, &[0xff, 0x71, 0x00, 0x85, 0x00, 0x01, 0x86, 0x96]);
        assert_eq!(r.get_i16(CURRENT), Some(-143));
        assert_eq!(r.get(VOLTAGE), Some(133));
        assert_eq!(r.get(REMAINING), Some(1));
        assert_eq!(r.get(5046), None);
        assert_eq!(r.get(4999), None);
        assert_eq!(r.get(5230), None);
    }
}
