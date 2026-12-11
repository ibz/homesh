# homesh firmware (ESP32-C3)

One image for every device. At boot it looks for a W5500 Ethernet module:

- **Found: the gateway.** Root of the radio network; forwards readings to the
  server over Ethernet and acknowledges them back to the nodes.
- **Not found, but greeted by the server over USB: the USB gateway.** The
  same, with the server's computer on the other end of the USB cable
  (`homesh serve` finds it; a board with a CH340 or CP2102 chip waits for
  "Try it" on the dashboard). Works on the C3's own USB and on UART0. See `src/usb.rs`.
- **Otherwise: a node.** Delivers its readings to the gateway over ESP-NOW and
  relays for nodes further away (multi-hop: any node can be a router, no
  configuration).

Either way it measures every minute with whatever sensors are attached, keeps
readings in a flash ring log, and has the same serial console. A gateway
with sensors shows up on the dashboard like a node.

Code: `src/main.rs` (boot, role), `src/node.rs`, `src/gateway.rs`, `src/usb.rs`,
`src/sensing.rs` (sensors), `src/console.rs`, `src/radio.rs`.

Most logic lives in `../common` and is tested on the PC (`cd ../common && cargo test`).
Design: `../DESIGN.md`.

## Parts

Every device:
- ESP32-C3 board with 4 MB flash, e.g. "ESP32-C3 SuperMini"
- A sensor breakout on I2C, either or both (found automatically):
  - SHT41 (address 0x44): temperature and humidity, the most accurate.
  - BME280 (temperature, humidity, pressure) or BMP280 (temperature and
    pressure only), e.g. a "GY-BME/PMP280" board, at 0x76 or 0x77. These
    boards are often sold as BME280 but carry a BMP280; the node's console
    (`stat`) says which it found. With an SHT41 alongside, the node takes
    temperature and humidity from the SHT41 and pressure from the BMx280.
- Wiring: `SDA` → GPIO6, `SCL` → GPIO7, `VIN`/`VCC` → 3V3, `GND` → GND
  (several sensors in parallel on the same four wires). On a GY-BMx280
  board also tie `CSB` → 3V3 and `SDO` → GND. Left floating, `CSB` can
  glitch low and switch the chip to SPI until it loses power (it is found at
  boot, then reads fail with `AcknowledgeCheckFailed`), and `SDO` sets the
  address (GND: 0x76, 3V3: 0x77). After rewiring, unplug the node: a reset
  does not reset the sensor.
  Keep the sensor away from the board (short lead or separate vented
  compartment): the ESP32 warms itself.
- Optional: up to 4 DS18B20 probes (three-wire, e.g. waterproof cable probes)
  in parallel on **GPIO10**: red → 3V3, black → GND, yellow → GPIO10, plus one
  4.7 kΩ resistor from GPIO10 to 3V3 (about 2.2 kΩ for cables over a few
  metres). Not "parasite power" (two-wire) mode. Found automatically.

Nothing about sensors, probes or the role is set at build time.

The gateway, in addition:
- W5500 Ethernet module (SPI)
- Power: any 5 V USB supply. Optional: an 802.3af PoE splitter with 5 V
  USB-C output (needs a PoE switch or injector), so a single Ethernet cable
  powers the gateway too. Handy where the best radio spot (central, high) has
  no outlet; otherwise it makes no difference.
- Wiring (W5500 → ESP32-C3): `SCK` → GPIO4, `MISO` → GPIO5, `MOSI` → GPIO0,
  `CS`/`SCS` → GPIO1, `INT` → GPIO2, `RST` → GPIO3, `3V3`/`VCC` → 3V3, `GND` → GND.
  These stay clear of the sensor pins (I2C 6/7, probes 10). Boards wired
  with the old pins (MOSI 6, CS 7, INT 10) must be rewired. Every device
  checks these pins for a W5500 at boot (about 0.1 s when there is none), so
  keep them free on nodes.
- Sensors: optional, as on a node. The gateway sends its readings in its own
  POSTs, as node `<gateway MAC>` with `hops: 0`. A gateway logs only minutes
  with a value, so without sensors it isn't a node to the server.

## Keys and settings

No keys are built in: the image is the same for everyone and holds no
secrets. Each device keeps its keys in the `keys` flash partition (one 4 KiB
sector, see `common/src/keys.rs`):

- **Network key** (AES-128, radio). The gateway makes it, or restores it from
  the server's backup. A node gets it by pairing: without it, the node
  broadcasts a JOIN every 10 s. Once the device is approved on the dashboard,
  the gateway seals the key to the node's per-boot X25519 key and sends it
  back. The node stores it and restarts.
- **Gateway signing key** (Ed25519, the gateway only), made on its first boot.
  The server shows its public key on the dashboard for approval.
