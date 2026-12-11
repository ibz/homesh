//! Bosch BME280 (temperature, humidity, pressure) and BMP280 (temperature,
//! pressure) over I2C. Cheap "GY-BME/PMP280" boards carry either chip; [`detect`]
//! tells them apart by the chip id.
//!
//! Like [`crate::sht4x`], measuring is split so async callers can wait without
//! blocking: [`Bmx280::start`] (one forced measurement), wait [`MEASURE_MS`],
//! then [`Bmx280::read`]. In forced mode the chip sleeps between measurements,
//! so it barely heats itself.
//!
//! Compensation uses Bosch's integer formulas (datasheet section 4.2.3/8.2).

use embedded_hal::i2c::I2c;

/// SDO low (most GY boards), SDO high.
pub const ADDRS: [u8; 2] = [0x76, 0x77];
/// Worst case for the oversampling below (datasheet 9.1: 1.25 + 2.3·2 +
/// 2.3·4 + 0.575 + 2.3·1 + 0.575 = 18.5 ms), with margin.
pub const MEASURE_MS: u64 = 25;

const REG_CALIB_TP: u8 = 0x88; // 0x88..0xA1: T1..P9, reserved, H1
const REG_ID: u8 = 0xD0;
const REG_CALIB_H: u8 = 0xE1; // 0xE1..0xE7: H2..H6
const REG_CTRL_HUM: u8 = 0xF2;
const REG_STATUS: u8 = 0xF3;
const REG_CTRL_MEAS: u8 = 0xF4;
const REG_DATA: u8 = 0xF7; // press[3], temp[3], hum[2]

const ID_BMP280: u8 = 0x58;
/// Early-sample BMP280s, still on some cheap boards.
const ID_BMP280_SAMPLES: [u8; 2] = [0x56, 0x57];
const ID_BME280: u8 = 0x60;

