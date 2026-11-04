//! Victron "Instant Readout" BLE advertisement decoding.
//!
//! Manufacturer data (company 0x02E1) payload layout, per victron-ble:
//! - `[0..2]` prefix. `[0]` is 0x10 ("product advertisement"); `[1]` varies
//!   (the SmartSolar 100/20 sends 0x02).
//! - `[2..4]` model id (LE)
//! - `[4]`    readout/record type (0x01 = solar charger)
//! - `[5..7]` IV / data counter (LE)
//! - `[7]`    first byte of the advertisement key (key check)
//! - `[8..]`  AES-128-CTR ciphertext. Counter block = IV as a 128-bit
//!   little-endian integer, incremented per block.

use aes::{
    Aes128,
    cipher::{BlockEncrypt, KeyInit, generic_array::GenericArray},
};

pub const COMPANY_ID: u16 = 0x02E1;
pub const RECORD_SOLAR_CHARGER: u8 = 0x01;
/// First payload byte of every Instant Readout advert.
const PRODUCT_ADVERTISEMENT: u8 = 0x10;
/// Longest ciphertext a legacy advert can carry.
const MAX_CIPHERTEXT: usize = 31;

#[derive(Clone, Copy)]
pub struct AdvertisementKey(pub [u8; 16]);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeError {
    TooShort,
    BadPrefix(u8),
    KeyMismatch,
    UnsupportedRecord(u8),
}

/// The unencrypted header of an Instant Readout advert.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub model_id: u16,
    pub record_type: u8,
    pub iv: u16,
}

pub fn parse_header(payload: &[u8]) -> Result<Header, DecodeError> {
    if payload.len() < 9 {
        return Err(DecodeError::TooShort);
    }
    if payload[0] != PRODUCT_ADVERTISEMENT {
        return Err(DecodeError::BadPrefix(payload[0]));
    }
    Ok(Header {
        model_id: u16::from_le_bytes([payload[2], payload[3]]),
        record_type: payload[4],
        iv: u16::from_le_bytes([payload[5], payload[6]]),
    })
}

/// Decrypts the record into `out`, returning the plaintext length.
pub fn decrypt(
    key: &AdvertisementKey,
    payload: &[u8],
    out: &mut [u8; MAX_CIPHERTEXT],
) -> Result<(Header, usize), DecodeError> {
    let header = parse_header(payload)?;
    if payload[7] != key.0[0] {
        return Err(DecodeError::KeyMismatch);
    }
    let ct = &payload[8..];
    let len = ct.len().min(MAX_CIPHERTEXT);
    let cipher = Aes128::new(GenericArray::from_slice(&key.0));
    let mut counter = u128::from(header.iv);
    for (i, chunk) in ct[..len].chunks(16).enumerate() {
        let mut block = GenericArray::from(counter.to_le_bytes());
        cipher.encrypt_block(&mut block);
        for (j, b) in chunk.iter().enumerate() {
            out[i * 16 + j] = b ^ block[j];
        }
        counter = counter.wrapping_add(1);
    }
    Ok((header, len))
}

/// Little-endian bit reader (LSB first), matching victron-ble's BitReader.
struct BitReader<'a> {
    data: &'a [u8],
    bit: usize,
}

impl BitReader<'_> {
    fn unsigned(&mut self, bits: usize) -> Option<u32> {
        let mut v = 0u32;
        for i in 0..bits {
            let byte = *self.data.get((self.bit + i) / 8)?;
            v |= u32::from((byte >> ((self.bit + i) % 8)) & 1) << i;
        }
        self.bit += bits;
        Some(v)
    }

    fn signed(&mut self, bits: usize) -> Option<i32> {
        let v = self.unsigned(bits)?;
        let sign = 1u32 << (bits - 1);
        Some(if v & sign != 0 {
            v as i32 - (1i32 << bits)
        } else {
            v as i32
        })
    }
}

/// Solar charger record. Fields are `None` when the device reports "not available".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SolarCharger {
    /// 0 off, 3 bulk, 4 absorption, 5 float, ...
    pub charge_state: Option<u8>,
    pub charger_error: Option<u8>,
    /// Centivolts (0.01 V).
    pub battery_voltage_cv: Option<i16>,
    /// Deciamps (0.1 A).
    pub battery_current_da: Option<i16>,
    /// Watt-hours today.
    pub yield_today_wh: Option<u32>,
    pub pv_power_w: Option<u16>,
    /// Deciamps (0.1 A).
    pub load_current_da: Option<u16>,
}

impl SolarCharger {
    pub fn parse(plain: &[u8]) -> Option<Self> {
        let mut r = BitReader {
            data: plain,
            bit: 0,
        };
        let charge_state = r.unsigned(8)? as u8;
        let charger_error = r.unsigned(8)? as u8;
        let battery_voltage = r.signed(16)? as i16;
        let battery_current = r.signed(16)? as i16;
        let yield_today = r.unsigned(16)? as u16;
        let pv_power = r.unsigned(16)? as u16;
        let load_current = r.unsigned(9)? as u16;
        Some(Self {
            charge_state: (charge_state != 0xFF).then_some(charge_state),
            charger_error: (charger_error != 0xFF).then_some(charger_error),
            battery_voltage_cv: (battery_voltage != 0x7FFF).then_some(battery_voltage),
            battery_current_da: (battery_current != 0x7FFF).then_some(battery_current),
            yield_today_wh: (yield_today != 0xFFFF).then_some(u32::from(yield_today) * 10),
            pv_power_w: (pv_power != 0xFFFF).then_some(pv_power),
            load_current_da: (load_current != 0x1FF).then_some(load_current),
        })
    }
}

pub fn charge_state_name(s: u8) -> &'static str {
    match s {
        0 => "off",
        1 => "low_power",
        2 => "fault",
        3 => "bulk",
        4 => "absorption",
        5 => "float",
        6 => "storage",
        7 => "equalize",
        245 => "starting",
        247 => "auto_equalize",
        252 => "external_control",
        _ => "unknown",
    }
}
