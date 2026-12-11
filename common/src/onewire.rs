//! 1-Wire protocol and the DS18B20 temperature probe, on top of a bit-level
//! [`Bus`] that the firmware implements with a GPIO. See DESIGN.md, "Probes".

/// A device's 64-bit ROM code: family code, 48-bit serial, CRC (as on the wire).
pub type Rom = [u8; 8];

/// DS18B20 family code.
pub const FAMILY_DS18B20: u8 = 0x28;

const SEARCH_ROM: u8 = 0xF0;
const MATCH_ROM: u8 = 0x55;
const SKIP_ROM: u8 = 0xCC;
const CONVERT_T: u8 = 0x44;
const READ_SCRATCHPAD: u8 = 0xBE;

/// Worst-case conversion time at 12-bit resolution.
pub const CONVERT_MS: u64 = 750;

/// The timing-critical part: reset/presence and single time slots.
pub trait Bus {
    type Error;
    /// Reset pulse; `true` if any device answered with a presence pulse.
    fn reset(&mut self) -> Result<bool, Self::Error>;
    fn write_bit(&mut self, bit: bool) -> Result<(), Self::Error>;
    fn read_bit(&mut self) -> Result<bool, Self::Error>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error<E> {
    Bus(E),
    /// No presence pulse: nothing connected (or the data line is broken).
    NoDevice,
    /// A ROM code or scratchpad failed its CRC (noise, bad contact, long cable).
    Crc,
    /// The device answered with all ones: it went away mid-transaction.
    NoResponse,
    /// 85.0 °C, the power-on value: the probe lost power and did not convert.
    PowerOnValue,
}

impl<E> From<E> for Error<E> {
    fn from(e: E) -> Self {
        Error::Bus(e)
    }
}

/// Dallas/Maxim CRC-8 (polynomial x^8+x^5+x^4+1, reflected, init 0).
pub fn crc8(data: &[u8]) -> u8 {
    let mut crc = 0u8;
    for &b in data {
        let mut b = b;
        for _ in 0..8 {
            let mix = (crc ^ b) & 1;
            crc >>= 1;
            if mix != 0 {
                crc ^= 0x8C;
            }
            b >>= 1;
        }
    }
    crc
}

pub fn write_byte<B: Bus>(bus: &mut B, byte: u8) -> Result<(), B::Error> {
    for i in 0..8 {
        bus.write_bit(byte & (1 << i) != 0)?;
    }
    Ok(())
}

pub fn read_byte<B: Bus>(bus: &mut B) -> Result<u8, B::Error> {
    let mut b = 0;
    for i in 0..8 {
        if bus.read_bit()? {
            b |= 1 << i;
        }
    }
    Ok(b)
}

fn reset<B: Bus>(bus: &mut B) -> Result<(), Error<B::Error>> {
    if bus.reset()? { Ok(()) } else { Err(Error::NoDevice) }
}

/// Find the ROM codes of all devices on the bus (the standard search
/// algorithm, Maxim AN187), up to `N`. Devices beyond `N` are not reported.
pub fn search<B: Bus, const N: usize>(bus: &mut B, out: &mut heapless::Vec<Rom, N>) -> Result<(), Error<B::Error>> {
    out.clear();
    let mut rom: Rom = [0; 8];
    // Bit position (1-based) of the last 0-branch taken at a discrepancy.
    let mut last_discrepancy = 0usize;
    loop {
        if !bus.reset()? {
            return if out.is_empty() { Err(Error::NoDevice) } else { Ok(()) };
        }
        write_byte(bus, SEARCH_ROM)?;
        let mut last_zero = 0usize;
        for pos in 1..=64usize {
            let (byte, mask) = ((pos - 1) / 8, 1u8 << ((pos - 1) % 8));
            let bit = bus.read_bit()?;
            let complement = bus.read_bit()?;
            let dir = match (bit, complement) {
                (true, true) => return Err(Error::NoResponse), // nobody left on the bus
                (b, c) if b != c => b,                         // all remaining devices agree
                _ => {
                    // Discrepancy: devices differ here.
                    let dir = if pos < last_discrepancy {
                        rom[byte] & mask != 0
                    } else {
                        pos == last_discrepancy
                    };
                    if !dir {
                        last_zero = pos;
                    }
                    dir
                }
            };
            if dir {
                rom[byte] |= mask;
            } else {
                rom[byte] &= !mask;
            }
            bus.write_bit(dir)?;
        }
        if crc8(&rom[..7]) != rom[7] {
            return Err(Error::Crc);
        }
        if out.push(rom).is_err() {
            return Ok(());
        }
        last_discrepancy = last_zero;
        if last_discrepancy == 0 {
            return Ok(());
        }
    }
}

/// Start a temperature conversion on every DS18B20 on the bus at once. Read
/// the results with [`read_temp`] after [`CONVERT_MS`].
pub fn convert_all<B: Bus>(bus: &mut B) -> Result<(), Error<B::Error>> {
    reset(bus)?;
    write_byte(bus, SKIP_ROM)?;
    write_byte(bus, CONVERT_T)?;
    Ok(())
}

/// Read one probe's last conversion, in centi-°C.
pub fn read_temp<B: Bus>(bus: &mut B, rom: &Rom) -> Result<i16, Error<B::Error>> {
    reset(bus)?;
    write_byte(bus, MATCH_ROM)?;
    for &b in rom {
        write_byte(bus, b)?;
    }
    write_byte(bus, READ_SCRATCHPAD)?;
    let mut s = [0u8; 9];
    for b in &mut s {
        *b = read_byte(bus)?;
    }
    if s.iter().all(|&b| b == 0xFF) {
        return Err(Error::NoResponse);
    }
    if crc8(&s[..8]) != s[8] {
        return Err(Error::Crc);
    }
    let raw = i16::from_le_bytes([s[0], s[1]]);
    if raw == 0x0550 {
        return Err(Error::PowerOnValue);
    }
    Ok(raw_to_centi(raw))
}

/// DS18B20 raw value (1/16 °C) to centi-°C, rounded to nearest.
pub fn raw_to_centi(raw: i16) -> i16 {
    let x = raw as i32 * 100;
    let r = if x >= 0 { (x + 8) / 16 } else { (x - 8) / 16 };
    r as i16
}

/// Display form of a ROM code: "28-0a1b2c3d4e5f" (family, serial MSB first),
/// as Linux and most tools print it.
pub struct RomName<'a>(pub &'a Rom);

