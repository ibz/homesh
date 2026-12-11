# homesh

Temperature, humidity and air-pressure sensors for your home. Small boards
measure once a minute, pass their readings to each other over radio, and a
gateway hands everything to a server on your home network. You see it all on
a dashboard in your browser.

- **Plug and forget.** A sensor node starts measuring a few seconds after it
  gets power. Nothing to configure, no SD card, no Wi-Fi password. A new
  board joins once you click Approve on the dashboard.
- **Nothing gets lost.** Each node keeps about 90 days of readings in its own
  memory. If the gateway, the server or a node in between is off for a while,
  the readings arrive later.
- **Reaches the shed.** Nodes relay for each other, so a node out of the
  gateway's range sends through a closer one. This needs no setup.
- **Yours.** Everything runs inside your home and keeps working without
  internet. Readings are stored as plain text files you can open yourself.

```
 [node] ~~radio~~ [node] ~~radio~~ [gateway] ==Ethernet== [server] --> dashboard in your browser
 [node] ~~radio~~ /
```

> Status: early. The server and dashboard work and can be tried with the
> built-in simulator. The firmware is complete but has seen little real
> hardware yet; expect to look at a serial log now and then.

Technical details are in [DESIGN.md](DESIGN.md). This file is about building
and using it.

## What you need

