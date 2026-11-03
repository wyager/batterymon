//! Minimal Modbus RTU framing, as used by Renogy devices over BLE.
//!
//! Request (function 0x03, read holding registers):
//! `[device_id, 0x03, start_hi, start_lo, count_hi, count_lo, crc_lo, crc_hi]`
//!
//! Response: `[device_id, 0x03, byte_count, data..., crc_lo, crc_hi]`, or an
//! exception `[device_id, 0x83, code, crc_lo, crc_hi]`.

/// Renogy devices answer to the broadcast address 255 when used alone.
pub const BROADCAST_ID: u8 = 0xFF;
pub const FN_READ_HOLDING: u8 = 0x03;

/// Modbus CRC-16 (poly 0xA001 reflected, init 0xFFFF). Transmitted low byte first.
pub fn crc16(data: &[u8]) -> u16 {
    let mut crc: u16 = 0xFFFF;
    for &b in data {
        crc ^= u16::from(b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xA001
            } else {
                crc >> 1
            };
        }
    }
    crc
}

/// A read-holding-registers request for `count` registers starting at `start`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadRequest {
    pub device_id: u8,
    pub start: u16,
    pub count: u16,
}

impl ReadRequest {
    pub fn encode(&self) -> [u8; 8] {
        let [sh, sl] = self.start.to_be_bytes();
        let [ch, cl] = self.count.to_be_bytes();
        let mut out = [self.device_id, FN_READ_HOLDING, sh, sl, ch, cl, 0, 0];
        let [crc_lo, crc_hi] = crc16(&out[..6]).to_le_bytes();
        out[6] = crc_lo;
        out[7] = crc_hi;
        out
    }

    /// Length of a successful response frame.
    pub fn expected_response_len(&self) -> usize {
        5 + 2 * usize::from(self.count)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResponseError {
    /// Fewer bytes than a frame needs (so far).
    Incomplete,
    BadCrc,
    /// Function code isn't 0x03 or 0x83.
    UnexpectedFunction(u8),
    /// The device returned a Modbus exception with this code.
    Exception(u8),
    /// Byte count doesn't match the number of registers requested.
    WrongLength {
        expected: usize,
        got: usize,
    },
}

/// A validated read response; `data` holds the big-endian register bytes.
#[derive(Debug)]
pub struct ReadResponse<'a> {
    pub device_id: u8,
    pub data: &'a [u8],
}

impl ReadResponse<'_> {
    pub fn register(&self, index: usize) -> Option<u16> {
        let b = self.data.get(index * 2..index * 2 + 2)?;
        Some(u16::from_be_bytes([b[0], b[1]]))
    }
}

/// Is `frame` a complete response (success or exception)? Used to know when
/// to stop collecting BLE notifications.
pub fn frame_complete(frame: &[u8]) -> bool {
    match frame.get(1) {
        Some(f) if f & 0x80 != 0 => frame.len() >= 5,
        Some(_) => frame
            .get(2)
            .is_some_and(|&n| frame.len() >= 5 + usize::from(n)),
        None => false,
    }
}

pub fn parse_read_response<'a>(
    req: &ReadRequest,
    frame: &'a [u8],
) -> Result<ReadResponse<'a>, ResponseError> {
    if frame.len() < 5 {
        return Err(ResponseError::Incomplete);
    }
    let function = frame[1];
    let total = if function & 0x80 != 0 {
        5
    } else {
        5 + usize::from(frame[2])
    };
    if frame.len() < total {
        return Err(ResponseError::Incomplete);
    }
    let frame = &frame[..total];
    let (body, crc) = frame.split_at(total - 2);
    if crc16(body).to_le_bytes() != [crc[0], crc[1]] {
        return Err(ResponseError::BadCrc);
    }
    match function {
        FN_READ_HOLDING => {}
        f if f == FN_READ_HOLDING | 0x80 => return Err(ResponseError::Exception(frame[2])),
        f => return Err(ResponseError::UnexpectedFunction(f)),
    }
    let data = &body[3..];
    let expected = 2 * usize::from(req.count);
    if data.len() != expected {
        return Err(ResponseError::WrongLength {
            expected,
            got: data.len(),
        });
    }
    Ok(ReadResponse {
        device_id: frame[0],
        data,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_matches_renogy_bt() {
        // From renogy-bt's README: create_read_request 256 => [255, 3, 1, 0, 0, 34, 209, 241]
        let req = ReadRequest {
            device_id: 255,
            start: 256,
            count: 34,
        };
        assert_eq!(req.encode(), [255, 3, 1, 0, 0, 34, 209, 241]);
    }
}
