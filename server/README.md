# homesh server

Accepts signed readings from the gateway, stores them as plain text files, and
serves the dashboard. See `../DESIGN.md` for the protocol and file layout.

```sh
cargo build --release

# home server. --secrets (default ./secrets) holds the server's key (made on
# first start), the approved gateways and devices, and the network key
# backup: keep it private, backed up, and outside --data.
./target/release/homesh serve --data data --secrets secrets --listen 0.0.0.0:8081

# a gateway plugged into this computer by USB is found by itself (it greets
# only ESP32-C3 USB ports, 303a:1001). A board with a USB-serial chip (CH340,
# CP2102) waits on the dashboard for "Try it" (its socket is then remembered
# in <secrets>/usb-sockets), or give its port. `homesh ports` lists them.
./target/release/homesh serve --data data --secrets secrets --usb /dev/ttyACM0
./target/release/homesh serve --data data --secrets secrets --usb /dev/serial/by-id/usb-1a86_USB_Serial-if00-port0
./target/release/homesh serve --data data --secrets secrets --usb off

# VPS mirror (data rsync'd from home; no writes accepted, no approvals)
./target/release/homesh serve --data data --read-only

# no hardware yet? pretend to be a gateway (approve it on the dashboard):
# 7 days of history, then live.
./target/release/homesh keygen --out sim.key
./target/release/homesh simulate --key sim.key --nodes 5 --days 7 --follow
```

A new gateway (any correctly signed request from an unknown key) and a device
asking to join wait on the dashboard until approved (`GET /api/pending`,
`POST /api/approve`, `POST /api/dismiss`; JSON bodies only). Approving a
gateway appends its key to `secrets/authorized_keys`.

Name a node by writing its display name into `data/<node_id>/name`, and a
DS18B20 probe into `data/<node_id>/probe<N>/name`. Each probe is its own card
and line on the temperature chart. The simulator's node `02cafe000000` has two
probes (a freezer and a hot-water pipe).

To install on a server: build a static binary, copy it and `install.sh`
there, and run the script. It puts the binary in `/usr/local/bin`, data and
secrets in `/var/lib/homesh`, and sets up a systemd service (see "Start the
server" in `../README.md`, and `./install.sh --help`):

```sh
cargo build --release --target x86_64-unknown-linux-musl
scp target/x86_64-unknown-linux-musl/release/homesh install.sh myserver:/tmp/
ssh -t myserver 'cd /tmp && sudo ./install.sh homesh'
```

Mirror to the VPS from cron, e.g. every 5 minutes:

```
*/5 * * * * rsync -a /var/lib/homesh/data/ vps:/var/lib/homesh/data/
```
