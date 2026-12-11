# homesh — design

A home temperature/humidity network that keeps working without SD cards, without
Linux on the sensors, and without WiFi on the sensors.

## Goals

- **Plug and forget.** A node starts logging within seconds of getting power. No
  OS, no updates, no SD card.
- **No data loss.** Every node buffers its own readings in flash. Any component
  (gateway, server, internet, a router node) can be down for days; data catches
  up when it returns.
- **Arbitrary size.** Design target: 128 nodes, multi-hop (shed, garage).
- **Local first.** Everything works inside the home with no internet. A VPS holds
  a read-only mirror for access from outside.
- **One way, for now.** Data flows node → node → … → gateway. The only
  frames going the other way are the gateway's beacons (time, tree) and the
  ACKs that tell a node what the server has stored. Switching things (relay
  modules) was built once and taken out to keep the system small; see
  "Removed: relays and commands".
- **Simple, inspectable.** Plain text files on the server, a small protocol we
  fully own.

## Architecture

```
 [node]~~ESP-NOW~~[node]~~ESP-NOW~~[gateway]==Ethernet==[home server]--rsync-->[VPS]
 [node]~~ESP-NOW~~/                    |                      homesh serve          homesh serve --read-only
                                       |                      data/ (text files)    data/ (mirror)
                              root of the routing tree
```

| Component   | Hardware / software                                 | Role |
|-------------|------------------------------------------------------|------|
| Node        | ESP32-C3/C6 + SHT41 and/or BME280/BMP280, USB powered | Measure every minute, store in flash, route for others |
| Gateway     | ESP32-C3 + W5500 Ethernet, USB or PoE power (**no WiFi**) | Root of the mesh, bridge to the server; optionally measures, like a node |
| Home server | Any always-on Linux box in the home, Rust binary     | Store data as text files, serve dashboard |
| VPS         | Same Rust binary in `--read-only` mode               | Mirror for outside access |

All nodes run the **same firmware** and announce their capabilities
(`temp`, `hum`, `press`, `probes`). The gateway runs a separate firmware.

## Node

### Measuring and storage

- Read the sensors once per minute (I2C: SDA GPIO6, SCL GPIO7). Code:
  `common/src/sht4x.rs`, `common/src/bmx280.rs`.
- **Sensors are found, not configured.** At boot, hourly, and every minute
  while one fails or none answers, the node looks for an SHT4x (0x44) and a
  BME280/BMP280 (0x76, then 0x77; chip id 0x60 / 0x58 tells them apart, and
  its calibration is read then). The SHT4x, if present, gives temperature and
  humidity (it is the more accurate); otherwise the BMx280 does (a BMP280 has
  no humidity, stored as missing). A BMx280 also gives pressure, in the same
  reading entry. INFO `caps` say what was found.
- Everything is appended to a **log** in a raw flash ring (partition `homesh`,
  no filesystem): readings and time anchors. Flash is a *buffer*, the server is
  the source of truth. When the ring is full the oldest sector is overwritten.
- Every entry gets a per-node `seq`, strictly increasing over **all** entries
  (readings and anchors), never reset. The server therefore sees gaps in reading
  `seq`s where anchors were; gaps are normal.
- `seq` and `boot` are recovered from the log itself at power-up; nothing else is
  persisted. Code: `common/src/log.rs`, `common/src/entry.rs`.

Flash layout: 4 KiB sectors of 256 × 16-byte slots. Slot 0 is a sector header
(magic `HSL2`, first seq, boot, crc8); a sector without a valid header is ignored,
so leftover flash contents never look like data.

Entries don't store their seq: slot `n` of a sector holds seq `first seq + n − 1`
(entries are written strictly in order, one per slot). A slot torn by power loss
still uses up its seq, a gap that is never reused. Jumping ahead
(`ensure_next_seq`, after the flash was erased) starts a new sector. Entries
(little-endian):

| bytes  | field   | notes |
|--------|---------|-------|
| 0      | kind    | `0xA1` reading, `0xA2` time anchor, `0xA3` boot marker, `0xA5` probe temps, `0xA7` probe slot (see Probes); `0xA4` was relay state, now skipped if found |
| 1      | crc8    | over byte 0, bytes 2..16 and the entry's seq (u32, not stored); a torn write, or an entry read at the wrong position, fails it and is skipped |
| 2..4   | boot    | u16, +1 at every power-up |
| 4..8   | uptime  | u32, seconds since boot |
| 8..16  | payload | reading: temp i16 centi-°C, hum u16 centi-%RH, pressure u32 Pa; anchor: epoch u32; probes: four temps i16 centi-°C (slots 1–4); probe slot: ROM code bytes 0..7, slot u8. A missing value (sensor error, no such sensor, empty slot) is `i16::MIN`/`u16::MAX`/`u32::MAX` |

A 2 MiB partition on a 4 MB ESP32-C3 holds ~130k entries ≈ 90 days of
readings (one entry a minute, with or without pressure), or ≈ 45 days on a
node with probes (two entries a minute).

The previous format (magic `HSL1`, a seq stored in every entry, pressure and
probes 3–4 in entries of their own) is not read after an update, but its seq
and boot numbering is continued, so the server keeps accepting the node's data
and boot numbers are never reused.

- **Sensor placement:** the ESP32 heats itself. Sensor on a short lead or in a
  separately vented compartment of the case. Per-node calibration offsets live on
  the server (future).

### Probes (DS18B20)

Code: `common/src/onewire.rs` (1-Wire protocol, search, DS18B20; tested against
a bit-level simulation), `common/src/probes.rs` (slots),
`firmware/src/onewire_bus.rs` (GPIO timing).

- Up to 4 DS18B20 probes in parallel on GPIO10 (every node looks there; no
  setting), with a 4.7 kΩ pull-up, powered from 3V3. Temperature only, −55 to +125 °C, ±0.5 °C.
