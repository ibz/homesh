//! A device's own sensors, shared by the node and the gateway: find them,
//! measure every minute, and append the readings to the flash log.
//!
//! Wiring (ESP32-C3 SuperMini): SHT41 and/or BME280/BMP280 on I2C (SDA GPIO6,
//! SCL GPIO7), DS18B20 probes on GPIO10. All found automatically.

use core::cell::Cell;
use core::fmt::Write as _;

use embassy_sync::blocking_mutex::Mutex as BlockingMutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::mutex::Mutex;
use embassy_time::{Duration, Instant, Ticker, Timer};
use esp_hal::Blocking;
use esp_hal::i2c::master::I2c;
use esp_println::println;
use esp_storage::FlashStorage;
use homesh_common::entry::{Entry, Payload};
use homesh_common::frame::caps;
use homesh_common::log::Log;
use homesh_common::onewire::{self, Rom, RomName};
use homesh_common::probes::{MAX_PROBES, Slots};
use homesh_common::time::{Anchor, Anchors};
use homesh_common::{bmx280, sht4x};
use log::{debug, error, info, warn};

use crate::onewire_bus::{self, OneWire};
use crate::util::{Centi, Line};

const MEASURE_INTERVAL: Duration = Duration::from_secs(60);

/// Look for added or removed probes this often (and after a failed read).
const PROBE_RESCAN: Duration = Duration::from_secs(3600);
/// Re-write the probe slot table to the log this often, so it never ages out
/// of the ring.
const PROBE_RELOG: Duration = Duration::from_secs(86_400);
/// Look for I2C sensors again this often (and every minute while one fails or
/// none is found).
const SENSOR_RESCAN: Duration = Duration::from_secs(3600);


pub type FlashLog = Log<FlashStorage<'static>>;
pub type SharedLog = Mutex<CriticalSectionRawMutex, FlashLog>;


pub static LATEST: BlockingMutex<CriticalSectionRawMutex, Cell<Option<Entry>>> = BlockingMutex::new(Cell::new(None));
/// The I2C sensors found; read by INFO (caps) and the console.
pub static SENSORS: BlockingMutex<CriticalSectionRawMutex, Cell<Sensors>> =
    BlockingMutex::new(Cell::new(Sensors { sht: false, bmx: None }));

/// The device's own I2C sensors.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Sensors {
    pub sht: bool,
    pub bmx: Option<bmx280::Bmx280>,
}

impl Sensors {
    pub fn caps(&self) -> u16 {
        let bmx = self.bmx.is_some();
        let bme = self.bmx.is_some_and(|b| b.has_humidity());
        (if self.sht || bmx { caps::TEMP } else { 0 })
            | (if self.sht || bme { caps::HUM } else { 0 })
            | (if bmx { caps::PRESS } else { 0 })
    }
}

impl core::fmt::Display for Sensors {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let bmx = self.bmx.map(|b| match b.chip {
            bmx280::Chip::Bme280 => "BME280",
            bmx280::Chip::Bmp280 => "BMP280",
        });
        match (self.sht, bmx) {
            (false, None) => f.write_str("none"),
            (true, None) => f.write_str("SHT4x"),
            (false, Some(b)) => write!(f, "{b} at {:#04x}", self.bmx.map_or(0, |b| b.addr)),
            (true, Some(b)) => write!(f, "SHT4x + {b} at {:#04x}", self.bmx.map_or(0, |b| b.addr)),
        }
    }
}

/// A probe slot as last seen: attached probe and its last reading.
#[derive(Clone, Copy, Default)]
pub struct ProbeStatus {
    pub rom: Option<Rom>,
    pub temp: Option<i16>,
}

/// Per slot; read by INFO (attached probes) and the console.
pub static PROBES: BlockingMutex<CriticalSectionRawMutex, Cell<[ProbeStatus; MAX_PROBES]>> =
    BlockingMutex::new(Cell::new([ProbeStatus { rom: None, temp: None }; MAX_PROBES]));

pub fn uptime() -> u32 {
    Instant::now().as_secs() as u32
}


