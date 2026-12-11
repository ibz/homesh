//! Hardware-independent homesh logic, shared by the firmware and testable on a PC.
//!
//! - [`entry`]: the 16-byte on-flash record format
//! - [`log`]: the append-only ring log on NOR flash
//! - [`time`]: turning `(boot, uptime)` into epoch time using anchors
//! - [`sht4x`]: SHT4x temperature/humidity sensor driver
//! - [`bmx280`]: BME280/BMP280 temperature/humidity/pressure sensor driver
//! - [`onewire`]: 1-Wire bus protocol and DS18B20 probes
//! - [`probes`]: which probe is in which slot
//! - [`frame`]: radio frame format and encryption
//! - [`replay`]: replay protection for received frames
//! - [`uplink`]: which readings a node sends next
//! - [`ingest`]: the gateway's JSON for the server
//! - [`tree`]: parent selection and downward routes (multi-hop)
//! - [`neighbours`]: signal strength of the devices heard directly
//! - [`pairing`]: sealing the network key for a new device or the server
//! - [`keys`]: the device's keys in flash

#![cfg_attr(not(test), no_std)]

pub mod bmx280;
pub mod crc;
pub mod entry;
pub mod frame;
pub mod ingest;
pub mod keys;
pub mod log;
pub mod neighbours;
pub mod onewire;
pub mod pairing;
pub mod probes;
pub mod replay;
pub mod sht4x;
pub mod time;
pub mod tree;
pub mod uplink;