- **Slots.** Each probe has a 64-bit ROM code. The first time a node sees one,
  it gives it the lowest free slot (1–4) and logs a `0xA7` entry (ROM code +
  slot; the ROM's CRC byte is recomputed to fit it in the 8-byte payload).
  A probe keeps its slot when unplugged, so the server's "probe 2" series stays
  that probe. Only a fifth probe ever seen reuses a slot (the lowest whose probe
  is missing). The table is rebuilt from the log at boot and re-logged at boot
  and daily, so it never ages out of the ring.
- **Every minute:** start a conversion on all probes at once, measure the
  I2C sensors meanwhile, read each probe after 750 ms (CRC-checked, one retry), and
  log one `0xA5` entry with all four slots (empty slots as missing). A failed
  read is stored as missing. A probe that fails, and every hour regardless,
  triggers a new search, so probes can be plugged in while running.
- The power-on value 85.0 °C is treated as an error (a probe that browned out
  and never converted). A genuine 85.000 °C reads as missing.

### Time

Nodes have no RTC and may boot while the network is down, so they do **not** need
to know the time to record.

- Records carry `(boot, uptime)`.
- Whenever a node hears an authenticated beacon carrying the time, it appends a
  **time anchor** entry to the log: `uptime X of this boot == epoch T`. It repeats
  this about hourly while synced, so an anchor for a boot survives even when the
  ring overwrites the boot's first sector (any anchor of the same boot works, before
  or after the reading).
- When sending, the node converts each record to epoch time using its boot's
  anchor. Records from a boot that never got an anchor (booted, isolated, lost
  power before hearing the network) are sent as **untimed** with their raw
  `(boot_id, uptime_s)`; the server keeps them in a separate file.

The time source is the home server (via HTTP responses to the gateway), so time
works even with no internet.

## Radio network

### Why ESP-NOW and a custom tree

ESP-NOW gives connectionless 2.4 GHz frames (≤250 B payload) with no access point,
no DHCP, no IPs. We do **not** use ESP-NOW's peer encryption (limited to a handful
of peers) — all frames are broadcast or unicast without ESP-NOW encryption and we
do authentication/encryption ourselves.

Considered alternative: Thread (802.15.4, ESP32-C6/H2). Standard, self-healing,
IPv6 addressed — but requires ESP-IDF/OpenThread and a border router, and is a
large stack we would not fully understand. Revisit if the custom tree proves
unreliable.

### Topology: collection tree

Code: `common/src/tree.rs` (parent choice, routes; simulated in its tests),
`firmware/src/node.rs` (wiring), `firmware/src/radio.rs` (relaying).

Traffic is overwhelmingly node → gateway, so we build a tree rooted at the gateway
(like RPL / CTP), not a general mesh. With several gateways, each is the root
of its own tree (see "Several gateways").

- **Rounds.** Every 10 s the gateway broadcasts a BEACON starting a new round
  `(gateway, gateway boot, n)`, with `hops = 0`, `cost = 0` and the time. A node that gets a *new*
  round from its parent re-broadcasts its own BEACON for that round (after a
  random 20–820 ms delay) with `hops + 1`, its own path cost, the time, and its parent's address.
  So a round sweeps outward through the whole tree within seconds.
- **Choosing a parent.** Among neighbours heard above −90 dBm, the lowest
  **path cost** wins. Each link adds to the cost by its signal, averaged over
  the neighbour's beacons: 1 at −80 dBm or better, 2 down to −85, 3 below. So
  with good links cost = hops, and a strong two-hop path (1 + 1 = 2) beats a
  direct link at the edge of range (3). The current parent's link is judged
  3 dB louder than it is, so a signal hovering at a threshold doesn't make the
  node switch back and forth. At equal cost, a neighbour must be 8 dB louder to
  take over. A parent that lags 2+ rounds behind another neighbour is
  abandoned. `hops` is still carried for the dashboard and the 15-hop limit.
- **No loops.** A node ignores beacons with a round older than the newest it has
  seen of that gateway, and beacons whose parent is itself. Its descendants can only carry its
  round or older. In its own current round, it takes a parent only if that
  parent's cost is below the cost it announced for the round: a descendant
  got the round through it, so its cost is at least one more. (Costs move with
  the signal, so the round alone isn't enough: after losing its parent, a node
  could otherwise take a late beacon from its own grandchild.) A part of the tree cut
  off from the gateway receives no new rounds, so it stops beaconing and its
  nodes drop their parents after 35 s instead of circling. (Simulated in
  `tree.rs` tests, including random meshes with links failing and healing.)
- A node forgets a gateway's newest round after 60 s without a new one, so a
  gateway that counts from a lower boot number again is accepted.
- **Upward:** DATA/INFO go to the parent, which relays them unchanged (ttl − 1)
  to its parent. Forwarders check the tag first and drop duplicates.
- **Downward** (ACKs only): routes are learned from upward traffic
  ("storing mode"): if a frame from node 42 arrived via child 17, frames for 42
  go to 17. Entries expire after 15 minutes without traffic; nodes send INFO
  every 10 minutes, which keeps routes fresh. 128 routes per node, 160 at the
  gateway (least recently used are dropped first).

Load at 128 nodes: one beacon per node per 10 s (13 frames/s), plus a data burst
per node every few minutes, a few hops each, against a ~1 Mbps channel.

### Frame format

Code: `common/src/frame.rs` (format, crypto), `firmware/src/radio.rs` (ESP-NOW).

```
 offset size  field
 0      1     version (1)
 1      1     type
 2      1     ttl          decremented per hop, dropped at 0; starts at 16. NOT authenticated
 3      1     flags
 4      6     src          end-to-end source (sender's Wi-Fi station MAC)
 10     6     dst          end-to-end destination (000000000000 = gateway, FFFFFFFFFFFF = broadcast)
 16     2     boot         sender's boot number
 18     4     ctr          sender's frame counter within this boot, from 0
 22     n     payload      AES-128-CCM encrypted
 22+n   8     tag          CCM tag over header (AAD, with ttl zeroed) + payload
```