type I2cError = esp_hal::i2c::master::Error;

/// Read what earlier boots left in the log: time anchors and probe slots.
pub fn restore(log: &mut FlashLog) -> (Anchors<32>, Slots) {
    let mut anchors = Anchors::<32>::default();
    let mut slots = Slots::default();
    let _ = log.for_each(|e| {
        match e.payload {
            Payload::Anchor { epoch } => anchors.insert(Anchor { boot: e.boot, uptime: e.uptime, epoch }),
            Payload::ProbeSlot { slot, rom } => slots.restore(slot, rom),
            _ => {}
        }
        true
    });
    (anchors, slots)
}

/// For INFO: what this device measures, and the probes attached by slot.
pub fn caps_and_probes() -> (u16, [Option<Rom>; MAX_PROBES]) {
    let probes = PROBES.lock(|p| p.get()).map(|s| s.rom);
    let probe_bit = if probes.iter().any(Option::is_some) { caps::PROBES } else { 0 };
    (SENSORS.lock(|s| s.get()).caps() | probe_bit, probes)
}

/// Console lines: latest reading, sensors, probes.
pub fn print_status() {
    match LATEST.lock(|l| l.get()) {
        Some(Entry { seq, uptime, payload: Payload::Reading { temp, hum, press }, .. }) => println!(
            "latest    seq {seq} at {uptime} s: {} °C {} % {} hPa",
            Centi(temp.map(i32::from)),
            Centi(hum.map(i32::from)),
            Centi(press.map(|p| p as i32))
        ),
        _ => println!("latest    none"),
    }
    println!("sensor    {}", SENSORS.lock(|s| s.get()));
    for (i, p) in PROBES.lock(|p| p.get()).iter().enumerate() {
        if let Some(rom) = &p.rom {
            println!("probe {}   {}  {} °C", i + 1, RomName(rom), Centi(p.temp.map(i32::from)));
        }
    }
}

/// Find the SHT4x and BME280/BMP280, if any.
async fn detect_sensors(i2c: &mut I2c<'static, Blocking>) -> Sensors {
    // Starting a measurement is how we see the SHT4x: it ACKs its address.
    let sht = sht4x::start(i2c, sht4x::ADDR).is_ok();
    if sht {
        Timer::after_millis(sht4x::MEASURE_MS).await; // let it finish before the next command
    }
    let bmx = match bmx280::detect(i2c) {
        Ok(b) => Some(b),
        Err(bmx280::Error::NotFound) => None,
        Err(e) => {
            warn!("bmx280: {e:?}");
            None
        }
    };
    Sensors { sht, bmx }
}

/// No sensor found: what does answer on the bus, so the log says whether it's
/// the wiring or the wrong chip.
fn explain_empty_bus(i2c: &mut I2c<'static, Blocking>) -> alloc::string::String {
    use core::fmt::Write;
    let mut answering: heapless::Vec<u8, 16> = heapless::Vec::new();
    for addr in 0x08..0x78u8 {
        if i2c.read(addr, &mut [0u8]).is_ok() {
            let _ = answering.push(addr);
        }
    }
    let mut s = alloc::string::String::from("no sensor on I2C (SDA GPIO6, SCL GPIO7): ");
    if answering.is_empty() {
        s += "nothing answers at any address. Check VCC on 3V3 and GND, SDA on 6 and SCL on 7 (not \
              swapped), that the header pins are soldered to the sensor board, and on a 6-pin board \
              CSB to 3V3 and SDO to GND";
        return s;
    }
    for addr in [0x76, 0x77] {
        if answering.contains(&addr) {
            let _ = match bmx280::chip_id(i2c, addr) {
                Some(id) => write!(s, "0x{addr:02x} answers with chip ID 0x{id:02x}: {}. ", bmx280::chip_name(id)),
                None => write!(s, "0x{addr:02x} answers, but its chip ID can't be read. "),
            };
        }
    }
    let others: heapless::Vec<u8, 16> = answering.iter().copied().filter(|a| *a != 0x76 && *a != 0x77).collect();
    if !others.is_empty() {
        s += "Devices answer at";
        others.iter().for_each(|a| {
            let _ = write!(s, " 0x{a:02x}");
        });
        s += ", but homesh reads only an SHT4x at 0x44 and a BMP280/BME280 at 0x76 or 0x77.";
    }
    s
}