/// Humidity oversampling ×1.
const CTRL_HUM: u8 = 0b001;
/// Temperature ×2, pressure ×4, forced mode.
const CTRL_MEAS: u8 = (0b010 << 5) | (0b011 << 2) | 0b01;
const STATUS_MEASURING: u8 = 1 << 3;
/// Raw value of a measurement that was skipped (or never ran).
const ADC_SKIPPED_20: i32 = 0x80000;
const ADC_SKIPPED_16: i32 = 0x8000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Chip {
    Bmp280,
    Bme280,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Measurement {
    /// Centi-°C.
    pub temp: i16,
    /// Centi-%RH, 0..=10000; `None` on a BMP280.
    pub hum: Option<u16>,
    /// Pascal (= centi-hPa).
    pub press: u32,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error<E> {
    I2c(E),
    /// No BMP280/BME280 at either address.
    NotFound,
    /// Still measuring, or the chip returned the "skipped" value (it was reset).
    NotReady,
}

/// Factory calibration, read once from the chip.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Calib {
    pub t1: u16,
    pub t2: i16,
    pub t3: i16,
    pub p1: u16,
    pub p2: i16,
    pub p3: i16,
    pub p4: i16,
    pub p5: i16,
    pub p6: i16,
    pub p7: i16,
    pub p8: i16,
    pub p9: i16,
    pub h1: u8,
    pub h2: i16,
    pub h3: u8,
    pub h4: i16,
    pub h5: i16,
    pub h6: i8,
}

impl Calib {
    /// From registers 0x88..0xA1 and (BME280 only) 0xE1..0xE7.
    pub fn parse(tp: &[u8; 26], h: Option<&[u8; 7]>) -> Self {
        let u = |i: usize| u16::from_le_bytes([tp[i], tp[i + 1]]);
        let s = |i: usize| u(i) as i16;
        let mut c = Calib {
            t1: u(0),
            t2: s(2),
            t3: s(4),
            p1: u(6),
            p2: s(8),
            p3: s(10),
            p4: s(12),
            p5: s(14),
            p6: s(16),
            p7: s(18),
            p8: s(20),
            p9: s(22),
            ..Default::default()
        };
        if let Some(h) = h {
            c.h1 = tp[25];
            c.h2 = i16::from_le_bytes([h[0], h[1]]);
            c.h3 = h[2];
            // Two 12-bit signed values sharing the nibbles of 0xE5.
            c.h4 = ((h[3] as i8 as i16) << 4) | (h[4] & 0x0F) as i16;
            c.h5 = ((h[5] as i8 as i16) << 4) | (h[4] >> 4) as i16;
            c.h6 = h[6] as i8;
        }
        c
    }

    /// Returns centi-°C and `t_fine` (input to the other two).
    pub fn temp(&self, adc: i32) -> (i16, i32) {
        let (adc, t1) = (adc as i64, self.t1 as i64);
        let var1 = (((adc >> 3) - (t1 << 1)) * self.t2 as i64) >> 11;
        let d = (adc >> 4) - t1;
        let var2 = (((d * d) >> 12) * self.t3 as i64) >> 14;
        let t_fine = var1 + var2;
        let t = (t_fine * 5 + 128) >> 8;
        (t.clamp(i16::MIN as i64 + 1, i16::MAX as i64) as i16, t_fine as i32)
    }

    /// Pascal, rounded; `None` if the calibration is unusable.
    pub fn press(&self, adc: i32, t_fine: i32) -> Option<u32> {
        let mut var1 = t_fine as i64 - 128_000;
        let mut var2 = var1 * var1 * self.p6 as i64;
        var2 += (var1 * self.p5 as i64) << 17;
        var2 += (self.p4 as i64) << 35;
        var1 = ((var1 * var1 * self.p3 as i64) >> 8) + ((var1 * self.p2 as i64) << 12);
        var1 = (((1i64 << 47) + var1) * self.p1 as i64) >> 33;
        if var1 == 0 {
            return None;
        }
        let mut p = 1_048_576 - adc as i64;
        p = (((p << 31) - var2) * 3125) / var1;
        let var1 = (self.p9 as i64 * (p >> 13) * (p >> 13)) >> 25;
        let var2 = (self.p8 as i64 * p) >> 19;
        p = ((p + var1 + var2) >> 8) + ((self.p7 as i64) << 4); // Q24.8 Pa
        u32::try_from((p + 128) >> 8).ok()
    }

    /// Centi-%RH, 0..=10000.
    pub fn hum(&self, adc: i32, t_fine: i32) -> u16 {
        let adc = adc as i64;
        let v = t_fine as i64 - 76_800;
        let a = ((adc << 14) - ((self.h4 as i64) << 20) - (self.h5 as i64 * v) + 16_384) >> 15;
        let b = (((((v * self.h6 as i64) >> 10) * (((v * self.h3 as i64) >> 11) + 32_768)) >> 10) + 2_097_152)
            * self.h2 as i64
            + 8192;
        let mut v = a * (b >> 14);
        v -= ((((v >> 15) * (v >> 15)) >> 7) * self.h1 as i64) >> 4;
        let q22_10 = v.clamp(0, 419_430_400) >> 12; // %RH × 1024
        ((q22_10 * 100 + 512) >> 10) as u16
    }
}

/// A detected chip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bmx280 {
    pub addr: u8,
    pub chip: Chip,
    pub calib: Calib,
}

fn read_reg<I: I2c>(i2c: &mut I, addr: u8, reg: u8, buf: &mut [u8]) -> Result<(), Error<I::Error>> {
    i2c.write_read(addr, &[reg], buf).map_err(Error::I2c)
}

/// The chip ID at `addr` (register 0xD0), if something answers there.
pub fn chip_id<I: I2c>(i2c: &mut I, addr: u8) -> Option<u8> {
    let mut id = [0u8];
    read_reg(i2c, addr, REG_ID, &mut id).ok().map(|_| id[0])
}