- One network-wide AES-128 key. Not in the firmware: the gateway makes it, and
  each node gets it by pairing (see "Pairing"). Kept in the `keys` partition.
- Nonce = `src ‖ boot ‖ ctr ‖ 0x00` (13 bytes). It must never repeat: `ctr` only
  grows within a boot, and every device writes a **boot marker** to its flash log
  before using the radio, so a boot number is never reused (the gateway keeps a
  log for this alone).
- The header is plaintext so forwarders can route without decrypting; it is
  authenticated except for `ttl`, which forwarders change.
- **Replay protection:** receivers keep the highest `(boot, ctr)` per `src`
  (least-recently-used table of 160) and drop anything not greater.
- Max payload: 250 − 30 = 220 B.
- All devices use Wi-Fi channel 1. Unicast frames use ESP-NOW peers (link-layer
  ACK + retries); the radio keeps at most 16 peers, evicting the least recently
  used. Beacons are broadcast.

Message types (payloads little-endian):

| type | name    | direction | payload |
|------|---------|-----------|---------|
| 1    | BEACON  | broadcast | hops u8, epoch u32 (0 = unknown), round: gateway boot u16 (bit 15 = test gateway) + n u16, parent [u8;6] (zero for the gateway), round's gateway [u8;6], path cost u8 (last; firmware without it ignores it, and a beacon without it counts as cost = hops) |
| 2    | DATA    | up        | flags u8 (bit 0 untimed), count u8, boot u16, then `count` × (seq u32, time u32, tag u8, values): tag 0 = main sensors (temp i16, hum u16), 4 = main sensors with pressure (temp i16, hum u16, Pa u32), 5 = probes (four temps i16, slots 1–4); 1–3 are unused. One record per reading or probe entry, in seq order. Records are 13 bytes (17 with pressure, and for probes); a frame holds as many as fit, at most 16. Timed: time = epoch. Untimed: time = uptime of `boot`. Up to 16 records |
| 3    | ACK     | down      | known u8, seq u32 — the server's `last_seq` for this node (known = 0: server has nothing) |
| 4    | INFO    | up        | fw [u8;3], caps u16 (bit 0 temp, bit 1 hum, bit 2 probes attached, bit 4 pressure; bit 3 and bits 8..12 were relay settings, now unused), hops u8, parent [u8;6], parent rssi i8, uptime u32, probe mask u8, then a ROM code [u8;8] per set bit: the probes attached now, by slot |
| 5    | —       | retired   | was CMD (relays, see "Removed: relays and commands"); receivers ignore it |
| 6    | JOINREQ | up        | node [u8;6], X25519 key [u8;32]: a paired node passes on a new device's plaintext JOIN |
| 7    | JOINOK  | down      | node [u8;6], sealed network key [u8;56]: to the node that passed the JOIN on, which hands it over as a plaintext WELCOME |

**Plaintext pairing frames.** A device without the network key can't seal or
open frames, so it uses these, told apart by the first byte (0x50, where a
sealed frame has its version, 1): `0x50, 1, X25519 key [u8;32]` = JOIN
(broadcast), `0x50, 2, to [u8;6], sealed key [u8;56]` = WELCOME. Nothing in
them is secret: the network key in a WELCOME is sealed to the JOIN's key.
Nothing in them is trusted either (see "Pairing").
| 0x80+| —       | reserved  | future: OTA, radio bridge |

### Reliable delivery

Code: `common/src/uplink.rs`, `firmware/src/node.rs`.

- At boot a node doesn't know what the server has. It sends INFO (every 30 s
  until answered); the gateway forwards it to the server and answers with ACK.
- Then the node sends readings with `seq > acked`, oldest first, up to 4 frames
  (72 readings) per burst, and waits for the ACK (resend after 20 s).
- The ACK is **end-to-end**: the gateway only sends it after the server confirmed
  the write. So "acked" means "on the server's disk". Duplicates are harmless
  (server dedupes by `seq`).
- Readings of the current boot wait until the node has the time (first beacon).
  Readings of an older boot that never got the time are sent untimed.
- If an ACK says the server has a `seq` the node hasn't reached (the node's flash
  was erased), the node continues numbering above it.
- Catching up after an outage: 72 readings per round trip, one round trip per 5 s
  radio tick at best: about 2 minutes per day of backlog, ~3 hours for a full
  90-day buffer.
- Forwarders do not store other nodes' data; if a path breaks, the source simply
  keeps buffering and resends after re-parenting.

## Pairing

Code: `common/src/pairing.rs` (sealing), `common/src/keys.rs` (flash
record), `firmware/src/node.rs` (`pair_task`, passing JOINs on),
`firmware/src/gateway.rs`, `server/src/pairing.rs`.

No secrets are in the firmware image, so one binary can be built and flashed
by anyone. Each device keeps its keys in its own flash sector (`keys`
partition). The gateway is the root of trust. The person approving on the
dashboard decides who joins.

Why not let devices agree on a key among themselves? Without a trust anchor,
any device (an attacker's, a neighbour's homesh) could agree a key too.
Agreement only stops passive listeners. And merging groups that formed
apart is hard to get right.

**Gateway, first boot (W5500 found):**
1. Makes its Ed25519 signing key and stores it. Logs the public key.
2. POSTs as usual. The server answers 403 to a correctly signed request from
   an unknown key, and lists the key on the dashboard. Once approved, it is
   appended to `secrets/authorized_keys`.
3. Pins the server's key from the first signed response
   (`X-Homesh-Server-Key`, trust on first use). After that, only that key is
   believed.
4. Without a network key it sends `"need_key": true`. If the server has a
   backup, it returns it sealed to the gateway (`"net_key"`): a replacement
   gateway restores the network, and no node needs to pair again. Otherwise
   (`"has_key": false`) the gateway makes a new key and backs it up
   (`"backup"`, sealed to the server).
5. Starts the radio once it has the network key.