async fn measure_sht(i2c: &mut I2c<'static, Blocking>) -> Result<sht4x::Measurement, sht4x::Error<I2cError>> {
    sht4x::start(i2c, sht4x::ADDR)?;
    Timer::after_millis(sht4x::MEASURE_MS).await;
    sht4x::read(i2c, sht4x::ADDR)
}

async fn measure_bmx(i2c: &mut I2c<'static, Blocking>, b: &bmx280::Bmx280) -> Result<bmx280::Measurement, bmx280::Error<I2cError>> {
    b.start(i2c)?;
    Timer::after_millis(bmx280::MEASURE_MS).await;
    b.read(i2c)
}

/// One reading from each sensor found (one retry each for a transient bus
/// glitch). Returns temperature, humidity, pressure, and whether a sensor failed.
async fn measure(i2c: &mut I2c<'static, Blocking>, s: &Sensors) -> (Option<i16>, Option<u16>, Option<u32>, bool) {
    let mut failed = false;
    let sht = if s.sht {
        let mut m = measure_sht(i2c).await;
        if m.is_err() {
            Timer::after_millis(50).await;
            m = measure_sht(i2c).await;
        }
        m.inspect_err(|e| warn!("sht4x error: {e:?}")).ok()
    } else {
        None
    };
    let bmx = match &s.bmx {
        Some(b) => {
            let mut m = measure_bmx(i2c, b).await;
            if m.is_err() {
                Timer::after_millis(50).await;
                m = measure_bmx(i2c, b).await;
            }
            m.inspect_err(|e| warn!("bmx280 error: {e:?}")).ok()
        }
        None => None,
    };
    failed |= s.sht && sht.is_none();
    failed |= s.bmx.is_some() && bmx.is_none();
    // The SHT4x, when present, is the more accurate source of temperature and humidity.
    let (temp, hum) = match (s.sht, sht, bmx) {
        (true, Some(m), _) => (Some(m.temp), Some(m.hum)),
        (false, _, Some(m)) => (Some(m.temp), m.hum),
        _ => (None, None),
    };
    (temp, hum, bmx.map(|m| m.press), failed)
}

