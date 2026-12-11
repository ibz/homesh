//! Sensirion SHT4x (SHT40/41/45) temperature & humidity sensor over I2C.
//!
//! Measuring is split in two so async callers can wait without blocking:
//! [`start`], wait [`MEASURE_MS`], then [`read`].

use embedded_hal::i2c::I2c;

use crate::crc::crc8;

/// Default I2C address (SHT4x-A variants).
pub const ADDR: u8 = 0x44;
/// Max duration of a high-repeatability measurement (datasheet: 8.3 ms).
pub const MEASURE_MS: u64 = 10;
const CMD_MEASURE_HIGH: u8 = 0xFD;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Measurement {
    /// Centi-°C.
    pub temp: i16,
    /// Centi-%RH, clamped to 0..=10000.
    pub hum: u16,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error<E> {
    I2c(E),
    Crc,
}

pub fn start<I: I2c>(i2c: &mut I, addr: u8) -> Result<(), Error<I::Error>> {
    i2c.write(addr, &[CMD_MEASURE_HIGH]).map_err(Error::I2c)
}

pub fn read<I: I2c>(i2c: &mut I, addr: u8) -> Result<Measurement, Error<I::Error>> {
    let mut b = [0u8; 6];
    i2c.read(addr, &mut b).map_err(Error::I2c)?;
    parse(&b).ok_or(Error::Crc)
}

/// Parse the 6-byte response: T msb, T lsb, T crc, RH msb, RH lsb, RH crc.
pub fn parse(b: &[u8; 6]) -> Option<Measurement> {
    if crc8(&b[0..2]) != b[2] || crc8(&b[3..5]) != b[5] {
        return None;
    }
    let t_raw = u16::from_be_bytes([b[0], b[1]]) as i32;
    let rh_raw = u16::from_be_bytes([b[3], b[4]]) as i32;
    // T = -45 + 175 * raw / 65535 ; RH = -6 + 125 * raw / 65535 (rounded, in hundredths)
    let temp = -4500 + (17_500 * t_raw + 32_767) / 65_535;
    let hum = (-600 + (12_500 * rh_raw + 32_767) / 65_535).clamp(0, 10_000);
    Some(Measurement { temp: temp as i16, hum: hum as u16 })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(t: u16, rh: u16) -> [u8; 6] {
        let (t, rh) = (t.to_be_bytes(), rh.to_be_bytes());
        [t[0], t[1], crc8(&t), rh[0], rh[1], crc8(&rh)]
    }

    #[test]
    fn conversions() {
        assert_eq!(parse(&frame(0x6666, 0x8000)), Some(Measurement { temp: 2500, hum: 5650 }));
        assert_eq!(parse(&frame(0, 0)), Some(Measurement { temp: -4500, hum: 0 }));
        assert_eq!(parse(&frame(0xFFFF, 0xFFFF)), Some(Measurement { temp: 13000, hum: 10000 }));
    }

    #[test]
    fn bad_crc() {
        let mut f = frame(0x6666, 0x8000);
        f[2] ^= 1;
        assert_eq!(parse(&f), None);
    }
}