**Node without the network key:**
1. Makes a fresh X25519 key pair per boot. Broadcasts a plaintext JOIN with
   its public key every 10 s. Measures and logs as usual meanwhile.
2. The gateway hears it directly, or a paired neighbour passes it on as
   JOINREQ. The gateway lists the device in each POST (`"joins"`); the
   server shows it on the dashboard.
3. Once approved, the server returns it in `"approved"`. The gateway seals
   the network key to the JOIN's key and sends a WELCOME: itself, or as a
   JOINOK to the neighbour, which hands it over. It repeats at most every
   10 s while the device keeps asking.
4. The device opens it, stores the key, and restarts as a node. When its
   first INFO or readings reach the server, its approval is used up. If it
   ever asks again, it needs a new approval.

**Sealing** (`pairing::seal`): X25519 between a fresh ephemeral key and the
recipient's key, then SHA-256 of the shared secret and both public keys as
the AES-128-CCM key. The result is ephemeral public key, ciphertext and tag:
56 bytes. The gateway and the server use their Ed25519 keys converted to
X25519.

**What it protects against, and what not:**
- A listener can't get the network key, neither from pairing nor from the
  backup (sealed on the way to the server).
- No device joins without a click on the dashboard. A neighbour's homesh
  doesn't merge with yours.
- A device that answers a new node's JOIN first can hand it a key of its own.
  The node then joins that network, and its readings never reach your
  dashboard (you'd notice). The WELCOME is not authenticated: the node has
  nothing to check it against.
- First contact between gateway and server is trusted: someone on the LAN who
  answers the gateway's very first request could pose as the server.
- The dashboard has no login. Anyone on the home network can approve, which
  is the same trust as seeing the data. The approval endpoints take JSON
  only, so a web page elsewhere can't trigger them, and the read-only mirror
  has none.
- A stolen node holds the network key, so it can inject readings over the
  radio. It does not hold any key that lets it talk to the server.

**Forgetting:** `unpair yes` on the console erases the keys sector. A node
asks to join again. A gateway makes a new signing key (approve it again) and
restores the network key from the backup.

## Gateway

Code: `firmware/src/gateway.rs`; role choice in `firmware/src/main.rs`.

- **One firmware image for every device.** At boot, after the log's boot
  marker and before the radio starts, a device probes for a W5500 on the
  gateway pins (it gives up in about 0.1 s when there is none). If one answers,
  the device is the gateway; otherwise it is a node, until the server greets
  it over USB (see "USB gateway"). Nothing else differs:
  sensors, log and console are the same everywhere, and the image holds no
  keys (see "Pairing").
  - Cost: both roles' code and static RAM in every image (about 1 MB of the
    1.9 MB app partition, 162 KB static RAM).
- **Hardware: ESP32-C3 + W5500 SPI Ethernet module.** Same chip and toolchain
  as the nodes; Ethernet only, no Wi-Fi network, so ESP-NOW has the radio to
  itself.
  - Pins: SCK 4, MISO 5, MOSI 0, CS 1, INT 2, RST 3. They avoid the sensor
    pins (I2C 6/7, probes 10), the LED (8), the BOOT button (9) and UART0
    (20/21), so a gateway board can carry sensors too. GPIO2 is a strapping
    pin, and INT idles high, which suits it. Nodes must keep these pins free,
    since every device probes them.
  - Rejected: Olimex ESP32-POE (and similar ESP32 + LAN8720 boards that take
    the 50 MHz Ethernet clock from the ESP32's APLL). esp-hal documents that
    APLL clock as unstable while the radio is in use, which a gateway always
    does.
- **Own sensors (optional).** The gateway measures with the node's code
  (`firmware/src/sensing.rs`) into its own flash log: readings, probe slots,
  time anchors (from the server's time, hourly). It is a node to the server,
  id = its MAC, INFO with `hops: 0` and no parent, but it needs no radio or
  ACK frames for itself:
  - Each POST carries its INFO until the server has answered, then every
    10 minutes, plus up to 4 frames (72 readings) past what the server has.
  - The response's `acks` entry for its own id is what the server has now.
    A failed POST changes nothing; the same readings go in the next one.
  - Minutes in which no sensor gave a value are not logged. A gateway that
    never had sensors sends nothing for itself. One that had them, or has
    readings left from an earlier boot, keeps going.
  - As a test gateway (radio only), it keeps measuring and logging. The
    readings go out once a server is reached.
- **Power: any 5 V USB supply, or optionally PoE** through an 802.3af splitter
  (PoE in, Ethernet + 5 V USB out). The firmware doesn't care which. PoE is
  just convenient:
  - The gateway is the root of the radio tree, so where it sits decides
    coverage: ideally central and high (ceiling, top of a shelf, attic), and
    such spots often have no outlet. With PoE one cable brings both data and
    power.
  - If the switch is on a UPS, the gateway rides through power cuts with it
    (nodes buffer anyway, so this is a small bonus).
  - It costs a PoE switch port or an injector, plus the splitter. With an
    outlet nearby, a USB charger and a plain cable do the same job.
- Gets an IP by DHCP. Finds the server by the build-time setting
  `HOMESH_SERVER` (`firmware/.cargo/esp-config.toml`): an IP, a `.local` name
  (mDNS), or a DNS name.
- **Always initiates** connections to the server (the server never needs to
  locate the gateway).
- Every 2 s it POSTs what it has collected (DATA and INFO, max 24 frames
  waiting; beyond that frames are dropped and nodes resend), then sends an ACK
  to each node in the batch. A failed POST drops the batch: nodes resend.
- Even with nothing to send it POSTs every 20 s: that refreshes the time and
  shows the server is reachable, which it needs before it beacons (see
  "Several gateways").
- Has an Ed25519 keypair, made on its first boot. The server approves its
  public key (see "Pairing").
- Takes the time from the server's responses and puts it in its BEACONs (every
  10 s); nodes pass it down the tree with each round.
- **Testing aids.** On the console of a gateway, `time <epoch>` sets the
  beacons' time by hand (until the server's replaces it) and `beacon` starts a
  round at once.