/// Measure every minute, forever. With `skip_empty`, a minute in which no
/// sensor gave a value is not logged (the gateway: without sensors it is no
/// node); otherwise it is, as an empty reading (a gap in the data).
pub async fn measure_loop(
    mut i2c: I2c<'static, Blocking>,
    log: &'static SharedLog,
    mut bus: OneWire,
    mut slots: Slots,
    skip_empty: bool,
) -> ! {
    let mut ticker = Ticker::every(MEASURE_INTERVAL);
    let mut scanned: Option<Instant> = None;
    let mut slots_logged: Option<Instant> = None;
    let mut attached: heapless::Vec<Rom, MAX_PROBES> = heapless::Vec::new();
    let mut sensors_checked: Option<Instant> = None;
    loop {
        let up = uptime();
        let mut sensors = SENSORS.lock(|s| s.get());
        if sensors_checked.is_none_or(|t| t.elapsed() >= SENSOR_RESCAN) {
            sensors_checked = Some(Instant::now());
            let found = detect_sensors(&mut i2c).await;
            if found != sensors || sensors.caps() == 0 {
                match found.caps() {
                    0 => warn!("{}", explain_empty_bus(&mut i2c)),
                    _ => info!("sensor: {found}"),
                }
            }
            sensors = found;
            SENSORS.lock(|s| s.set(sensors));
        }
        // Probes first: their conversion (750 ms) runs while the sensors measure.
        let mut converting = None;
        {
            let bus = &mut bus;
            if scanned.is_none_or(|t| t.elapsed() >= PROBE_RESCAN) {
                scanned = Some(Instant::now());
                let new;
                (attached, new) = scan_probes(bus, &mut slots);
                // New slots are written before any reading refers to them; all
                // slots at boot and daily, so the table never ages out of the log.
                if slots_logged.is_none_or(|t| t.elapsed() >= PROBE_RELOG) {
                    slots_logged = Some(Instant::now());
                    log_slots(log, &slots, 0b1111).await;
                } else if new != 0 {
                    log_slots(log, &slots, new).await;
                }
            }
            if !attached.is_empty() {
                match onewire::convert_all(bus) {
                    Ok(()) => converting = Some(Instant::now()),
                    Err(e) => {
                        warn!("probes: {e:?}");
                        scanned = None;
                    }
                }
            }
        }

        let (temp, hum, press, failed) = measure(&mut i2c, &sensors).await;
        if failed || sensors.caps() == 0 {
            sensors_checked = None; // unplugged or swapped? look again next minute
        }
        let empty = temp.is_none() && hum.is_none() && press.is_none();
        match if skip_empty && empty { None } else { Some(log.lock().await.append(up, Payload::Reading { temp, hum, press })) } {
            None => {}
            Some(Ok(e)) => {
                LATEST.lock(|l| l.set(Some(e)));
                info!(
                    "seq {} up {}s: {} °C {} % {} hPa",
                    e.seq,
                    up,
                    Centi(temp.map(i32::from)),
                    Centi(hum.map(i32::from)),
                    Centi(press.map(|p| p as i32))
                );
            }
            Some(Err(e)) => error!("log append failed: {e:?}"),
        }

        if let Some(t0) = converting {
            let bus = &mut bus;
            Timer::at(t0 + Duration::from_millis(onewire::CONVERT_MS)).await;
            let mut temps = [None; MAX_PROBES];
            let mut present = 0u8;
            for rom in &attached {
                let Some(slot) = slots.slot_of(rom) else { continue };
                present |= 1 << slot;
                let mut r = onewire::read_temp(bus, rom);
                if matches!(r, Err(onewire::Error::Crc)) {
                    r = onewire::read_temp(bus, rom); // one retry for noise
                }
                match r {
                    Ok(t) => temps[slot] = Some(t),
                    Err(e) => {
                        warn!("probe {} ({}): {e:?}", slot + 1, RomName(rom));
                        scanned = None; // unplugged? look again next minute
                    }
                }
            }
            PROBES.lock(|p| {
                let mut st = p.get();
                for (i, s) in st.iter_mut().enumerate() {
                    s.temp = temps[i];
                }
                p.set(st);
            });
            if present != 0 {
                let t = |i: usize| Centi(temps[i].map(i32::from));
                match log.lock().await.append(up, Payload::Probes { temps }) {
                    Ok(e) => info!("seq {} probes: {} °C, {} °C, {} °C, {} °C", e.seq, t(0), t(1), t(2), t(3)),
                    Err(e) => error!("log append failed: {e:?}"),
                }
            }
        }
        ticker.next().await;
    }
}

/// Find the attached probes and give new ones a slot. Returns the attached
/// probes that have a slot, and the newly assigned slots as a bitmask.
fn scan_probes(bus: &mut OneWire, slots: &mut Slots) -> (heapless::Vec<Rom, MAX_PROBES>, u8) {
    let mut found = heapless::Vec::<Rom, 8>::new();
    match onewire::search(bus, &mut found) {
        Ok(()) | Err(onewire::Error::NoDevice) => {}
        Err(e) => warn!("probe search: {e:?}"),
    }
    if found.len() > MAX_PROBES {
        warn!("{} probes found; only {MAX_PROBES} are used", found.len());
    }
    let new = slots.assign(&found);
    for &slot in &new {
        if let Some(rom) = slots.rom(slot as usize) {
            info!("probe {} is {} (new)", slot + 1, RomName(rom));
        }
    }
    let attached: heapless::Vec<Rom, MAX_PROBES> = found.iter().filter(|r| slots.slot_of(r).is_some()).copied().collect();
    PROBES.lock(|p| {
        let mut st = p.get();
        for (i, s) in st.iter_mut().enumerate() {
            s.rom = slots.rom(i).filter(|r| attached.contains(r)).copied();
        }
        p.set(st);
    });
    if attached.is_empty() {
        debug!("no probes on GPIO{}", onewire_bus::PIN);
    }
    (attached, new.iter().fold(0u8, |m, &s| m | 1 << s))
}

