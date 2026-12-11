//! The serial console, on the C3's own USB and on UART0 (RX GPIO20, for boards
//! with a USB-serial chip such as the CH340). Same commands on every device;
//! a few depend on its role.

use core::cell::Cell;

use embassy_sync::blocking_mutex::Mutex as BlockingMutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_time::Timer;
use esp_hal::Async;
use esp_hal::uart::UartRx;
use esp_hal::usb::usb_serial_jtag::UsbSerialJtagRx;
use esp_println::println;
use homesh_common::entry::Payload;
use homesh_common::frame::Addr;
use homesh_common::keys::Keys;

use crate::sensing::{self, SharedLog, uptime};
use crate::util::{LineReader, Mac};
use crate::{Role, gateway, keystore, node, radio, usb};

const HELP: &str = "\
commands:
  stat            device and log status, sensors, probes
  net             radio and server status (depends on the role)
                  and the signal of each device heard directly
  rssi            print the signal of every frame heard, live, for 10 min
                  (type it again to stop): walk a board around with it
  dump [n]        print the log as TSV (last n entries, default all)
  time [epoch]    gateway: show or set the time the beacons carry (until the
                  server's replaces it). node: record a time anchor.
                  Unix seconds, UTC: `date +%s`
  beacon          gateway: send a beacon (a new round) now
  gateway test    restart as a test gateway, until the next reset
  reboot          restart (as what the hardware makes it)
  format yes      erase the log (seq and boot numbering continue)
  unpair yes      forget this device's keys and restart: it asks to join
                  again (a gateway makes a new key, to approve again)
  help";

/// This device, for the console.
#[derive(Clone, Copy)]
pub struct Device {
    pub me: Addr,
    pub boot: u16,
    /// Log partition: offset, size.
    pub region: (u32, u32),
    pub role: Role,
}

static DEVICE: BlockingMutex<CriticalSectionRawMutex, Cell<Device>> =
    BlockingMutex::new(Cell::new(Device { me: [0; 6], boot: 0, region: (0, 0), role: Role::Node }));

pub fn init(d: Device) {
    DEVICE.lock(|c| c.set(d));
}

/// Survives a software reset (not a power cut): the role to start as.
#[esp_hal::ram(unstable(rtc_fast, persistent))]
static mut BOOT_AS: u32 = 0;
const AS_TEST_GATEWAY: u32 = 0x7E57_6A7E;
const AS_USB_GATEWAY: u32 = 0x05B6_A7E0;

/// The role this boot was asked to start as (test or USB gateway). Clears the
/// request: a power-up starts as what the hardware makes it.
pub fn take_boot_request() -> Option<Role> {
    // SAFETY: read and written only here and in `restart_as`, never
    // concurrently (once at boot, then from a console task just before reset).
    unsafe {
        let asked = match BOOT_AS {
            AS_TEST_GATEWAY => Some(Role::TestGateway),
            AS_USB_GATEWAY => Some(Role::UsbGateway),
            _ => None,
        };
        BOOT_AS = 0;
        asked
    }
}

fn restart_as(role: Role) -> ! {
    let v = match role {
        Role::TestGateway => AS_TEST_GATEWAY,
        Role::UsbGateway => AS_USB_GATEWAY,
        _ => 0,
    };
    // SAFETY: see `take_boot_request`.
    unsafe { BOOT_AS = v };
    esp_hal::system::software_reset()
}

#[embassy_executor::task]
pub async fn console_usb(rx: UsbSerialJtagRx<'static, Async>, log: &'static SharedLog) {
    console(rx, log).await
}

#[embassy_executor::task]
pub async fn console_uart(rx: UartRx<'static, Async>, log: &'static SharedLog) {
    console(rx, log).await
}

/// Either console also carries the USB gateway protocol: on the C3's own USB
/// port, or on UART0 behind a board's USB-serial chip (CH340, CP2102). Replies
/// go out through the logger, which uses whichever of the two a host is on.
async fn console<R: embedded_io_async::Read>(mut rx: R, log: &'static SharedLog) {
    let mut reader = LineReader::default();
    loop {
        let cmd = reader.next(&mut rx).await;
        match cmd.strip_prefix(usb::PREFIX) {
            Some(msg) => {
                if usb::handle(msg, DEVICE.lock(|c| c.get()).role) {
                    Timer::after_millis(100).await; // let the answer out
                    restart_as(Role::UsbGateway);
                }
            }
            None => run_command(cmd, log).await,
        }
    }
}

async fn run_command(cmd: &str, log: &'static SharedLog) {
    let d = DEVICE.lock(|c| c.get());
    let gw = d.role != Role::Node;
    let mut parts = cmd.split_ascii_whitespace();
    match (parts.next(), parts.next()) {
        (Some("help"), _) => println!("{HELP}"),
        (Some("stat"), _) => {
            let st = log.lock().await.stats();
            let (base, size) = d.region;
            println!("device    {}", Mac(&d.me));
            println!("role      {}", d.role.name());
            println!("boot      {}", st.boot);
            println!("next seq  {}", st.next_seq);
            println!("capacity  {} entries in {} sectors ({:#x}+{:#x})", st.capacity, st.sectors, base, size);
            println!("uptime    {} s", uptime());
            let k = keystore::read(&mut *log.lock().await);
            println!("paired    {}", if k.net.is_some() { "yes (has the network key)" } else { "no" });
            sensing::print_status();
        }
        (Some("net"), _) if gw => gateway::print_net(),
        (Some("net"), _) => node::print_net(),
        (Some("rssi"), _) => match radio::toggle_watch() {
            true => println!("printing each frame's signal for {} min (`rssi` again stops)", radio::WATCH_SECS / 60),
            false => println!("stopped"),
        },
        (Some("dump"), n) => match n.map(str::parse) {
            None => sensing::dump(log, None).await,
            Some(Ok(n)) => sensing::dump(log, Some(n)).await,
            Some(Err(_)) => println!("usage: dump [n]"),
        },
        (Some("time"), None) if gw => match gateway::epoch_now() {
            0 => println!("unknown: beacons carry no time"),
            t => println!("{t}"),
        },
        (Some("time"), Some(epoch)) => match epoch.parse::<u32>() {
            Ok(epoch) if gw => {
                gateway::set_time(epoch);
                println!("beacons now carry time {epoch}; nodes write a time anchor on the next one");
            }
            Ok(epoch) => match log.lock().await.append(uptime(), Payload::Anchor { epoch }) {
                Ok(e) => println!("anchor seq {}: uptime {} s == {} (takes effect for sending after reboot)", e.seq, e.uptime, epoch),
                Err(e) => println!("error: {e:?}"),
            },
            Err(_) => println!("usage: time <unix seconds>"),
        },
        (Some("time"), None) => println!("usage: time <unix seconds>"),
        (Some("beacon"), _) if gw => {
            gateway::beacon_now();
            println!("beacon queued");
        }
        (Some("beacon"), _) => println!("only a gateway sends beacons"),
        (Some("gateway"), Some("test")) => match d.role {
            Role::Gateway => println!("this is the gateway (W5500 found); a test gateway runs on a board without one"),
            Role::TestGateway => println!("already a test gateway; `reboot` to go back"),
            Role::UsbGateway => println!("this is the gateway (over USB)"),
            Role::Node => {
                println!("restarting as a test gateway (until the next reset)...");
                restart_as(Role::TestGateway)
            }
        },
        (Some("gateway"), _) => println!("usage: gateway test"),
        (Some("reboot"), _) => esp_hal::system::software_reset(),
        (Some("format"), Some("yes")) => {
            println!("erasing...");
            match log.lock().await.format() {
                Ok(()) => println!("done"),
                Err(e) => println!("error: {e:?}"),
            }
        }
        (Some("format"), _) => println!("this erases all stored readings; type 'format yes' to confirm"),
        (Some("unpair"), Some("yes")) => {
            if keystore::write(&mut *log.lock().await, &Keys::default()) {
                println!("keys erased; restarting");
                esp_hal::system::software_reset()
            }
        }
        (Some("unpair"), _) => println!("this forgets the network key (and a gateway's own keys); type 'unpair yes' to confirm"),
        _ => println!("unknown command; try 'help'"),
    }
}