/// What a chip ID at 0x76/0x77 (register 0xD0) means, for the log.
pub fn chip_name(id: u8) -> &'static str {
    match id {
        ID_BME280 => "BME280",
        ID_BMP280 => "BMP280",
        id if ID_BMP280_SAMPLES.contains(&id) => "BMP280 (early sample)",
        0x55 => "BMP180 or BMP085 (older, not supported)",
        0x61 => "BME680 or BME688 (not supported)",
        _ => "unknown chip (not a BMP280/BME280)",
    }
}

/// Look for a BMP280/BME280 at 0x76, then 0x77, and read its calibration.
pub fn detect<I: I2c>(i2c: &mut I) -> Result<Bmx280, Error<I::Error>> {
    for addr in ADDRS {
        let mut id = [0u8];
        if read_reg(i2c, addr, REG_ID, &mut id).is_err() {
            continue; // nothing there (NACK)
        }
        let chip = match id[0] {
            ID_BME280 => Chip::Bme280,
            ID_BMP280 => Chip::Bmp280,
            id if ID_BMP280_SAMPLES.contains(&id) => Chip::Bmp280,
            _ => continue,
        };
        let mut tp = [0u8; 26];
        read_reg(i2c, addr, REG_CALIB_TP, &mut tp)?;
        let mut h = [0u8; 7];
        if chip == Chip::Bme280 {
            read_reg(i2c, addr, REG_CALIB_H, &mut h)?;
        }
        let calib = Calib::parse(&tp, (chip == Chip::Bme280).then_some(&h));
        return Ok(Bmx280 { addr, chip, calib });
    }
    Err(Error::NotFound)
}

impl Bmx280 {
    pub fn has_humidity(&self) -> bool {
        self.chip == Chip::Bme280
    }

    /// Start one forced measurement.
    pub fn start<I: I2c>(&self, i2c: &mut I) -> Result<(), Error<I::Error>> {
        if self.has_humidity() {
            // Takes effect with the following write to ctrl_meas.
            i2c.write(self.addr, &[REG_CTRL_HUM, CTRL_HUM]).map_err(Error::I2c)?;
        }
        i2c.write(self.addr, &[REG_CTRL_MEAS, CTRL_MEAS]).map_err(Error::I2c)
    }

    pub fn read<I: I2c>(&self, i2c: &mut I) -> Result<Measurement, Error<I::Error>> {
        let mut status = [0u8];
        read_reg(i2c, self.addr, REG_STATUS, &mut status)?;
        if status[0] & STATUS_MEASURING != 0 {
            return Err(Error::NotReady);
        }
        let mut b = [0u8; 8];
        let n = if self.has_humidity() { 8 } else { 6 };
        read_reg(i2c, self.addr, REG_DATA, &mut b[..n])?;
        self.parse(&b).ok_or(Error::NotReady)
    }