/// Write the `ProbeSlot` entries for the slots in `mask` (that have a probe).
async fn log_slots(log: &'static SharedLog, slots: &Slots, mask: u8) {
    let mut l = log.lock().await;
    for slot in 0..MAX_PROBES {
        if mask & (1 << slot) == 0 {
            continue;
        }
        if let Some(rom) = slots.rom(slot)
            && let Err(e) = l.append(uptime(), Payload::ProbeSlot { slot: slot as u8, rom: *rom })
        {
            error!("log append failed: {e:?}");
        }
    }
}


/// Print the log as TSV. Readings get an epoch time if their boot has an anchor
/// (from any point in that boot), so two passes over the log.
pub async fn dump(log: &'static SharedLog, last: Option<u32>) {
    let mut log = log.lock().await;
    let mut anchors = Anchors::<32>::default();
    let pass1 = log.for_each(|e| {
        if let Payload::Anchor { epoch } = e.payload {
            anchors.insert(Anchor { boot: e.boot, uptime: e.uptime, epoch });
        }
        true
    });
    if let Err(e) = pass1 {
        return println!("error: {e:?}");
    }
    let from_seq = last.map(|n| log.stats().next_seq.saturating_sub(n)).unwrap_or(0);
    println!("# kind\tseq\tboot\tuptime\tt\ttemp\thum\tpress");
    let mut line = Line::default();
    let res = log.for_each_from(from_seq, |e| {
        line.clear();
        let _ = match e.payload {
            Payload::Reading { temp, hum, press } => {
                let t = anchors.resolve(e.boot, e.uptime);
                let _ = write!(line, "R\t{}\t{}\t{}\t", e.seq, e.boot, e.uptime);
                if let Some(t) = t {
                    let _ = write!(line, "{t}");
                }
                write!(
                    line,
                    "\t{}\t{}\t{}",
                    Centi(temp.map(i32::from)),
                    Centi(hum.map(i32::from)),
                    Centi(press.map(|p| p as i32))
                )
            }
            Payload::Anchor { epoch } => write!(line, "A\t{}\t{}\t{}\t{}\t\t", e.seq, e.boot, e.uptime, epoch),
            Payload::Boot => write!(line, "B\t{}\t{}\t{}\t\t\t", e.seq, e.boot, e.uptime),
            Payload::Probes { temps } => {
                let _ = write!(line, "P\t{}\t{}\t{}\t", e.seq, e.boot, e.uptime);
                if let Some(t) = anchors.resolve(e.boot, e.uptime) {
                    let _ = write!(line, "{t}");
                }
                let _ = line.write_str("\t\t\t");
                for (i, t) in temps.iter().enumerate() {
                    let _ = write!(line, "{}probe{}={}", if i > 0 { " " } else { "" }, i + 1, Centi(t.map(i32::from)));
                }
                Ok(())
            }
            Payload::ProbeSlot { slot, rom } => {
                write!(line, "N\t{}\t{}\t\t\t\t\tprobe{} is {}", e.seq, e.boot, slot + 1, RomName(&rom))
            }
        };
        println!("{}", line.as_str());
        true
    });
    if let Err(e) = res {
        println!("error: {e:?}");
    }
}

/// [`measure_loop`] as a task.
#[embassy_executor::task]
pub async fn measure_task(i2c: I2c<'static, Blocking>, log: &'static SharedLog, bus: OneWire, slots: Slots, skip_empty: bool) {
    measure_loop(i2c, log, bus, slots, skip_empty).await
}