- **Test gateway (radio only).** `gateway test` on the console of a device
  without a W5500 restarts it as a gateway without Ethernet, until the next
  reset. The request survives the software reset in RTC memory (a magic
  value, cleared at boot), not a power cut. It beacons and stands in for the
  server, ACKing what arrives (from seq 0, as a server with nothing would)
  and printing it, storing nothing. So range, tree formation and the whole
  node → gateway path can be tested on a bare board.
  - Its rounds set `Round::TEST` (bit 15 of the round's gateway boot).
  - Each node remembers the round boot its ACK came through. When its parent's
    round shows another boot, it drops the ACK and asks again with INFO.
    Without this, a node coming from a test gateway would send only what is
    newer than the test gateway's ACK, and since the server keeps only seqs
    above its `last_seq`, it would never get what came before.
  - The same rule makes nodes re-ask after a real gateway reboots, or when
    they move to another gateway (harmless).
  - A test gateway is one more gateway (see "Several gateways"): nodes nearer
    to it than to a real one send to it. Their readings reach the server
    after it stops, when they move to a real gateway (after PARENT_TIMEOUT,
    35 s), which asks the server again.
  - It always beacons: it has no server to lose.

## Several gateways

Code: `common/src/tree.rs` (simulated in its tests, including random meshes
with gateways switching on and off), `firmware/src/gateway.rs` (`online`).

Usually there is one gateway, but nothing stops a second:
- A W5500 gateway, and a board plugged into the server's computer, which the
  server finds and makes a USB gateway (`--usb auto` is the default).
- Two W5500 boards: a spare left on, a replacement set up before the old one
  is unplugged, or a module left on a node.
- A test gateway next to a real one.

Neighbouring homesh networks don't count: their frames are sealed with
another network key and are ignored.

**What works anyway:**
- No reading is lost or stored twice. A node sends to "the gateway" (dst
  000000000000), which is whatever root its tree leads to. The server keeps
  only `seq > last_seq`, and the ACK a node gets is the server's `last_seq`,
  whichever gateway carries it. A node that moves to another gateway asks the
  server again (it remembers which gateway and boot its ACK came through), so
  at worst it resends a little.
- Both gateways have the same network key (the server's backup), so both can
  hear and seal everything. Both may WELCOME a joining device, with the same
  key.
- The server takes uploads from both, one at a time (write lock).

**The rules that make it work:**
1. **Each round names its gateway**, and rounds of different gateways aren't
   ordered. Before, rounds were ordered by gateway boot number, so the
   gateway that had rebooted more often won every node that could hear it,
   even through many hops. Two gateways at the same boot number (two new
   boards, both at boot 3) mixed unrelated round counters, and nodes could
   flip between them. Now a node keeps the newest round of each gateway it
   hears (up to 4), and picks its parent by path cost to any gateway, with
   the same 8 dB rule at equal cost. So each node uses its nearest gateway, and
   two gateways give more range.
   - Loop freedom holds across trees. A node passes on only rounds of the
     gateway its parent leads to, and does so at once. A neighbour sending
     another gateway's round is therefore not in this node's subtree.
     Switching to it can't make a loop.
   - The lag rule (leave a parent 2+ rounds behind) applies only within one
     gateway's tree, where rounds can be compared.
2. **A gateway beacons only while the server accepts its uploads.** It POSTs
   at least every 20 s, even with nothing to send, and stops beaconing when
   the last accepted POST is more than 60 s old. That covers a gateway not
   yet approved on the dashboard, a gateway whose Ethernet, server or USB
   cable is down, and a server that changed its key. Its nodes time out
   their parent (35 s) and move to another gateway if they hear one. When it
   is back, nodes nearer to it return at the next round. Before this, a
   gateway that couldn't deliver kept nodes from a working one. They kept
   their readings in flash, so nothing was lost, but nothing reached the
   dashboard either. With only one gateway, stopping changes nothing: nodes
   wait for it either way.
   - A test gateway always beacons. The console's `beacon` and `time` send
     one even while paused, for testing.
   - `net` on the gateway shows when beacons are paused.

**Costs:**
- One more POST every 20 s while nothing else is sent (it was one every 10
  minutes), and 6 more bytes in each beacon.
- A gateway sends no beacons after it starts until its first accepted POST,
  usually a few seconds after DHCP (or after its approval).
- Beacon format changed: nodes and gateways must run the same firmware (the
  old beacon is too short and is ignored).

## USB gateway

Code: `firmware/src/usb.rs`, `server/src/usb.rs`.

A gateway without a W5500: the board is plugged into the server's computer,
and the server talks to it over a serial port: the C3's own USB
(USB-Serial-JTAG, SuperMini-style boards), or UART0 behind a board's
USB-serial chip (CH340, CP2102). The firmware listens on both and answers
through the logger, which writes to whichever has a host.

- **Finding it** (`--usb auto`, the default). Every 3 s the server lists
  serial ports, and considers only those with USB ID 303a:1001 (the C3's
  built-in USB). It never opens other devices: opening a port can reset an
  Arduino or a 3D printer, and holding it locks out Zigbee2MQTT or a UPS
  monitor. It opens a candidate, greets it, and lets go if no homesh board
  answers within 2 s. It doesn't try that port again for 30 s (10 s if the
  port was busy). While it has a gateway it greets no other port, so a
  second board can be flashed on the same computer. `--usb <port>` uses one
  port; `--usb off` doesn't look (the read-only mirror never does).
- **Boards with a USB-serial chip** (CH340, CH9102, CP210x, FTDI) aren't
  greeted unasked: the same chips are in Zigbee sticks and many other
  devices, and greeting one means opening it (stealing bytes from whatever
  else reads it, maybe resetting it) and writing to it. How many there are
  says nothing about what they are. `auto` lists them on the dashboard
  instead (`usb` in `/api/pending`). "Try it" (`POST /api/usb/try`) greets
  the port once. If a homesh board answers, its socket is remembered in
  `secrets/usb-sockets`: the chip's USB ID plus its `/dev/serial/by-path`
  name (the physical USB socket; these chips mostly have no serial number,
  so that's all that tells two apart). A remembered socket is greeted like
  a built-in port. If what's there doesn't answer as a homesh board for 5
  minutes (greeted every 30 s), the socket is forgotten and offered again.
  A board that's starting up or being reflashed keeps its place. That costs
  about ten greetings to whatever replaced the board. "Ignore" hides a port until it's unplugged.
- **DTR and RTS.** On both kinds, the lines drive the chip's reset and boot
  pin, and RTS without DTR holds it in reset. Opening a port raises both; the
  server releases RTS first, then DTR, so opening it never resets the board.
- Risk: any homesh board plugged into the server's computer while there's no
  gateway becomes one. If it already joined as a node, it has the network
  key and starts beaconing, but nothing it carries is stored until its key
  is approved on the dashboard. Nodes that move to it keep their readings
  and resend them later. Plugging in needs physical access to the server
  anyway.

- The port also carries the board's log and console. Protocol messages are
  whole lines starting with `@@homesh `. The console doesn't echo lines
  starting with `@`, and the server passes the other lines to its log
  (warnings and errors only).
- The server sends `@@homesh hello` every 5 s. A node answers `hello
  restarting as the gateway` and does a software reset with a flag in RTC
  memory, like `gateway test`. As the USB gateway it answers `hello gateway`.
  A W5500 or test gateway refuses. A power-up clears the flag: the board
  starts as a node and is greeted again within 5 s.
- Each `POST /ingest` becomes `@@homesh req <i> <n> <chunk>` lines: the
  gateway key, the signature and the body, separated by spaces, cut into
  1 KB chunks. Each line is printed whole, so log lines can come between
  chunks but never inside one. A missing chunk drops the request; the
  gateway retries as after a failed POST.
- The server runs the request through the same `/ingest` handler (same
  signature check, approval and pairing), and answers `@@homesh res <status>
  <signature> <server key> <body>` (`-` for a missing header). The gateway
  checks it exactly as an HTTP response: server signature, pinned key, nonce.
- Why not let the server trust the cable and skip the signatures? One code
  path for both gateways, and nothing changes if the board is later moved
  to Ethernet. The cost is a few hundred bytes per request.
- Cost: the radio tree's root is wherever the server is.

## Server ↔ gateway protocol (HTTP)

### `POST /ingest`

Headers:

- `X-Homesh-Key`: gateway public key, hex (32 bytes)
- `X-Homesh-Signature`: Ed25519 signature of the raw request body, hex (64 bytes)

The key must be listed in the server's authorized keys file. A correctly signed
request from an unknown key gets 403 and waits on the dashboard for approval.
Replaying a captured request changes nothing: ingest is idempotent (dedup by
`seq`).

Every response to the gateway is signed the other way: header
`X-Homesh-Signature` is the server key's Ed25519 signature over the exact
response body, and the body echoes the request's `nonce` (16 random bytes, hex).
Header `X-Homesh-Server-Key` carries the server's public key. The gateway pins
it from the first signed response and ignores any response that fails either
check. So nobody on the LAN can pose as
the server: no fake ACKs (which would make nodes skip readings).

Body:

```json
{
  "nonce": "000102030405060708090a0b0c0d0e0f",
  "nodes": [
    {
      "id": "a1b2c3d4e5f6",
      "info": { "fw": "0.1.0", "caps": ["temp", "hum", "press", "probes"], "parent": "0a0b0c0d0e0f", "hops": 2,
                "rssi": -61, "uptime": 3600, "probes": { "1": "28-0a1b2c3d4e5f" } },
      "records": [
        { "seq": 1002, "t": 1764770400, "temp": 21.53, "hum": 45.2, "press": 1013.25 },
        { "seq": 1003, "t": 1764770400, "probes": { "1": -18.06, "2": null } },
        { "seq": 1004, "boot": 7, "up": 120, "temp": 21.50, "hum": 45.1 }
      ]
    }
  ]
}
```

- `info` is optional. A record with `t` is timed; without `t` it must have
  `boot`/`up` and is stored as untimed.
- `temp`/`hum` may be `null` (sensor error).
- A record with `probes` (slot → °C) is a probe record: each non-null value goes
  to that probe's series; nulls (failed read, empty slot) are not stored. Its
  `info.probes` lists the probes attached now (ROM codes as Linux prints them).
- `press` (hPa, two decimals) comes only from nodes with a pressure sensor,
  and is left out when the read failed.
- Pairing fields (see "Pairing"), all optional: `"joins": ["<id>", …]`
  (devices asking to join), `"need_key": true` (the gateway has no network
  key), `"backup": "<hex>"` (the network key sealed to the server, 56 bytes).
- Records for a node must be in increasing `seq` order. The server accepts records
  with `seq > last_seq` and ignores the rest. Gaps are normal (anchors use seqs
  too; the ring may also have overwritten data that never reached the server).

Response:

```json
{ "time": 1764770460, "acks": { "a1b2c3d4e5f6": 1002 }, "nonce": "000102030405060708090a0b0c0d0e0f" }
```

`time` is the server's clock (gateway time sync). `acks` is the per-node
`last_seq` after the write; the gateway turns these into ACK frames.
Pairing: `"approved": ["<id>", …]` (those of the request's `joins` approved on
the dashboard), `"has_key"` (whether the server holds the network key backup),
`"net_key": "<hex>"` (the backup sealed to the gateway, when it sent
`need_key`).

## Server storage (plain files)

```
data/
  <node_id>/
    name                 # user-editable display name, one line ("Kitchen")
    info.json            # last INFO from the node + last_seen (server-written)
    last_seq             # one number; highest seq written
    2026-12-03.tsv       # UTC day: "epoch<TAB>temp<TAB>hum" per line, plus
                         # "<TAB>press" (hPa) on nodes with a pressure sensor
    untimed.tsv          # "seq<TAB>boot<TAB>uptime_s<TAB>temp<TAB>hum[<TAB>press]"
    probe1/              # DS18B20 in slot 1 (up to probe4/)
      name               # display name ("Freezer")
      2026-12-03.tsv     # same columns as above, hum empty
      untimed.tsv
```

- One file per node per UTC day: small, trivially range-queried, and rsync only
  transfers today's files.
- Write order: append records (fsync) → then atomically replace `last_seq`. A crash
  in between can only duplicate a batch on resend, never lose one. (Readers
  tolerate duplicate timestamps.)
- Missing value = empty field.

## Server HTTP API (dashboard)

- `GET /` — dashboard (single HTML file, embedded in the binary, no external
  scripts — works offline).
- `GET /api/nodes` — all nodes with name, info, last_seq, `last_seen` (when
  anything last arrived), latest reading (with or without values),
  `last_value` (when the newest reading with a value was taken, last 3 days),
  and `probes`: `[{"slot": 1, "name": "Freezer", "rom": "28-…", "latest":
  {...}, "last_value": …}]` (every slot with stored data or attached now).
  The dashboard tells from these why a card has no fresh values, with the
  same limits as the server's log (`watch.rs`).
- `GET /api/series?node=<id>[&probe=<slot>]&from=<epoch>&to=<epoch>&points=<n>` —
  readings of a node or one of its probes in a range, averaged into at most
  `points` buckets. Columnar JSON: `{ "step": 60, "t": [...], "temp": [...], "hum": [...] }`.

- `GET /api/pending` — gateways and devices waiting for approval, and
  USB-serial ports that might be a gateway board:
  `{"gateways": [{"id", "first", "last"}], "nodes": [...],
  "usb": [{"port", "name", "chip", "status"}]}`.
- `POST /api/approve`, `POST /api/dismiss` — body `{"kind": "gateway"|"node",
  "id": "…"}` (dismiss also takes `"usb"` with the port as id), JSON only.
- `POST /api/usb/try` — body `{"port": "/dev/ttyUSB0"}`: greet that port
  once (see "USB gateway"). JSON only. None of these on the read-only mirror.

The server logs nodes that go quiet (nothing for 15 min: a node that reaches
the gateway sends its status every 10 min at least), come back, and catch up
(a reading from the last 3 min arrives); nodes that reach the gateway but
whose readings have had no value for 10 min (no sensor answers); and nodes
that send their status but no readings for 20 min (no time yet). The
gateway's own entry, which has no status without sensors, isn't counted for
the last one. `server/src/watch.rs`, in memory; at start, each node on disk
counts from its `last_seen`.

There is no login, so keep the home server off the internet; the VPS mirror
is the one to expose.

Secrets live in `--secrets` (default `secrets/`, never under `--data`):
`server.key` (made on first start), `authorized_keys`, `approved_nodes`,
`net.key` (the backup).

## Deployment

- Server binary: one static file (`cargo build --release --target
  x86_64-unknown-linux-musl`: no glibc version to match, no OpenSSL or
  libudev), installed as `/usr/local/bin/homesh`.
- Home server: a systemd service (written by `server/install.sh`) running `homesh serve
  --data /var/lib/homesh/data --secrets /var/lib/homesh/secrets` as user
  `homesh`, with `StateDirectory=homesh` (systemd makes `/var/lib/homesh` and
  owns it to the user) and `SupplementaryGroups=dialout` (USB gateway). A
  gateway over USB is found by itself; `--usb off` with a W5500 gateway.
  Logs go to journald.
- VPS: cron on the home server: `rsync -a /var/lib/homesh/data/ vps:/var/lib/homesh/data/`;
  VPS runs `homesh serve --data /var/lib/homesh/data --read-only`. The VPS
  mirror never accepts writes. Secrets never leave the home server.

## Future

- **OTA:** firmware relayed by the gateway over ESP-NOW in chunks (slow, fine), or
  nodes temporarily joining WiFi.
- **Rollups:** hourly-average files if year-long all-node views get slow.
- **Calibration offsets** per node on the server.
- **Radio bridge (someday):** a node with a BK4819 / VHF-UHF radio that talks FSK to a
  Quansheng UV-K5 with custom firmware, mapping short text commands (`T 42`,
  `R 42 0 OFF`) to server queries (and, if relays come back, desired-state
  changes) over the mesh. On
  amateur bands encryption is not allowed: plaintext + HMAC with a counter. Message
  type range 0x80+ is reserved.

## Phases

1. **Single node** (done, untested on hardware): sensor, flash ring, seq/boot/anchors,
   serial console. `common/` + `firmware/`.
2. **Rust server** (done): `/ingest`, files, `last_seq`, API, dashboard, read-only mode,
   simulator that plays a fake gateway.
3. **Gateway + one node** (done, untested on hardware): ESP-NOW frames, crypto,
   end-to-end ACKs, time sync.
4. **Multi-hop** (done, untested on hardware): rounds, parent selection, relaying,
   downward routes.
5. **Commands** (built, then removed): desired state, signed `/commands` long
   poll, relay firmware, dashboard switches. See "Removed: relays and commands".
5b. **Probes** (done, untested on hardware): up to 4 DS18B20 per node, each its
   own series and card.
6. VPS mirror, OTA, cases.

## Removed: relays and commands

Nodes could once switch up to 4 relay modules from the dashboard. It worked
end to end (untested on hardware) and was taken out to keep the system one-way
and small. This is how it was built, so it can be brought back. Apart from the
ACK, everything here is gone from the code; the frame type (5), the flash entry
kind (`0xA4`) and the INFO caps bits stay retired, so old devices and old flash
contents can't be misread.

### Desired state, not imperative commands

1. The dashboard flips a switch (`POST /api/relay {"node", "relay": 0, "on": true}`).
   Under the server's write lock, the server writes the node's `desired` file
   with a new `version`: a 16-bit counter that skips 0 ("never set") and the
   version the node last reported as applied, since versions can collide if
   the file was lost.
2. The gateway's long poll (`GET /commands`, below) wakes up and returns every
   node whose desired `version` differs from its last reported `applied`. The
   gateway sends each one a CMD frame down the tree.
3. The node sets its outputs, logs a relay-state entry (`0xA4`) to flash, and
   answers with an INFO carrying `relays` (actual outputs) and `applied`.
   A CMD repeating the applied version only triggers another INFO.
4. The gateway posts that INFO within 2 s. The server sees `applied == version`
   and stops listing the node. Until then the dashboard shows "switching on…"
   and polls `/api/nodes` every 2 s, for up to 90 s.

Lost frames, duplicates and reboots were harmless. Every poll answer listed
everything unconfirmed, so a command went out again about every 25 s until
confirmed. The node reported its state in the INFO it sends at boot. CMD frames
were sealed and replay-checked like every other frame.

### Node

- **Pins:** relays 1–4 on GPIO 0, 1, 3, 4. On the SuperMini these are not
  strapping, sensor, USB or boot-UART pins, and probes use GPIO10. The node
  took them as `Flex` pins (`firmware/src/relays.rs`). Relays beyond the
  configured count were left floating (output disabled). To switch without
  a glitch, each pin's level was set before its output was enabled.
- **Settings** were how many relays (0–4) and whether a module switches on with
  a low or a high input. Until they were set the pins floated, so nothing was
  driven before the node knew what was attached. They were stored as one byte,
  `RelayConfig::to_byte`: bit 7 = set (0 = not configured), bit 3 = active
  high, bits 0..2 = count.
- **Flash entry `0xA4`:** version u16 (the desired-state version it was set
  from), state u8 (bit i = relay i on), settings u8. At power-up the last one in
  the log was applied before the radio started. That way lights came back as
  they were after a power cut, even with the server down. The entry was
  re-written daily so the ring never overwrote it.
- **Console:** `relays <1-4> <low|high>` and `relays off` changed the settings
  on the bench. They kept the current version, so a later dashboard change
  still won. `net` showed the relays with their pins and which were on. `dump`
  printed `0xA4` entries as `S` lines.
- The radio task owned the relays. Console changes reached it through a
  1-slot channel, and every change sent a fresh INFO.

### Frames

- **CMD (type 5, down):** version u16, relays u8 (bit i = relay i on),
  settings u8 (`to_byte`, or 0 = keep the node's settings). It was routed like
  the ACK, using the downward routes learned from upward traffic.
- **INFO additions:** after `uptime u32` came relays u8 (actual outputs) and
  applied u16 (the version they were set from), followed by the probe mask.
  caps bit 3 meant the relays are active high, and caps bits 8..12 held the
  relay count.

### Gateway

`commands_task` ran next to the upload loop on its own TCP socket. It
long-polled `GET /commands?after=<cursor>&wait=25&nonce=<hex>` with a
40 s timeout, retrying after 10 s on errors. Commands went to the radio task
through a 16-slot channel, and the radio task sent each as a CMD via the
learned route (or straight to the node if the route had expired).

### Server ↔ gateway: `GET /commands`

The gateway signed it like ingest, except the signature covered the string
`GET <path?query>` exactly as sent, so the query couldn't be altered. It was a
long poll. If nothing had changed since `after` (the cursor from the previous
response), the server held the request up to `wait` seconds (max 60) or until
a desired state changed (a `tokio::sync::watch` counter bumped by every
change). Without `after` it answered at once. Answers were signed and echoed
the nonce, like the ingest response:

```json
{ "cursor": 12, "nonce": "…", "commands": [ { "node": "a1b2c3d4e5f6", "version": 8, "relays": 1, "config": 130 } ] }
```

`relays` was a bitmask. `config` was the settings byte, or 0 to keep the
node's. The firmware parsed this with `ingest::parse_commands`, a small
allocation-free parser.

Ingest carried the node's state in `info`: `"caps": [..., "relay:2"]`,
`"relays": [true, false]`, `"applied": 7`, `"relay_active": "low"|"high"`.

### Server storage and API

- `data/<node>/desired`, written atomically by the server:

  ```
  version=8
  relays=on,off
  config=2,low        # only once settings were changed from the dashboard
  ```

  A first change started from what the node reported (its `applied` version and
  `relays`), so nothing else changed.
- `POST /api/relay {"node", "relay", "on"}` changed one relay's desired state.
  `POST /api/relay-config {"node", "count", "active": "low"|"high"}` changed
  the settings. Both went through the same desired-state file and versioning,
  and both answered `{"desired": {"version", "relays", "config"}}`. With new
  settings, new relays started off and existing ones kept their state. Both
  routes existed only on the home server, never in `--read-only` mode. They
  required `Content-Type: application/json`, which a page on another site
  can't send without a CORS preflight, and the server allowed none. There was
  no login: anyone who could reach the home server (LAN or VPN) could switch
  relays.
- `/api/nodes` included each node's `desired`.

### Dashboard and simulator

- **Dashboard:** a node card with relays showed one switch per relay, with
  "switching on/off…" until the node confirmed. Its footer had "N relays, on
  when low · change", which opened count and polarity selects. In read-only
  mode the card showed "On"/"Off" text instead of switches.
- **Simulator:** with `--follow`, the simulator long-polled `/commands` like a
  gateway. Fake node `…03` had 2 active-low relays and confirmed each command
  with an INFO after 300 ms.

### Bringing it back

Bringing it back means re-adding: the CMD type, the INFO fields, the `0xA4`
entry, the relay pins and console command, the gateway poll, and the server
endpoints and file. Downward routes and the ACK are still in place, and CMD
used them unchanged. Reuse the retired numbers (type 5, kind `0xA4`, caps bits)
for the same meaning, or pick new ones if the formats change.