    /// Parse the data registers 0xF7..0xFE (the last two only on a BME280).
    pub fn parse(&self, b: &[u8; 8]) -> Option<Measurement> {
        let adc20 = |i: usize| ((b[i] as i32) << 12) | ((b[i + 1] as i32) << 4) | (b[i + 2] as i32 >> 4);
        let (adc_p, adc_t) = (adc20(0), adc20(3));
        if adc_t == ADC_SKIPPED_20 || adc_p == ADC_SKIPPED_20 {
            return None;
        }
        let (temp, t_fine) = self.calib.temp(adc_t);
        let press = self.calib.press(adc_p, t_fine)?;
        let hum = match self.chip {
            Chip::Bme280 => {
                let adc_h = u16::from_be_bytes([b[6], b[7]]) as i32;
                if adc_h == ADC_SKIPPED_16 {
                    return None;
                }
                Some(self.calib.hum(adc_h, t_fine))
            }
            Chip::Bmp280 => None,
        };
        Some(Measurement { temp, hum, press })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The worked example in the BMP280 datasheet (section 8.2).
    fn datasheet() -> Calib {
        Calib {
            t1: 27504,
            t2: 26435,
            t3: -1000,
            p1: 36477,
            p2: -10685,
            p3: 3024,
            p4: 2855,
            p5: 140,
            p6: -7,
            p7: 15500,
            p8: -14600,
            p9: 6000,
            ..Default::default()
        }
    }

    #[test]
    fn datasheet_example() {
        let c = datasheet();
        let (t, t_fine) = c.temp(519_888);
        assert_eq!(t, 2508);
        assert_eq!(t_fine, 128_422);
        // Datasheet: 100653.27 Pa (64-bit integer result 25767236 / 256).
        assert_eq!(c.press(415_148, t_fine), Some(100_653));
    }

    /// Bosch's floating-point humidity formula, as a reference.
    fn hum_float(c: &Calib, adc: i32, t_fine: i32) -> f64 {
        let v = t_fine as f64 - 76_800.0;
        let mut h = (adc as f64 - (c.h4 as f64 * 64.0 + c.h5 as f64 / 16_384.0 * v))
            * (c.h2 as f64 / 65_536.0 * (1.0 + c.h6 as f64 / 67_108_864.0 * v * (1.0 + c.h3 as f64 / 67_108_864.0 * v)));
        h *= 1.0 - c.h1 as f64 * h / 524_288.0;
        h.clamp(0.0, 100.0)
    }

    #[test]
    fn humidity_matches_float_formula() {
        // The datasheet's T/P calibration plus typical BME280 humidity values.
        let tp = [
            0x70, 0x6b, 0x43, 0x67, 0x18, 0xfc, 0x7d, 0x8e, 0x43, 0xd6, 0xd0, 0x0b, 0x27, 0x0b, 0x8c, 0x00, 0xf9, 0xff,
            0x8c, 0x3c, 0xf8, 0xc6, 0x70, 0x17, 0x00, 0x4b,
        ];
        let h = [0x6a, 0x01, 0x00, 0x13, 0x2d, 0x03, 0x1e];
        let c = Calib::parse(&tp, Some(&h));
        assert_eq!((c.t1, c.t2, c.p1, c.p9), (27504, 26435, 36477, 6000));
        assert_eq!((c.h1, c.h2, c.h3, c.h4, c.h5, c.h6), (75, 362, 0, 317, 50, 30));
        for t_fine in [60_000, 128_422, 180_000] {
            for adc in [20_000, 26_000, 30_000, 34_000] {
                let want = hum_float(&c, adc, t_fine) * 100.0;
                let got = c.hum(adc, t_fine) as f64;
                assert!((got - want).abs() < 2.0, "adc {adc} t_fine {t_fine}: {got} vs {want}");
            }
        }
        assert_eq!(c.hum(0, 128_422), 0, "clamped low");
        assert_eq!(c.hum(65_535, 128_422), 10_000, "clamped high");
    }

    #[test]
    fn parse_registers() {
        let bmp = Bmx280 { addr: 0x76, chip: Chip::Bmp280, calib: datasheet() };
        // adc_P 415148 = 0x655AC, adc_T 519888 = 0x7EED0 (20 bits, left-aligned).
        let regs = [0x65, 0x5A, 0xC0, 0x7E, 0xED, 0x00, 0, 0];
        assert_eq!(bmp.parse(&regs), Some(Measurement { temp: 2508, hum: None, press: 100_653 }));
        let skipped = [0x80, 0x00, 0x00, 0x80, 0x00, 0x00, 0, 0];
        assert_eq!(bmp.parse(&skipped), None, "reset value");

        let bme = Bmx280 { chip: Chip::Bme280, ..bmp };
        assert_eq!(bme.parse(&[0x65, 0x5A, 0xC0, 0x7E, 0xED, 0x00, 0x80, 0x00]), None, "humidity skipped");
        assert!(bme.parse(&[0x65, 0x5A, 0xC0, 0x7E, 0xED, 0x00, 0x60, 0x00]).unwrap().hum.is_some());
    }
}