impl core::fmt::Display for RomName<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{:02x}-", self.0[0])?;
        for b in self.0[1..7].iter().rev() {
            write!(f, "{b:02x}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
pub mod sim {
    //! A bit-level simulation of DS18B20s on one wire (wired-AND), for tests.
    use super::*;

    pub struct Probe {
        pub rom: Rom,
        /// What the next conversion reads, raw 1/16 °C.
        pub raw: i16,
        scratch: [u8; 9],
        selected: bool,
    }

    impl Probe {
        pub fn new(serial: u64, raw: i16) -> Self {
            let mut rom = [0u8; 8];
            rom[0] = FAMILY_DS18B20;
            rom[1..7].copy_from_slice(&serial.to_le_bytes()[..6]);
            rom[7] = crc8(&rom[..7]);
            let mut p = Probe { rom, raw: 0x0550, scratch: [0; 9], selected: false };
            p.set_scratch(0x0550); // power-on value until the first conversion
            p.raw = raw;
            p
        }
        fn set_scratch(&mut self, raw: i16) {
            self.scratch = [0, 0, 0x4B, 0x46, 0x7F, 0xFF, 0x0C, 0x10, 0];
            self.scratch[..2].copy_from_slice(&raw.to_le_bytes());
            self.scratch[8] = crc8(&self.scratch[..8]);
        }
    }

    enum Stage {
        Idle,
        RomCmd { byte: u8, n: u8 },
        Search { pos: u8, phase: u8 },
        Match { bits: u8, rom: Rom },
        FnCmd { byte: u8, n: u8 },
        ReadOut { bit: usize },
    }

    pub struct SimBus {
        pub probes: heapless::Vec<Probe, 8>,
        stage: Stage,
        /// Flip this bit (0-based) of every read slot, once, to test CRCs.
        pub corrupt_read: Option<usize>,
        reads: usize,
    }

    impl SimBus {
        pub fn new(probes: impl IntoIterator<Item = Probe>) -> Self {
            SimBus { probes: probes.into_iter().collect(), stage: Stage::Idle, corrupt_read: None, reads: 0 }
        }

        fn selected(&self) -> impl Iterator<Item = &Probe> {
            self.probes.iter().filter(|p| p.selected)
        }

        fn after_rom_cmd(&mut self, cmd: u8) {
            self.stage = match cmd {
                SEARCH_ROM => Stage::Search { pos: 0, phase: 0 },
                SKIP_ROM => Stage::FnCmd { byte: 0, n: 0 },
                MATCH_ROM => Stage::Match { bits: 0, rom: [0; 8] },
                _ => Stage::Idle,
            }
        }

        fn after_fn_cmd(&mut self, cmd: u8) {
            self.stage = match cmd {
                CONVERT_T => {
                    for p in self.probes.iter_mut().filter(|p| p.selected) {
                        let raw = p.raw;
                        p.set_scratch(raw);
                    }
                    Stage::Idle
                }
                READ_SCRATCHPAD => Stage::ReadOut { bit: 0 },
                _ => Stage::Idle,
            }
        }
    }

    impl Bus for SimBus {
        type Error = core::convert::Infallible;

        fn reset(&mut self) -> Result<bool, Self::Error> {
            for p in &mut self.probes {
                p.selected = true;
            }
            self.stage = Stage::RomCmd { byte: 0, n: 0 };
            Ok(!self.probes.is_empty())
        }

        fn write_bit(&mut self, bit: bool) -> Result<(), Self::Error> {
            match &mut self.stage {
                Stage::RomCmd { byte, n } | Stage::FnCmd { byte, n } => {
                    *byte |= (bit as u8) << *n;
                    *n += 1;
                    if *n == 8 {
                        let cmd = *byte;
                        if matches!(self.stage, Stage::RomCmd { .. }) {
                            self.after_rom_cmd(cmd);
                        } else {
                            self.after_fn_cmd(cmd);
                        }
                    }
                }
                Stage::Search { pos, phase } => {
                    assert_eq!(*phase, 2, "search: write before the two reads");
                    let i = *pos as usize;
                    for p in self.probes.iter_mut().filter(|p| p.selected) {
                        if (p.rom[i / 8] >> (i % 8)) & 1 != bit as u8 {
                            p.selected = false;
                        }
                    }
                    *pos += 1;
                    *phase = 0;
                    if *pos == 64 {
                        self.stage = Stage::Idle;
                    }
                }
                Stage::Match { bits, rom } => {
                    let i = *bits as usize;
                    rom[i / 8] |= (bit as u8) << (i % 8);
                    *bits += 1;
                    if *bits == 64 {
                        let want = *rom;
                        for p in &mut self.probes {
                            p.selected = p.rom == want;
                        }
                        self.stage = Stage::FnCmd { byte: 0, n: 0 };
                    }
                }
                _ => {}
            }
            Ok(())
        }

        fn read_bit(&mut self) -> Result<bool, Self::Error> {
            // Wired-AND: the line reads 0 if any selected device pulls it low.
            let v = match &mut self.stage {
                Stage::Search { pos, phase } => {
                    let i = *pos as usize;
                    let want_complement = *phase == 1;
                    *phase += 1;
                    let mut ps = self.probes.iter().filter(|p| p.selected);
                    ps.all(|p| ((p.rom[i / 8] >> (i % 8)) & 1 == 1) != want_complement)
                }
                Stage::ReadOut { bit } => {
                    let i = *bit;
                    *bit += 1;
                    self.selected().all(|p| i >= 72 || (p.scratch[i / 8] >> (i % 8)) & 1 == 1)
                }
                _ => true, // idle line, or "conversion done"
            };
            let n = self.reads;
            self.reads += 1;
            Ok(if self.corrupt_read == Some(n) { !v } else { v })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::sim::{Probe, SimBus};
    use super::*;

    #[test]
    fn crc_maxim_example() {
        // Maxim application note 27: ROM 02 1C B8 01 00 00 00 has CRC A2.
        assert_eq!(crc8(&[0x02, 0x1C, 0xB8, 0x01, 0x00, 0x00, 0x00]), 0xA2);
    }

    #[test]
    fn converts_raw_values() {
        // From the DS18B20 datasheet table.
        assert_eq!(raw_to_centi(0x07D0), 12500);
        assert_eq!(raw_to_centi(0x0191), 2506); // 25.0625
        assert_eq!(raw_to_centi(0x0008), 50);
        assert_eq!(raw_to_centi(0x0000), 0);
        assert_eq!(raw_to_centi(-8), -50); // 0xFFF8
        assert_eq!(raw_to_centi(-0x0192), -2513); // -25.125 -> -25.13
        assert_eq!(raw_to_centi(-0x0370), -5500);
        assert_eq!(raw_to_centi(-1), -6); // -0.0625
    }

    #[test]
    fn finds_all_probes() {
        let serials = [0x0000_0000_0001, 0x8000_0000_0000, 0x1234_5678_9abc, 0x1234_5678_9abd, 0xffff_ffff_fffe];
        let mut bus = SimBus::new(serials.iter().map(|&s| Probe::new(s, 0)));
        let mut found = heapless::Vec::<Rom, 8>::new();
        search(&mut bus, &mut found).unwrap();
        let mut want: heapless::Vec<Rom, 8> = bus.probes.iter().map(|p| p.rom).collect();
        found.sort();
        want.sort();
        assert_eq!(found, want);

        // Capacity limit: stops at N without error.
        let mut two = heapless::Vec::<Rom, 2>::new();
        search(&mut bus, &mut two).unwrap();
        assert_eq!(two.len(), 2);

        let mut empty = SimBus::new([]);
        assert_eq!(search(&mut empty, &mut found), Err(Error::NoDevice));
    }

    #[test]
    fn reads_each_probe() {
        let mut bus = SimBus::new([Probe::new(7, -0x0120), Probe::new(9, 0x0191)]);
        let roms = [bus.probes[0].rom, bus.probes[1].rom];
        // Before any conversion: the power-on value.
        assert_eq!(read_temp(&mut bus, &roms[0]), Err(Error::PowerOnValue));
        convert_all(&mut bus).unwrap();
        assert_eq!(read_temp(&mut bus, &roms[0]), Ok(-1800));
        assert_eq!(read_temp(&mut bus, &roms[1]), Ok(2506));
        // A probe that isn't there: nobody drives the line.
        let mut gone = roms[0];
        gone[1] ^= 1;
        assert_eq!(read_temp(&mut bus, &gone), Err(Error::NoResponse));
    }

    #[test]
    fn detects_corruption() {
        let mut bus = SimBus::new([Probe::new(7, 100), Probe::new(9, 200)]);
        let rom = bus.probes[0].rom;
        convert_all(&mut bus).unwrap();
        bus.corrupt_read = Some(5); // one bit of the scratchpad
        assert_eq!(read_temp(&mut bus, &rom), Err(Error::Crc));

        let mut bus = SimBus::new([Probe::new(7, 100)]);
        bus.corrupt_read = Some(20); // a ROM bit during search
        let mut found = heapless::Vec::<Rom, 4>::new();
        assert!(matches!(search(&mut bus, &mut found), Err(Error::Crc | Error::NoResponse)));
    }

    #[test]
    fn rom_name() {
        let p = Probe::new(0x0a1b_2c3d_4e5f, 0);
        extern crate std;
        assert_eq!(std::format!("{}", RomName(&p.rom)), "28-0a1b2c3d4e5f");
    }
}