- **Server public key** (the gateway only), pinned from the first signed
  response (trust on first use).

`unpair yes` on the console erases the sector. A node then asks to join
again; a gateway makes a new signing key (to approve again) and restores the
network key from the server. Reflashing keeps the keys, and so does
`format yes`, which erases only the log.

Set the server address for the gateway in `.cargo/esp-config.toml`:
`HOMESH_SERVER = "myserver.local:8081"` (IP, mDNS `.local` name, or DNS name).

Probes are found automatically, at boot, hourly and after a failed read. Each
gets a permanent slot 1–4; name them on the server with
`data/<node>/probe<N>/name`.

## Build and flash

Needs `~/.cargo/bin` on `PATH` (for `espflash`):

```sh
rustup target add riscv32imc-unknown-none-elf   # once
cargo install espflash --locked                  # once
cargo run --release                  # build, flash (with partitions.csv), open serial monitor
```

The same command for every device. The log's first line says what it became:
`homesh gateway aa:bb:…` or `homesh node aa:bb:…`.

The `homesh` partition holds the log (2 MiB ≈ 90 days of readings); reflashing
the firmware keeps it.

## Console

In the serial monitor, type (works over the C3's own USB port and, on boards
with a USB-serial chip such as the CH340, over UART0 on GPIO20/21):

```
stat            device, role, log, sensors found, probes with ROM codes and readings
net             node: parent, hops, what the server has, time sync, relaying
                gateway: ethernet, time, beacons sent, frames heard and
                waiting, what the server has of its own readings
                both: `heard`, the signal of each device heard directly
rssi            print the signal of every frame heard, live (10 min, or
                until typed again)
dump [n]        print the log as TSV (last n entries, default all)
time [epoch]    node: record a time anchor by hand (`date +%s`)
                gateway: show or set the time the beacons carry; the
                server's time replaces it once the server is reached
beacon          gateway: send a beacon (a new round) now instead of within 10 s
gateway test    restart as a test gateway, until the next reset
reboot          restart
format yes      erase the log (seq and boot numbering continue)
unpair yes      forget the device's keys and restart (a node asks to join again)
```

`stat` shows whether the device is paired; `net` on an unpaired node says it
is asking to join, and on the gateway shows its key, whether the server
approved it, the pinned server key, and devices asking to join.

`heard` in `net` lists every device whose frames arrived in the last 10
minutes, strongest first: the last signal, the average, the range, how many
frames, and a word for it (strong above -60 dBm, good to -70, fair to -80,
weak to -89; a parent must be better than -90). `rssi` prints a line per
frame instead, e.g. `rssi aa:bb:cc:dd:ee:ff -74 dBm  fair`.
A device that isn't paired yet lists every homesh frame it hears (it can't
check them yet), so it shows whether it hears the gateway at all.

## Test gateway

`gateway test` on a device without a W5500 restarts it as a test gateway,
until it is reset or loses power. The request survives the restart in RTC
memory. The test gateway beacons, stands in for the server (every 2 s it
logs what arrived, `<node>: N readings (seq a..=b), latest ...`, and ACKs
it), and stores nothing. Its own readings stay in its log.

Its rounds carry `Round::TEST` (bit 15 of the round's boot number). A node
remembers which gateway boot its ACK came through; when its parent's round
shows another one (a test gateway, a real one, or a reboot), it forgets the
ACK and sends INFO to ask again. So a real server still gets what the test
gateway saw. A test gateway is one more gateway: nodes nearer to it than to
a real one use it, and move to the real one about 35 s (PARENT_TIMEOUT) after
it's switched off. See DESIGN.md, "Several gateways".

A real gateway beacons only while the server accepts its uploads (within the
last minute), so nodes can move to another gateway while it can't deliver.
`net` on the gateway shows when it has paused.

## What a healthy start looks like

Node: `parent aa:bb:..` within 10 s (first beacon; for a node out of the
gateway's range, the node it hears best), `time anchor ...`, `server has ...`
within ~30 s, then `sent seq a..=b` as readings flow. On a node that others
route through, `net` shows `relaying N nodes below`.

With probes: `probe 1 is 28-0a1b2c3d4e5f (new)` the first time, then
`seq N probes 1-2: -18.06 °C, 24.13 °C` every minute.

Gateway: `ip 192.168.x.y`, `gateway key ...`, `waiting for approval` (until
approved on the dashboard), `approved by the server`, `pinned the server's
key`, `made a new network key` (or `restored ...`), `radio up`, then
`info from ...` and `stored N readings`.

New node: `not paired: asking to join`; on the gateway `<id> asks to join`;
after approval `sent the network key to <id>` there and `paired ...;
restarting` on the node.
`bad server signature: not the server this gateway knows` means the server's
key changed since the gateway pinned it: `unpair yes` on the gateway, then
approve it again.