| What | How many | Notes |
|---|---|---|
| ESP32-C3 SuperMini board (4 MB flash) | one per node, plus one for the gateway | Other ESP32-C3 boards work too |
| A sensor (see [Sensors](#sensors)) | at least one per node | Found automatically |
| W5500 Ethernet module | one, for the gateway, or none if the gateway plugs into the server (see [The gateway](#the-gateway)) | SPI module, 3.3 V |
| USB power supply + cable | one per board | Any phone charger |
| An always-on computer at home | one | Runs the server: a Raspberry Pi, NAS, mini PC, … |
| Optional: PoE splitter (802.3af, 5 V USB out) | one | Powers the gateway over its Ethernet cable, see [Gateway](#the-gateway) |

Every board runs the same firmware, the gateway too. A board with a W5500
module, or plugged into the server's computer, becomes the gateway; any other
board becomes a node. Each board finds
out by itself which sensors are attached, so you can add or swap sensors
later without reflashing.

## Sensors

Each node, and the gateway too, can have:

- **One air sensor** on the I2C pins: an SHT41, a BME280 or a BMP280. You can
  also fit an SHT41 *and* a BME280/BMP280 together.
- **Up to 4 DS18B20 probes** on their own pin, for places the board can't go
  (freezer, fridge, outside, a water pipe).

| Sensor | Measures | Accuracy | Best for |
|---|---|---|---|
| SHT41 | temperature, humidity | ±0.2 °C, ±1.8 %RH | Rooms: the most accurate choice |
| BME280 | temperature, humidity, pressure | ±1 °C, ±3 %RH, ±1 hPa | Rooms, when you also want pressure |
| BMP280 | temperature, pressure | ±1 °C, ±1 hPa | Pressure only (no humidity) |
| DS18B20 probe | temperature | ±0.5 °C, −55 to +125 °C | Freezers, outdoors, liquids, pipes |

With an SHT41 and a BME280/BMP280 on the same node, temperature and humidity
come from the SHT41 and pressure from the other one.

### General rules for wiring

- **Power the sensors from 3V3, never from 5V.** The ESP32-C3's pins run on
  3.3 V.
- **Keep the sensor a few centimetres from the board.** The ESP32 warms itself
  and would make the room seem warmer. Use short wires, or a separate vented
  part of the case.
- **Unplug the node after rewiring.** A press of the reset button doesn't
  reset the sensor; taking the power away does.
- Pin numbers below are the GPIO numbers printed on the SuperMini (`6` means
  GPIO6).

### SHT41 (temperature and humidity)

| SHT41 board | SuperMini |
|---|---|
| VIN / VCC | **3V3** |
| GND | **GND** |
| SDA | **6** |
| SCL | **7** |

A 4-pin board needs nothing else. The node finds it at I2C address 0x44.

### BME280 and BMP280 (temperature, humidity, pressure)

Both are wired the same way. Boards are often labelled "GY-BME/PMP280" or
"BME280" whichever chip they carry.

| BME280/BMP280 board | SuperMini | |
|---|---|---|
| VCC / VIN | **3V3** | |
| GND | **GND** | |
| SCL | **7** | |
| SDA | **6** | |
| CSB | **3V3** | 6-pin boards only: selects I2C mode |
| SDO | **GND** | 6-pin boards only: address 0x76 (to 3V3: 0x77; both work) |

**Don't leave CSB and SDO unconnected** on a 6-pin board. A floating CSB can
switch the chip into a different mode: the node finds the sensor at start-up,
then every reading fails (`AcknowledgeCheckFailed` in the log). Tie both
pins, then unplug and replug the node. 4-pin boards already have them
connected on the board.

**BME280 or BMP280?** Many boards sold as BME280 actually carry a BMP280,
which has no humidity. The node's log says which it found
(`sensor: BME280 at 0x76`). You can also look at the small metal can: the
BME280 is square, the BMP280 is a little rectangle.

**Only one BME280/BMP280 per node.** The node uses the first one it finds,
at address 0x76 before 0x77.

### Pimoroni BME280 breakout

Pimoroni's board is a genuine BME280. Its five pins are in a row:

| Pimoroni pin | SuperMini |
|---|---|
| 2-6V | **3V3** |
| SDA | **6** |
| SCL | **7** |
| X (or INT) | leave unconnected |
| GND | **GND** |

- It has no CSB or SDO pins. Those are set on the board, so the floating-pin
  problem above can't happen.
- It has its own regulator, so 5V would also work, but use 3V3.
- Its address is 0x76. Cutting the ADDR trace on the back makes it 0x77; the
  node finds it either way.
- Because the pins sit in a row, SDA and SCL are easy to swap. If the log
  says `sensor: none`, check those two first.

### SHT41 together with a BME280/BMP280

Connect both boards to the same four wires (3V3, GND, 6, 7), side by side.
They use different addresses, so they don't get in each other's way.

### DS18B20 probes (up to 4)

Buy the three-wire waterproof cable probes. The two-wire "parasite power" kind
is not supported.

| Probe wire | SuperMini |
|---|---|
| Red (power) | **3V3** |
| Black (ground) | **GND** |
| Yellow or white (data) | **10** |

Also put **one 4.7 kΩ resistor between pin 10 and 3V3**, once per node, not
per probe. For cables longer than a few metres, use about 2.2 kΩ instead.
Wire colours vary between sellers, so check the listing if yours differ.

For more probes, connect all their wires in parallel: every red to 3V3, every
black to GND, every data wire to pin 10.

For a bare DS18B20 (the 3-leg chip, not a cable probe), hold it with the flat
side facing you and the legs down: left is GND, middle is data (pin 10),
right is 3V3.

Each probe gets a number from 1 to 4 the first time the node sees it, and it
keeps that number, even when unplugged for a while. You can plug probes in
and out while the node runs. It looks for new ones every hour, and right away
when a probe stops answering. Each probe shows up on the dashboard as a card
of its own.

## The gateway

The gateway is one more ESP32-C3. It connects the radio network to the
server. It has no Wi-Fi network and needs no Wi-Fi password. It runs the same
firmware as the nodes, and there are two ways to connect it:

- **Over Ethernet**, with a W5500 module. The gateway can then be anywhere
  your home network reaches, which is usually the best spot for radio.
- **Over USB**, plugged straight into the server's computer. No extra
  module, but the gateway sits wherever the server is. See
  [Gateway over USB](#gateway-over-usb).

### Gateway over Ethernet

Wire a W5500 module to the board:

| W5500 module | SuperMini |
|---|---|
| 3V3 / VCC | **3V3** |
| GND | **GND** |
| SCK | **4** |
| MISO | **5** |
| MOSI | **0** |
| CS / SCS | **1** |
| INT | **2** |
| RST | **3** |

These leave pins 6, 7 and 10 free, so the gateway can have sensors too.
Wire them exactly as on a node (see [Sensors](#sensors)). The gateway then
shows up on the dashboard like a node, marked "gateway". Without sensors it
doesn't appear there.

Plug an Ethernet cable from the module into your router or switch. The
gateway gets its address from your router automatically.

**Where to put it:** every node's radio path ends at the gateway, so put it
somewhere central and fairly high: a hallway shelf or a ceiling, not behind
the TV or in a metal cabinet.

**Power:** a USB charger is enough. **PoE is optional.** With a PoE switch or
injector and a PoE splitter, the Ethernet cable powers the gateway as well.
That helps when the best spot for radio has no power outlet. If your switch
is on a UPS, the gateway also keeps running through power cuts. Otherwise,
PoE makes no difference.

### Gateway over USB

Any board without a W5500 can be the gateway: flash it, then plug it into
the server's computer with a USB cable. There's nothing to set up: the
server looks for it by itself.

The server checks the computer's USB ports every few seconds, but only those
of ESP32-C3 boards. It never opens other serial devices, such as a Zigbee
stick or a 3D printer. A board that doesn't answer as a homesh board is let
go of after 2 seconds and left alone for 30. Once the server has a gateway,
it stops looking, so you can flash another board on the same computer.

When it finds one, it greets the board every few seconds. The board restarts as the
gateway and sends everything over the cable instead of the network. After a
power cut it starts as a node and becomes the gateway again at the next
greeting. It is approved on the dashboard like any gateway. Sensors on it
work as on the Ethernet gateway.

- Boards whose USB goes straight into the ESP32-C3, like the SuperMini
  (`/dev/ttyACM0`), are found by themselves. Boards with a USB-serial chip
  such as the CH340 or CP2102 (`/dev/ttyUSB0`) work too, but Zigbee sticks
  use the same chips, so the server doesn't open those unasked. They show
  up on the dashboard instead, under "Waiting for approval": click **Try
  it** if it's your board. If a homesh board answers, the server remembers
  that USB socket and greets it by itself from then on, even after a
  restart. **Ignore** hides it until it's unplugged. If you move the board
  to another socket, click Try it again. If something else is ever plugged
  into a remembered socket, the server greets it every 30 s, and forgets
  the socket after 5 minutes without a homesh answer. A board that's just
  starting up or being reflashed keeps its place. Remembered sockets are in
  `usb-sockets` in the secrets folder.
- Any homesh board you plug into the server's computer while it has no
  gateway becomes the gateway. If you just want to charge or flash a node
  there, stop the server first, or start it with `--usb off`. Nothing goes
  through a new gateway until you approve it on the dashboard.
- To use one port only: `--usb /dev/ttyACM0`. To not look at all: `--usb
  off`. With the W5500 gateway, `--usb off` is a good idea.
- The server needs permission to open the port (see "Permission denied"
  below).
- Nothing else may hold the port: close `cargo run` or any serial terminal
  first. The board's warnings appear in the server's log.
- The radio network starts from the server's computer. If that's in a corner
  or a cupboard, use a longer USB cable, or put a node halfway to the rest of
  the house.

## Setting up

You need [Rust](https://rustup.rs) on the computer you build on.

There are no keys to make or copy. Every board runs the same firmware with
no secrets in it. The gateway makes its own keys, and you approve each new
gateway and node with one click on the dashboard.

### 1. Start the server

The server is one file, with the dashboard built in. Build it on your PC as
a static binary, which runs on any Linux (here for an x86-64 server; run
`uname -m` on it to check):

```sh
rustup target add x86_64-unknown-linux-musl     # once
cd server
cargo build --release --target x86_64-unknown-linux-musl
scp target/x86_64-unknown-linux-musl/release/homesh myserver:/tmp/
```

Copy `server/install.sh` too (`scp server/install.sh myserver:/tmp/`). On
the server, it installs the binary as `/usr/local/bin/homesh`, adds a
`homesh` user, and sets up and starts a systemd service that keeps the data
and secrets in `/var/lib/homesh`:

```sh
cd /tmp
sudo ./install.sh homesh                  # gateway over USB (found by itself)
sudo ./install.sh homesh --usb off        # gateway over Ethernet (W5500)
```

Add `--secrets <folder>` the first time to keep an existing server key and
approvals (from an earlier `secrets/` folder). Watch the server's log with
`journalctl -u homesh -f`. To update later, build again, copy the new binary,
and run the same command: it replaces the binary and restarts the service,
keeping the data and secrets.

The log also tells apart why a node's readings don't show up:

| Log line | Meaning |
|---|---|
| `quiet for 15 min: nothing from it since` | It doesn't reach the gateway at all: out of range, unplugged, or old firmware. |
| `reaches the gateway, but its readings have had no values for 10 min` | It's connected, but no sensor answers: check the sensor's wiring. |
| `reaches the gateway, but has sent no readings for 20 min` | It's connected and sends its status, but holds its readings back because it hasn't got the time from a beacon yet (often a weak link to its parent). |

Each is said once, and the log says so again when it's fixed (`is back`,
`has values again`, `sends readings again`). A node coming back reads e.g.
`node 206ef16c3488 (Kitchen) is back after 23 min`, e.g. `node 206ef16c3488 (Kitchen) is back after 23 min`,
then `caught up: 24 readings from while it was away` once it has sent what
it kept. A node that was already silent when the server started is reported
within a minute of the start. A gateway waiting for approval, or a device asking to
join, is logged when it starts asking, and again every hour while it waits:
`device 20:6e:f1:6c:34:88 asks to join: approve it on the dashboard`.

Open `http://<that computer>:8081` in a browser. The dashboard stays empty
until the first readings arrive.

The server makes its own key the first time, in `/var/lib/homesh/secrets`.
That folder also keeps the approved gateways, the devices you approved, and a
backup of the radio network's key. Keep it private and backed up. Don't put
it inside the data folder (the server refuses to start).

To try the dashboard before you have hardware, let the simulator pretend to
be a gateway with 5 nodes, then approve it on the dashboard. It can run on
any computer that reaches the server:

```sh
homesh keygen --out sim.key
homesh simulate --key sim.key --url http://myserver:8081 --nodes 5 --days 7 --follow
```

### 2. Flash the gateway

Tell the gateway where the server is: edit `firmware/.cargo/esp-config.toml`
and set `HOMESH_SERVER = "myserver.local:8081"`. You can use the computer's
IP address, its `.local` name, or a DNS name.

Wire the W5500 to the board first (see [The gateway](#the-gateway)), then
connect the board over USB. For a gateway over USB, skip the server address
and just flash the board, then plug it into the server's computer (see
[Gateway over USB](#gateway-over-usb)). Close `cargo run` first, so that the
server can open the port.

```sh
rustup target add riscv32imc-unknown-none-elf   # once
cargo install espflash --locked                  # once
cd firmware
cargo run --release
```

This builds the firmware, flashes it and shows the board's log. Look for
`homesh gateway …`, then `ip 192.168.…` and `gateway key 4bbd…`. If it says
`homesh node …` instead, it didn't find the W5500: check the wiring. Press
Ctrl+C to leave the log.

**"Permission denied" on the serial port** (Linux): add yourself to the
serial group, `dialout` on Debian/Ubuntu or `uucp` on Arch, then log out and
back in. Or, for now only: `sudo setfacl -m u:$USER:rw /dev/ttyACM0`. A
board with a CH340 chip shows up as `/dev/ttyUSB0` instead.

### 3. Approve the gateway

The dashboard shows **Waiting for approval: Gateway 4bbd…**. Check that the
start and end of the key match the `gateway key` line in the gateway's log,
then click **Approve**. The gateway's log shows `approved by the server`,
then `made a new network key`.

### 4. Flash and approve the nodes

Connect each node over USB and run the same command:

```sh
cargo run --release
```

The log starts with `homesh node aa:bb:cc:dd:ee:ff`, then `not paired: asking
to join`. The node has to be within radio range of the gateway or of a node
that has already joined. Within about 10 seconds the dashboard shows
**Device asking to join aa:bb:cc:dd:ee:ff**. Check the ID against the log,
then click **Approve**. The node gets the network key, restarts, and joins:
`parent …`, then `server has …` and `sent seq …`. Its readings appear on the
dashboard, including those it took while it waited. Unplug it and put it
where it belongs.

Approve only devices you just plugged in yourself. A device you don't
recognise could belong to a neighbour, or to someone trying to join your
network. Click **Ignore** instead.

### 5. Name your nodes

Nodes appear under their ID (like `a1b2c3d4e5f6`). To give one a name, write
it into a file on the server:

```sh
echo "Kitchen" | sudo -u homesh tee /var/lib/homesh/data/a1b2c3d4e5f6/name
echo "Freezer" | sudo -u homesh tee /var/lib/homesh/data/a1b2c3d4e5f6/probe1/name
```

## Using the dashboard

- Each node and each probe has a card with its latest reading. When there's
  no fresh value, the card says why:
  - `Not reaching the gateway`: nothing at all arrives from it.
  - `Connected, but sends no readings`: it hasn't got the time from a
    beacon yet (often a weak link).
  - `Connected, but no sensor answers`: readings arrive, but empty. Check
    the sensor's wiring.
  - `Stale`: a short gap, which usually catches up by itself.
- Click cards to add them to, or remove them from, the charts. You can compare
  up to 8 at once.
- Pick a time range above the charts. Pressure has its own chart, shown when a
  selected node has a pressure sensor.

The dashboard needs no internet, but it has no login either. Anyone on your
home network can see it, so don't expose it to the internet directly. To look
at it from outside, copy the data to a server you rent and run a read-only
copy there:

```sh
# on the home server, every 5 minutes (crontab)
*/5 * * * * rsync -a /var/lib/homesh/data/ vps:/var/lib/homesh/data/
# on the rented server
homesh serve --data /var/lib/homesh/data --read-only
```

## Where the data is

Everything is in the server's data folder, one folder per node:

```
data/a1b2c3d4e5f6/
  name               display name
  2026-12-03.tsv     one line per minute: time, °C, %RH[, hPa]
  probe1/            a probe, same format
```

The files are plain text, so you can open them in a spreadsheet, back them
up with any tool, or read them with a script.

## The console

Connect a board over USB and run `cargo run --release` (this also flashes
it), or use any serial terminal at 115200 baud. Then type a command and
press Enter:

| Command | What it shows or does |
|---|---|
| `stat` | Node or gateway, latest reading, sensors and probes found, memory use |
| `net` | On a node: which node it sends through, how far from the gateway, what the server has. On the gateway: Ethernet, time, what it received |
| `dump 20` | The last 20 stored entries |
| `help` | All commands |

## Testing without the network

Any board without a W5500 can stand in for the gateway for a while. On its
console, type:

```
gateway test
```

It restarts as a **test gateway**: it sends beacons and stands in for the
server, until you reset it or unplug it. You can check which nodes hear it,
how they link up through each other, the signal strength (`net` on each
node), and that readings arrive.

The board must have joined your network first (approved on the dashboard),
because the test gateway uses the network's key. It can't let new devices
join: that needs the real gateway and the dashboard.

Give it the time so nodes write time anchors:

```
time 1796342280      # the output of `date +%s` on your PC
beacon               # send a beacon now instead of waiting up to 10 s
net                  # time, beacons sent, frames heard
```

Readings arriving at the test gateway are printed on its serial output,
one line per node every few seconds, and acknowledged, but not stored:

```
aa:bb:cc:dd:ee:ff: 12 readings (seq 0..=14), latest t 1796342280: 21.43 °C 48.20 % 961.38 hPa
```

A node sends its whole history the first time (the test gateway has nothing
from it), then one reading a minute.

Nothing is lost. When the node moves to a real gateway it notices the change
and asks the real server what it has, so the server still gets every reading.

Two things to know:

- Nodes nearer to the test gateway than to the real one send to the test
  gateway while it is on. Their readings reach the server after you switch it
  off.
- After you reset or unplug the test gateway, its nodes take about 35
  seconds to move to the real gateway.

## Troubleshooting

| Symptom | Likely cause |
|---|---|
| `sensor: none` | SDA/SCL swapped, sensor on 5V, or a loose wire. Check the wiring, then unplug and replug the node. |
| `no sensor on I2C: nothing answers at any address` | Wiring: VCC on 3V3, GND, SDA on 6, SCL on 7 (swapped is the classic), header pins soldered to the sensor board (pushed through is not enough), CSB and SDO tied on a 6-pin board. |
| `no sensor on I2C: 0x76 answers with chip ID 0x…` | Wired fine, but a different chip than the board's label says (e.g. a BMP180 or BME680). The log names it. |
| Sensor found, then `AcknowledgeCheckFailed` | BME280/BMP280 with CSB or SDO unconnected. Tie CSB to 3V3 and SDO to GND, then unplug and replug the node. |
| Humidity always empty | The board carries a BMP280, which has no humidity. |
| Temperature a degree or two too high | The sensor is too close to the board. Move it away on wires. |
| Probe not found | Missing 4.7 kΩ resistor, data on the wrong pin, or a two-wire probe. |
| How far apart can boards be? | Typically 50–150 m in the open for a SuperMini, 10–30 m indoors through a few walls; some SuperMini batches much less. Measure: `net` on a node lists each device it hears with its signal; `rssi` prints it live while you walk the board around (on a laptop). Better than -80 dBm is comfortable; -90 is the limit. |
| Node never shows `parent` | Out of range of the gateway and of every other node. Move it, or add a node in between. |
| Gateway says `homesh node …` | It didn't find the W5500. Check the wiring (pins 0–5), then reset it. |
| USB gateway: nothing in the server's log after `looking for a gateway board` | The server can't open the port: no permission (see "Permission denied"), or `cargo run` / a serial terminal still has it open. A board with a CH340/CP2102 chip waits on the dashboard: click **Try it**. |
| USB gateway: `the board won't be the gateway: already a gateway` | It has a W5500, or it's a test gateway: unplug the W5500, or `reboot`. |
| Gateway: `waiting for approval on the dashboard` | Approve the gateway on the dashboard. |
| Gateway: `bad server signature: not the server this gateway knows` | The server's key changed (new `--secrets` folder?). Type `unpair yes` on the gateway's console, then approve it again. |
| Gateway log: `welcome to <node>: NoAck`, the node stays `not paired` | The node is approved and the gateway hears it, but the node doesn't hear the gateway: a one-sided link. Move the node closer to the gateway. On the node, `rssi` shows the gateway's signal as the node hears it. If it stays bad even 1–2 m away, the node's antenna is poor (some SuperMini batches). |
| Node keeps saying `not paired: asking to join` | Approve it on the dashboard. If it isn't listed, it's out of range of the gateway and of every node that has joined. |
| Moving a node to another homesh network | `unpair yes` on its console; it then asks to join again. |
| Can't type in the console | Fixed in current firmware. Reflash the node. |

## More

- [DESIGN.md](DESIGN.md): how it all works (radio, storage, protocol).
- [firmware/README.md](firmware/README.md): firmware details for developers.
- [server/README.md](server/README.md): server details for developers.

## License

MIT: see [LICENSE](LICENSE).
