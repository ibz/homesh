//! The homesh firmware: one image for every device. A device with a W5500
//! Ethernet module, or plugged into the server's USB, is the gateway; every
//! other one is a node. See `main.rs`.

#![no_std]

extern crate alloc;

pub mod console;
pub mod gateway;
pub mod keystore;
pub mod node;
pub mod onewire_bus;
pub mod radio;
pub mod sensing;
pub mod usb;
pub mod util;

/// Firmware version as sent in INFO frames.
pub fn fw_version() -> [u8; 3] {
    let p = |s: &str| s.parse().unwrap_or(0);
    [p(env!("CARGO_PKG_VERSION_MAJOR")), p(env!("CARGO_PKG_VERSION_MINOR")), p(env!("CARGO_PKG_VERSION_PATCH"))]
}

/// What this device is, decided once at boot.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Role {
    Node,
    /// A W5500 answered.
    Gateway,
    /// Plugged into the server's computer, which greeted it over USB (`usb`).
    UsbGateway,
    /// Asked for on the console (`gateway test`), until the next reset.
    TestGateway,
}

impl Role {
    pub fn name(self) -> &'static str {
        match self {
            Role::Node => "node",
            Role::Gateway => "gateway",
            Role::UsbGateway => "USB gateway",
            Role::TestGateway => "test gateway",
        }
    }
}
