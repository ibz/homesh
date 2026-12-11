//! homesh firmware: one image for every device (ESP32-C3 SuperMini).
//!
//! At boot it looks for a W5500 Ethernet module (`gateway::probe`). With one,
//! the device is the gateway: root of the radio tree, bridge to the server.
//! Without, it is a node: it joins the tree, relays for others, and delivers
//! its readings. Either way it measures with whatever sensors are attached
//! (`sensing`) and has the same console (`console`). See DESIGN.md.
//!
//! No keys are built in: they live in the `keys` partition. A node without
//! the network key asks to join until it's approved on the dashboard
//! (`node::pair_task`); the gateway makes or restores its keys (`gateway`).

#![no_std]
#![no_main]
#![deny(clippy::mem_forget)]

use embassy_executor::Spawner;
use embassy_sync::mutex::Mutex;
use embassy_time::Timer;
use esp_backtrace as _;
use esp_hal::clock::CpuClock;
use esp_hal::i2c::master::{Config as I2cConfig, I2c};
use esp_hal::time::Rate;
use esp_hal::timer::timg::TimerGroup;
use esp_hal::uart::{Config as UartConfig, UartRx};
use esp_hal::usb::usb_serial_jtag::UsbSerialJtag;
use esp_storage::FlashStorage;
use homesh_common::entry::Payload;
use homesh_common::log::Log;
use homesh_firmware::console::{self, Device};
use homesh_firmware::onewire_bus::OneWire;
use homesh_firmware::radio::Radio;
use homesh_firmware::sensing::{self, SharedLog, uptime};
use homesh_firmware::util::{KEYS_PARTITION, LOG_PARTITION, Mac, find_partition};
use homesh_firmware::{Role, gateway, keystore, node};
use log::{info, warn};
use static_cell::StaticCell;

esp_bootloader_esp_idf::esp_app_desc!();

static LOG: StaticCell<SharedLog> = StaticCell::new();

#[esp_rtos::main]
async fn main(spawner: Spawner) -> ! {
    esp_println::logger::init_logger_from_env();
    let p = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CpuClock::max()));
    esp_alloc::heap_allocator!(#[esp_hal::ram(reclaimed)] size: 66320);
    // For the gateway's HTTP requests.
    esp_alloc::heap_allocator!(size: 48 * 1024);
    let timg0 = TimerGroup::new(p.TIMG0);
    esp_rtos::start(timg0.timer0, p.FROM_CPU_INTR0);

    // Log first: the boot marker makes this boot's number unique, which the
    // radio nonces depend on. No radio without it.
    let mut flash = FlashStorage::new(p.FLASH);
    let (base, size) = find_partition(&mut flash, LOG_PARTITION)
        .expect("no 'homesh' partition: flash with --partition-table partitions.csv");
    let (keys_base, _) = find_partition(&mut flash, KEYS_PARTITION)
        .expect("no 'keys' partition: flash with the current partitions.csv");
    keystore::init(keys_base);
    let mut log = match Log::open(flash, base, size) {
        Ok(l) => l,
        Err(e) => panic!("cannot open log at {base:#x}+{size:#x}: {e:?}"),
    };
    if let Err(e) = log.append(uptime(), Payload::Boot) {
        panic!("cannot write boot marker: {e:?}");
    }
    let (anchors, slots) = sensing::restore(&mut log);
    // Readings from earlier boots (a gateway delivers them even if its
    // sensors are gone now).
    let mut had_readings = false;
    let _ = log.for_each(|e| {
        had_readings |= matches!(e.payload, Payload::Reading { .. } | Payload::Probes { .. });
        !had_readings
    });
    let keys = keystore::read(&mut log);
    let st = log.stats();
    let boot = st.boot;
    let log: &'static SharedLog = LOG.init(Mutex::new(log));

    let mut radio = Radio::new(p.WIFI, keys.net, boot, false);
    let me = radio.me();

    // The role: a W5500 makes this device the gateway. Otherwise it's a node,
    // unless it restarted to be a test gateway (console) or the USB gateway
    // (greeted by `homesh serve --usb`).
    let asked = console::take_boot_request();
    let eth = match asked {
        Some(_) => None,
        None => gateway::probe(p.SPI2, p.GPIO4, p.GPIO5, p.GPIO0, p.GPIO1, p.GPIO2, p.GPIO3, me).await,
    };
    let role = match (&eth, asked) {
        (Some(_), _) => Role::Gateway,
        (None, Some(Role::UsbGateway)) => Role::UsbGateway,
        // A test gateway hands out no keys: it needs the network's.
        (None, Some(Role::TestGateway)) if keys.net.is_some() => Role::TestGateway,
        (None, Some(Role::TestGateway)) => {
            warn!("a test gateway needs the network key: pair this device first");
            Role::Node
        }
        _ => Role::Node,
    };
    info!("homesh {} {}: boot {} next seq {} capacity {} entries", role.name(), Mac(&me), boot, st.next_seq, st.capacity);
    console::init(Device { me, boot, region: (base, size), role });

    let (rx, _tx) = UsbSerialJtag::new(p.USB_DEVICE).into_async().split();
    spawner.spawn(console::console_usb(rx, log).expect("spawn console"));
    // Receive only: TX stays with the logger.
    match UartRx::new(p.UART0, UartConfig::default()) {
        Ok(uart) => spawner.spawn(console::console_uart(uart.with_rx(p.GPIO20).into_async(), log).expect("spawn console")),
        Err(e) => warn!("uart console: {e:?}"),
    }

    // Sensors: I2C on GPIO6/7, probes on GPIO10. A gateway logs only minutes
    // with a value, so without sensors it isn't a node to the server.
    let i2c = I2c::new(p.I2C0, I2cConfig::default().with_frequency(Rate::from_khz(100)))
        .expect("i2c config")
        .with_sda(p.GPIO6)
        .with_scl(p.GPIO7);
    spawner.spawn(sensing::measure_task(i2c, log, OneWire::take(), slots, role != Role::Node).expect("spawn measure"));

    match role {
        Role::Node => {
            match keys.net {
                Some(_) => spawner.spawn(node::radio_task(radio, log, anchors, boot).expect("spawn radio")),
                None => spawner.spawn(node::pair_task(radio, log).expect("spawn pairing")),
            }
            loop {
                Timer::after_secs(3600).await;
            }
        }
        Role::Gateway | Role::UsbGateway | Role::TestGateway => {
            radio.set_gateway(true);
            let own = gateway::Own::new(log, anchors, boot, me, had_readings);
            let uplink = match (eth, role) {
                (Some(eth), _) => gateway::Uplink::Ethernet(eth),
                (None, Role::UsbGateway) => gateway::Uplink::Usb,
                (None, _) => gateway::Uplink::None,
            };
            gateway::run(spawner, radio, boot, uplink, own, keys).await
        }
    }
}
