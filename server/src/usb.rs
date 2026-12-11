//! The USB gateway: a homesh board plugged into this computer, without a
//! W5500. Its requests come over the serial port instead of HTTP, and go
//! through the same `/ingest` handler (signatures, approval, pairing).
//! See DESIGN.md, "USB gateway", and `firmware/src/usb.rs` for the protocol.
//!
//! By default (`--usb auto`) the server looks for the board itself: it greets
//! only ports with the ESP32-C3's built-in USB (Espressif 303a:1001), lets go
//! of any that don't answer within 2 s, and stops looking while it has a
//! gateway. Other serial devices aren't opened unasked. A port behind a
//! USB-serial chip (CH340, CP2102: the same chips as Zigbee sticks) waits on
//! the dashboard for someone to click "Try it"; once a homesh board answers
//! there, that USB socket is remembered and greeted like the built-in kind.
//!
//! The port also carries the board's log; its warnings go to ours.

use std::collections::{BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::http::Request;
use serde::Serialize;
use tokio::sync::mpsc as tmpsc;
use tower::ServiceExt;

use crate::web::{KEY_HEADER, SERVER_KEY_HEADER, SIG_HEADER};

const PREFIX: &str = "@@homesh ";
const HELLO_EVERY: Duration = Duration::from_secs(5);
/// Largest request we reassemble (the board's own limit is about 32 KiB).
const MAX_REQUEST: usize = 64 * 1024;
/// The ESP32-C3's built-in USB serial (USB-Serial-JTAG).
const ESPRESSIF_VID: u16 = 0x303a;
const USB_SERIAL_JTAG_PID: u16 = 0x1001;
/// Auto: how long a board has to answer a greeting, how often to look for new
/// ports, and how long to leave alone a port that didn't answer (another
/// Espressif device) or couldn't be opened (busy, e.g. being flashed).
const PROBE_WAIT: Duration = Duration::from_secs(2);
const SCAN_EVERY: Duration = Duration::from_secs(3);
const QUIET_RETRY: Duration = Duration::from_secs(30);
const BUSY_RETRY: Duration = Duration::from_secs(10);
/// A remembered socket is forgotten only after it has been plugged in and
/// silent this long (greeted every 30 s meanwhile): a board that's starting
/// up, or still on old firmware for a moment, keeps its place.
const FORGET_AFTER: Duration = Duration::from_secs(5 * 60);

/// `--usb`: find the board, or use one port.
#[derive(Clone, Debug, PartialEq)]
pub enum Mode {
    Auto,
    Off,
    Port(String),
}

impl std::str::FromStr for Mode {
    type Err = std::convert::Infallible;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s {
            "auto" => Mode::Auto,
            "off" | "none" => Mode::Off,
            p => Mode::Port(p.into()),
        })
    }
}

enum Event {
    Line(String),
    Closed,
}

/// An open port: lines read, lines to write (each on its own thread).
struct Conn {
    lines: tmpsc::UnboundedReceiver<Event>,
    out: mpsc::Sender<String>,
}

impl Conn {
    async fn open(path: &str) -> serialport::Result<Conn> {
        let p = path.to_owned();
        let port = tokio::task::spawn_blocking(move || open(&p))
            .await
            .map_err(|e| serialport::Error::new(serialport::ErrorKind::Unknown, e.to_string()))??;
        let reader = port.try_clone()?;
        let (ev_tx, lines) = tmpsc::unbounded_channel();
        std::thread::spawn(move || read_lines(reader, ev_tx));
        let (out, out_rx) = mpsc::channel::<String>();
        std::thread::spawn(move || write_lines(port, out_rx));
        Ok(Conn { lines, out })
    }

    fn send(&self, line: String) -> bool {
        self.out.send(line).is_ok()
    }

    /// The next line, or None once the port is gone.
    async fn line(&mut self) -> Option<String> {
        match self.lines.recv().await {
            Some(Event::Line(l)) => Some(l),
            _ => None,
        }
    }
}

/// The protocol message in a line, if any. A board's console may have printed
/// its prompt (`> `) just before, on the same line.
fn message(line: &str) -> Option<&str> {
    line.find(PREFIX).map(|i| &line[i + PREFIX.len()..])
}

/// Talk to the gateway board on USB until the server stops. `secrets`: where
/// auto mode remembers the USB sockets of boards tried from the dashboard.
pub async fn run(
    mode: Mode,
    router: Router,
    panel: std::sync::Arc<Panel>,
    secrets: Option<PathBuf>,
) {
    match mode {
        Mode::Off => {}
        Mode::Port(path) => one_port(&path, &router).await,
        Mode::Auto => {
            auto(
                &router,
                &panel,
                Sockets::load(secrets.map(|d| d.join(SOCKETS_FILE))),
            )
            .await
        }
    }
}

/// Ports behind a USB-serial chip that auto mode saw but won't open unasked.
/// Shared with the dashboard, which lists them with "Try it" and "Ignore".
#[derive(Default)]
pub struct Panel {
    offers: Mutex<Vec<Offer>>,
    /// To auto mode: ports to try. None unless auto mode is running.
    tries: Mutex<Option<tmpsc::UnboundedSender<String>>>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Offer {
    /// The port to open, e.g. /dev/ttyUSB0.
    pub port: String,
    /// Its /dev/serial/by-id name, for `--usb`.
    pub name: String,
    pub chip: &'static str,
    /// What happened when it was last tried.
    pub status: Option<String>,
    #[serde(skip)]
    socket: String,
    #[serde(skip)]
    dismissed: bool,
}

impl Panel {
    /// What the dashboard shows.
    pub fn list(&self) -> Vec<Offer> {
        self.offers
            .lock()
            .unwrap()
            .iter()
            .filter(|o| !o.dismissed)
            .cloned()
            .collect()
    }

    /// "Try it": greet this port once.
    pub fn try_port(&self, port: &str) -> Result<(), &'static str> {
        let mut offers = self.offers.lock().unwrap();
        let o = offers
            .iter_mut()
            .find(|o| o.port == port && !o.dismissed)
            .ok_or("no such port waiting")?;
        let tries = self.tries.lock().unwrap();
        tries
            .as_ref()
            .ok_or("the server isn't looking for USB boards")?
            .send(port.into())
            .map_err(|_| "the USB task stopped")?;
        o.status = Some("Trying…".into());
        Ok(())
    }

    /// "Ignore": hide it until it's unplugged.
    pub fn dismiss(&self, port: &str) {
        self.offers
            .lock()
            .unwrap()
            .iter_mut()
            .filter(|o| o.port == port)
            .for_each(|o| o.dismissed = true);
    }

    fn connect(&self) -> tmpsc::UnboundedReceiver<String> {
        let (tx, rx) = tmpsc::unbounded_channel();
        *self.tries.lock().unwrap() = Some(tx);
        rx
    }

    /// The ports there are now; what we knew of those still there is kept.
    fn sync(&self, now: Vec<Offer>) {
        let mut offers = self.offers.lock().unwrap();
        let old = std::mem::take(&mut *offers);
        *offers = now
            .into_iter()
            .map(|n| {
                match old
                    .iter()
                    .find(|o| o.port == n.port && o.socket == n.socket)
                {
                    Some(o) => Offer {
                        status: o.status.clone(),
                        dismissed: o.dismissed,
                        ..n
                    },
                    None => n,
                }
            })
            .collect();
    }

    fn set_status(&self, port: &str, status: String) {
        self.offers
            .lock()
            .unwrap()
            .iter_mut()
            .filter(|o| o.port == port)
            .for_each(|o| o.status = Some(status.clone()));
    }
}

const SOCKETS_FILE: &str = "usb-sockets";

/// USB sockets (plus the chip's USB ID) where a homesh board answered after
/// "Try it", one per line in the secrets folder. Greeted unasked from then on;
/// forgotten if what's there stops answering as a homesh board.
struct Sockets {
    file: Option<PathBuf>,
    set: BTreeSet<String>,
}

impl Sockets {
    fn load(file: Option<PathBuf>) -> Sockets {
        let set = file
            .as_deref()
            .and_then(|f| std::fs::read_to_string(f).ok())
            .map(|t| {
                t.lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty() && !l.starts_with('#'))
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();
        Sockets { file, set }
    }

    fn has(&self, socket: &str) -> bool {
        self.set.contains(socket)
    }

    fn add(&mut self, socket: &str) {
        if self.set.insert(socket.into()) {
            self.save();
        }
    }

    fn remove(&mut self, socket: &str) {
        if self.set.remove(socket) {
            self.save();
        }
    }

    fn save(&self) {
        let Some(file) = &self.file else { return };
        let mut text = String::from(
            "# USB sockets where a homesh gateway board answered (\"Try it\" on the dashboard)\n",
        );
        self.set.iter().for_each(|s| text += &format!("{s}\n"));
        let tmp = file.with_extension("tmp");
        if let Err(e) = std::fs::write(&tmp, text).and_then(|_| std::fs::rename(&tmp, file)) {
            tracing::error!("USB: can't save {}: {e}", file.display());
        }
    }
}

/// `--usb <port>`: keep greeting that port, reopening it whenever it goes away.
async fn one_port(path: &str, router: &Router) {
    let mut told_missing = false;
    loop {
        match Conn::open(path).await {
            Ok(conn) => {
                told_missing = false;
                tracing::info!(port = path, "USB: port open, greeting the board");
                session(conn, router, false).await;
                tracing::warn!(port = path, "USB: port closed (board unplugged?)");
            }
            Err(e) if !told_missing => {
                told_missing = true;
                tracing::warn!(
                    port = path,
                    "USB: can't open the port ({e}); retrying until it appears"
                );
            }
            Err(_) => {}
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// `--usb auto`: look for a homesh board on Espressif USB ports, and on
/// remembered sockets; offer other USB-serial chips on the dashboard.
async fn auto(router: &Router, panel: &Panel, mut known: Sockets) {
    tracing::info!("USB: looking for a gateway board plugged in here (--usb off to stop)");
    let mut tries = panel.connect();
    // Ports to leave alone until then.
    let mut later: HashMap<String, Instant> = HashMap::new();
    // What we last said about each port, so the log says it once.
    let mut told: HashMap<String, &'static str> = HashMap::new();
    fn tell(
        told: &mut HashMap<String, &'static str>,
        path: &str,
        what: &'static str,
        msg: &dyn Fn(),
    ) {
        if told.get(path) != Some(&what) {
            told.insert(path.to_owned(), what);
            msg();
        }
    }
    // While it's the gateway, nothing else is offered or tried.
    async fn serve(
        conn: Conn,
        path: &str,
        router: &Router,
        panel: &Panel,
        tries: &mut tmpsc::UnboundedReceiver<String>,
    ) {
        panel.sync(Vec::new());
        session(conn, router, true).await;
        tracing::warn!(port = %path, "USB: the gateway board went away");
        while tries.try_recv().is_ok() {}
    }
    let mut asked: Option<String> = None;
    // Remembered sockets whose device hasn't answered: since when.
    let mut quiet_since: HashMap<String, Instant> = HashMap::new();
    loop {
        // "Try it" on the dashboard.
        if let Some(path) = asked.take()
            && let Some(chip) = serial_chips().into_iter().find(|c| c.path == path)
        {
            tracing::info!(port = %path, "USB: trying the {} port, as asked on the dashboard", chip.chip);
            match probe(&path).await {
                Ok(Some(conn)) => {
                    tracing::info!(port = %path, "USB: found a homesh board; this USB socket is greeted from now on");
                    known.add(&chip.socket);
                    serve(conn, &path, router, panel, &mut tries).await;
                    told.clear();
                    continue; // rescan now: it may come back (it does after restarting)
                }
                Ok(None) => panel.set_status(
                    &path,
                    "No homesh board answered: other firmware, homesh firmware from before this, \
                     or a board that is already a gateway."
                        .into(),
                ),
                Err(e) => panel.set_status(&path, format!("Can't open the port: {e}")),
            }
        }

        let chips = serial_chips();
        let mut ports = candidates();
        let mut offers = Vec::new();
        for c in &chips {
            if known.has(&c.socket) {
                ports.push(c.path.clone());
                continue;
            }
            tell(&mut told, &c.path, "chip", &|| {
                tracing::info!(
                    port = %c.path,
                    "USB: a {} USB-serial chip is plugged in; not opening it unasked, since Zigbee and \
                     other sticks use these chips too. If it's a homesh board: \"Try it\" on the dashboard, \
                     or --usb {}",
                    c.chip,
                    c.name
                )
            });
            offers.push(Offer {
                port: c.path.clone(),
                name: c.name.clone(),
                chip: c.chip,
                status: None,
                socket: c.socket.clone(),
                dismissed: false,
            });
        }
        panel.sync(offers);
        quiet_since.retain(|socket, _| chips.iter().any(|c| &c.socket == socket));
        later.retain(|p, _| ports.contains(p));
        told.retain(|p, _| ports.contains(p) || chips.iter().any(|c| &c.path == p));
        for path in ports {
            if later.get(&path).is_some_and(|t| *t > Instant::now()) {
                continue;
            }
            let remembered = chips.iter().find(|c| c.path == path);
            tell(&mut told, &path, "seen", &|| match remembered {
                Some(_) => {
                    tracing::info!(port = %path, "USB: a board is in a remembered USB socket: greeting it")
                }
                None => {
                    tracing::info!(port = %path, "USB: an ESP32-C3 board is plugged in: greeting it")
                }
            });
            match probe(&path).await {
                Ok(Some(conn)) => {
                    tracing::info!(port = %path, "USB: found a homesh board");
                    if let Some(c) = remembered {
                        quiet_since.remove(&c.socket);
                    }
                    serve(conn, &path, router, panel, &mut tries).await;
                    later.remove(&path);
                    told.remove(&path);
                    break; // rescan now: it may come back (it does after restarting)
                }
                Ok(None) if let Some(c) = remembered => {
                    let since = *quiet_since
                        .entry(c.socket.clone())
                        .or_insert_with(Instant::now);
                    if since.elapsed() >= FORGET_AFTER {
                        tracing::warn!(
                            port = %path,
                            "USB: what's in this remembered USB socket hasn't answered as a homesh board \
                             for 5 minutes: forgetting the socket (it's offered on the dashboard again)"
                        );
                        known.remove(&c.socket);
                        quiet_since.remove(&c.socket);
                        told.remove(&path);
                    } else {
                        tell(&mut told, &path, "quiet", &|| {
                            tracing::warn!(
                                port = %path,
                                "USB: the board in a remembered USB socket didn't answer (starting up, or \
                                 other firmware?); trying again every 30 s, forgetting the socket after 5 min"
                            )
                        });
                        later.insert(path, Instant::now() + QUIET_RETRY);
                    }
                }
                Ok(None) => {
                    tell(&mut told, &path, "quiet", &|| {
                        tracing::warn!(
                            port = %path,
                            "USB: the board didn't answer as a homesh board (other firmware, or homesh \
                             firmware from before the USB gateway?); trying again every 30 s"
                        )
                    });
                    later.insert(path, Instant::now() + QUIET_RETRY);
                }
                Err(e) => {
                    tell(&mut told, &path, "busy", &|| {
                        tracing::warn!(
                            port = %path,
                            "USB: can't open the port ({e}): no permission (the server's user needs the \
                             serial group, dialout), or another program has it open; trying again every 10 s"
                        )
                    });
                    later.insert(path, Instant::now() + BUSY_RETRY);
                }
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(SCAN_EVERY) => {}
            Some(p) = tries.recv() => asked = Some(p),
        }
    }
}

/// `homesh ports`: the USB serial ports, and whether `--usb auto` greets them.
pub fn print_ports() {
    let mut ports = match serialport::available_ports() {
        Ok(p) => p,
        Err(e) => return println!("can't list serial ports: {e}"),
    };
    ports.sort_by(|a, b| a.port_name.cmp(&b.port_name));
    let greeted = candidates();
    let mut other = 0;
    for p in ports {
        let serialport::SerialPortType::UsbPort(u) = &p.port_type else {
            other += 1;
            continue;
        };
        let name = format!(
            "{} {}",
            u.manufacturer.as_deref().unwrap_or(""),
            u.product.as_deref().unwrap_or("")
        );
        let mark = if greeted.contains(&p.port_name) {
            "greeted (ESP32-C3 built-in USB)".to_owned()
        } else if let Some(chip) = serial_chip(u.vid, u.pid) {
            format!(
                "offered on the dashboard ({chip} USB-serial chip), or --usb {}",
                stable_name(&p.port_name)
            )
        } else {
            "ignored".to_owned()
        };
        println!(
            "{:<14} {:04x}:{:04x}  {:<36} {mark}",
            p.port_name,
            u.vid,
            u.pid,
            name.trim()
        );
    }
    if greeted.is_empty() {
        println!("no ESP32-C3 built-in USB port (303a:1001): nothing for --usb auto to greet");
    }
    if other > 0 {
        println!("({other} other serial ports, not USB)");
    }
}

/// The USB-serial chips found on ESP32 dev boards (and on many other things).
fn serial_chip(vid: u16, pid: u16) -> Option<&'static str> {
    match (vid, pid) {
        (0x1a86, 0x55d4) => Some("CH9102"),
        (0x1a86, _) => Some("CH340"),
        (0x10c4, 0xea60) => Some("CP210x"),
        (0x0403, _) => Some("FTDI"),
        _ => None,
    }
}

/// A port behind a USB-serial chip.
struct Chip {
    path: String,
    chip: &'static str,
    /// For `--usb`: the /dev/serial/by-id name, which survives replugging.
    name: String,
    /// The physical USB socket and the chip's USB ID: what's remembered.
    socket: String,
}

fn serial_chips() -> Vec<Chip> {
    serialport::available_ports()
        .unwrap_or_default()
        .into_iter()
        .filter(|p| !p.port_name.starts_with("/dev/tty."))
        .filter_map(|p| match &p.port_type {
            serialport::SerialPortType::UsbPort(u) => serial_chip(u.vid, u.pid).map(|chip| Chip {
                name: stable_name(&p.port_name),
                socket: format!(
                    "{:04x}:{:04x} {}",
                    u.vid,
                    u.pid,
                    link_in(Path::new("/dev/serial/by-path"), &p.port_name)
                        .unwrap_or_else(|| p.port_name.clone())
                ),
                path: p.port_name,
                chip,
            }),
            _ => None,
        })
        .collect()
}

/// A name for the port that survives replugging (ttyUSB0 may come back as
/// ttyUSB1): its /dev/serial/by-id link, if there is one.
fn stable_name(path: &str) -> String {
    link_in(Path::new("/dev/serial/by-id"), path).unwrap_or_else(|| path.to_owned())
}

/// The link in `dir` that points at `path`.
fn link_in(dir: &Path, path: &str) -> Option<String> {
    let target = std::fs::canonicalize(path).ok()?;
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .find(|l| std::fs::canonicalize(l).ok().as_ref() == Some(&target))
        .map(|l| l.display().to_string())
}

/// Serial ports of ESP32-C3-style built-in USB.
fn candidates() -> Vec<String> {
    let mut ports: Vec<String> = serialport::available_ports()
        .unwrap_or_default()
        .into_iter()
        .filter(|p| {
            matches!(&p.port_type, serialport::SerialPortType::UsbPort(u)
                if u.vid == ESPRESSIF_VID && u.pid == USB_SERIAL_JTAG_PID)
        })
        // macOS lists each port twice: use the call-out device.
        .filter(|p| !p.port_name.starts_with("/dev/tty."))
        .map(|p| p.port_name)
        .collect();
    ports.sort();
    ports
}

/// Greet the board on `path`. Some(conn) if it's a homesh board willing to be
/// the gateway; None (port released) if nothing answers or it refuses.
async fn probe(path: &str) -> serialport::Result<Option<Conn>> {
    let mut conn = Conn::open(path).await?;
    if !conn.send(format!("{PREFIX}hello")) {
        return Ok(None);
    }
    let deadline = tokio::time::Instant::now() + PROBE_WAIT;
    loop {
        let Ok(Some(line)) = tokio::time::timeout_at(deadline, conn.line()).await else {
            return Ok(None);
        };
        let Some(reply) = message(&line).and_then(|m| m.strip_prefix("hello ")) else {
            continue;
        };
        if let Some(why) = reply.strip_prefix("no: ") {
            tracing::warn!(
                port = path,
                "USB: a homesh board here won't be the gateway: {why}"
            );
            return Ok(None);
        }
        if reply.starts_with("restarting") {
            tracing::info!(port = path, "USB: the board is restarting as the gateway");
        }
        return Ok(Some(conn));
    }
}

/// Serve the board until the port closes. `leave_if_refused`: auto mode lets
/// go of a board that stops being willing (e.g. restarted with a W5500).
async fn session(mut conn: Conn, router: &Router, leave_if_refused: bool) {
    let mut hello = tokio::time::interval(HELLO_EVERY);
    let mut chunks: Vec<String> = Vec::new();
    let mut state = String::new();
    loop {
        let line = tokio::select! {
            _ = hello.tick() => {
                if !conn.send(format!("{PREFIX}hello")) {
                    return;
                }
                continue;
            }
            l = conn.line() => match l {
                Some(l) => l,
                None => return,
            },
        };
        let Some(msg) = message(&line) else {
            device_log(&line);
            continue;
        };
        let (kind, rest) = msg.split_once(' ').unwrap_or((msg, ""));
        match kind {
            "hello" => {
                if rest != state {
                    match rest {
                        "gateway" => tracing::info!("USB: the board is the gateway"),
                        r if r.starts_with("restarting") => {
                            tracing::info!("USB: the board is restarting as the gateway")
                        }
                        r => {
                            tracing::warn!(
                                "USB: the board won't be the gateway: {}",
                                r.strip_prefix("no: ").unwrap_or(r)
                            );
                            if leave_if_refused {
                                return;
                            }
                        }
                    }
                    state = rest.into();
                }
            }
            "req" => {
                let Some(body) = reassemble(&mut chunks, rest) else {
                    continue;
                };
                let res = answer(router, &body).await;
                if !conn.send(res) {
                    return;
                }
            }
            _ => {}
        }
    }
}

fn open(path: &str) -> serialport::Result<Box<dyn serialport::SerialPort>> {
    let mut port = serialport::new(path, 115_200)
        .timeout(Duration::from_millis(500))
        .open()?;
    // DTR and RTS drive the chip's boot pin and reset (on the C3's built-in
    // USB, and through the auto-reset transistors of boards with a USB-serial
    // chip): RTS alone holds it in reset. Opening raised both; release RTS
    // first so it is never alone, then DTR, as espflash's monitor does.
    let _ = port.write_request_to_send(false);
    let _ = port.write_data_terminal_ready(false);
    Ok(port)
}

/// Collect `<i> <n> <chunk>`; returns the whole message after the last.
fn reassemble(chunks: &mut Vec<String>, rest: &str) -> Option<String> {
    let mut it = rest.splitn(3, ' ');
    let i: usize = it.next()?.parse().ok()?;
    let n: usize = it.next()?.parse().ok()?;
    let chunk = it.next().unwrap_or("");
    if i == 0 {
        chunks.clear();
    }
    if i != chunks.len()
        || chunks.iter().map(String::len).sum::<usize>() + chunk.len() > MAX_REQUEST
    {
        // A chunk went missing (or the board restarted mid-request): drop it.
        chunks.clear();
        return None;
    }
    chunks.push(chunk.into());
    if chunks.len() < n {
        return None;
    }
    Some(std::mem::take(chunks).concat())
}

/// Run `<key> <sig> <body>` through `/ingest`; the `res` line to send back.
async fn answer(router: &Router, msg: &str) -> String {
    let mut parts = msg.splitn(3, ' ');
    let (key, sig, body) = (
        parts.next().unwrap_or(""),
        parts.next().unwrap_or(""),
        parts.next().unwrap_or(""),
    );
    let req = Request::post("/ingest")
        .header(KEY_HEADER, key)
        .header(SIG_HEADER, sig)
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()));
    let res = match req {
        Ok(req) => router.clone().oneshot(req).await,
        Err(_) => return format!("{PREFIX}res 400 - - {{\"error\":\"malformed request\"}}"),
    };
    let Ok(res) = res;
    let status = res.status().as_u16();
    let (sig, key) = {
        let header = |n: &str| {
            res.headers()
                .get(n)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("-")
                .to_owned()
        };
        (header(SIG_HEADER), header(SERVER_KEY_HEADER))
    };
    let bytes = axum::body::to_bytes(res.into_body(), MAX_REQUEST)
        .await
        .unwrap_or_default();
    // JSON from serde has no newlines; error texts might.
    let body = String::from_utf8_lossy(&bytes).replace(['\r', '\n'], " ");
    if status != 200 {
        tracing::debug!(status, "USB: /ingest answered {body}");
    }
    format!("{PREFIX}res {status} {sig} {key} {body}")
}

fn device_log(line: &str) {
    // Drop colour codes for our log.
    let mut clean = String::with_capacity(line.len());
    let mut esc = false;
    for c in line.chars() {
        match (esc, c) {
            (_, '\x1b') => esc = true,
            (true, 'm') => esc = false,
            (true, _) => {}
            (false, c) => clean.push(c),
        }
    }
    let clean = clean.trim();
    if clean.is_empty() || clean == ">" {
        return;
    }
    if clean.starts_with("WARN") || clean.starts_with("ERROR") {
        tracing::warn!("board: {clean}");
    } else {
        tracing::debug!("board: {clean}");
    }
}

fn read_lines(port: Box<dyn serialport::SerialPort>, tx: tmpsc::UnboundedSender<Event>) {
    let mut r = BufReader::new(port);
    let mut buf = Vec::new();
    loop {
        match r.read_until(b'\n', &mut buf) {
            Ok(0) => break,
            Ok(_) if buf.ends_with(b"\n") => {
                // Keep trailing spaces: a request chunk may end in one.
                let line = String::from_utf8_lossy(&buf)
                    .trim_end_matches(['\r', '\n'])
                    .to_owned();
                buf.clear();
                if tx.send(Event::Line(line)).is_err() {
                    return;
                }
            }
            // A partial line: keep it and read on.
            Ok(_) => {}
            // Nobody listens any more (probe let go): close the port.
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut && tx.is_closed() => return,
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {}
            Err(_) => break,
        }
        if buf.len() > 2 * MAX_REQUEST {
            buf.clear();
        }
    }
    let _ = tx.send(Event::Closed);
}

fn write_lines(mut port: Box<dyn serialport::SerialPort>, rx: mpsc::Receiver<String>) {
    for line in rx {
        // The board's console reads a byte at a time; one write is fine.
        if port
            .write_all(line.as_bytes())
            .and_then(|_| port.write_all(b"\n"))
            .and_then(|_| port.flush())
            .is_err()
        {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offer(port: &str, socket: &str) -> Offer {
        Offer {
            port: port.into(),
            name: port.into(),
            chip: "CH340",
            status: None,
            socket: socket.into(),
            dismissed: false,
        }
    }

    #[tokio::test]
    async fn try_it_and_ignore() {
        let panel = Panel::default();
        panel.sync(vec![
            offer("/dev/ttyUSB0", "1a86:7523 a"),
            offer("/dev/ttyUSB1", "10c4:ea60 b"),
        ]);
        // Not looking (--usb off or a port): nothing to try with.
        assert!(panel.try_port("/dev/ttyUSB0").is_err());
        let mut tries = panel.connect();
        assert!(
            panel.try_port("/dev/ttyACM9").is_err(),
            "only ports on offer"
        );
        panel.try_port("/dev/ttyUSB0").unwrap();
        assert_eq!(tries.try_recv().unwrap(), "/dev/ttyUSB0");
        assert_eq!(panel.list()[0].status.as_deref(), Some("Trying…"));

        // What's known of a port survives a rescan; a dismissed port stays hidden
        // and can't be tried.
        panel.dismiss("/dev/ttyUSB1");
        panel.sync(vec![
            offer("/dev/ttyUSB0", "1a86:7523 a"),
            offer("/dev/ttyUSB1", "10c4:ea60 b"),
        ]);
        let l = panel.list();
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].status.as_deref(), Some("Trying…"));
        assert!(panel.try_port("/dev/ttyUSB1").is_err());

        // Unplugged and plugged back in: offered again, fresh.
        panel.sync(vec![]);
        panel.sync(vec![
            offer("/dev/ttyUSB0", "1a86:7523 a"),
            offer("/dev/ttyUSB1", "10c4:ea60 b"),
        ]);
        assert_eq!(panel.list().len(), 2);
        assert!(panel.list().iter().all(|o| o.status.is_none()));

        // Another device at the same name is a new offer.
        panel.try_port("/dev/ttyUSB0").unwrap();
        panel.sync(vec![offer("/dev/ttyUSB0", "1a86:7523 c")]);
        assert_eq!(panel.list()[0].status, None);
    }

    #[test]
    fn sockets_are_remembered() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(SOCKETS_FILE);
        let mut s = Sockets::load(Some(file.clone()));
        assert!(!s.has("1a86:7523 /dev/serial/by-path/x"));
        s.add("1a86:7523 /dev/serial/by-path/x");
        s.add("10c4:ea60 /dev/serial/by-path/y");
        let mut s = Sockets::load(Some(file.clone()));
        assert!(
            s.has("1a86:7523 /dev/serial/by-path/x") && s.has("10c4:ea60 /dev/serial/by-path/y")
        );
        s.remove("1a86:7523 /dev/serial/by-path/x");
        let s = Sockets::load(Some(file));
        assert!(
            !s.has("1a86:7523 /dev/serial/by-path/x") && s.has("10c4:ea60 /dev/serial/by-path/y")
        );
        // Read-only mirror: nothing on disk.
        let mut s = Sockets::load(None);
        s.add("a");
        assert!(s.has("a"));
    }

    #[tokio::test]
    async fn dashboard_lists_and_tries_usb_ports() {
        use http_body_util::BodyExt;
        let (_dir, router, _) = crate::web::tests::setup(false);
        let res = router
            .clone()
            .oneshot(Request::get("/api/pending").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let v: serde_json::Value =
            serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert!(
            v["usb"].as_array().unwrap().is_empty() && v["gateways"].is_array(),
            "{v}"
        );
        let req = Request::post("/api/usb/try")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"port":"/dev/ttyUSB0"}"#))
            .unwrap();
        let res = router.oneshot(req).await.unwrap();
        assert_eq!(res.status(), 400, "nothing on offer");
    }

    #[tokio::test]
    async fn request_over_usb() {
        use ed25519_dalek::{Signer, SigningKey, Verifier};
        let (_dir, router, sk) = crate::web::tests::setup(false);
        let t = crate::web::now();
        let body = format!(
            r#"{{"nonce":"00","nodes":[{{"id":"a1b2c3d4e5f6","records":[{{"seq":5,"t":{t},"temp":21.5,"hum":40}}]}}]}}"#
        );
        let msg = format!(
            "{} {} {body}",
            hex::encode(sk.verifying_key().to_bytes()),
            hex::encode(sk.sign(body.as_bytes()).to_bytes())
        );
        // As the board sends it: in chunks that may end in a space.
        let mut c = Vec::new();
        let (a, b) = msg.split_at(msg.find(' ').unwrap() + 1);
        assert_eq!(reassemble(&mut c, &format!("0 2 {a}")), None);
        let whole = reassemble(&mut c, &format!("1 2 {b}")).unwrap();
        let res = answer(&router, &whole).await;
        let mut p = res.strip_prefix(PREFIX).unwrap().splitn(5, ' ');
        assert_eq!(p.next(), Some("res"));
        assert_eq!(p.next(), Some("200"));
        let sig = hex::decode(p.next().unwrap()).unwrap();
        let key = SigningKey::from_bytes(&crate::web::tests::SERVER_SECRET).verifying_key();
        assert_eq!(p.next(), Some(hex::encode(key.to_bytes()).as_str()));
        let body = p.next().unwrap();
        key.verify(
            body.as_bytes(),
            &ed25519_dalek::Signature::from_slice(&sig).unwrap(),
        )
        .unwrap();
        assert!(body.contains(r#""a1b2c3d4e5f6":5"#), "{body}");

        // A bad signature is refused, as over HTTP.
        let res = answer(&router, &whole.replacen(' ', " 00", 1)).await;
        assert!(res.starts_with(&format!("{PREFIX}res 401 - - ")), "{res}");
    }

    #[test]
    fn chunks() {
        let mut c = Vec::new();
        assert_eq!(reassemble(&mut c, "0 1 abc"), Some("abc".into()));
        assert_eq!(reassemble(&mut c, "0 2 ab"), None);
        assert_eq!(reassemble(&mut c, "1 2 cd"), Some("abcd".into()));
        // A missing chunk drops the request; the next one starts fresh.
        assert_eq!(reassemble(&mut c, "0 3 ab"), None);
        assert_eq!(reassemble(&mut c, "2 3 ef"), None);
        assert_eq!(reassemble(&mut c, "1 3 cd"), None);
        assert_eq!(reassemble(&mut c, "0 1 x"), Some("x".into()));
    }

    #[test]
    fn prompt_before_message() {
        assert_eq!(message("> @@homesh hello gateway"), Some("hello gateway"));
        assert_eq!(message("@@homesh req 0 1 x"), Some("req 0 1 x"));
        assert_eq!(message("INFO - seq 5"), None);
        assert_eq!("auto".parse::<Mode>().unwrap(), Mode::Auto);
        assert_eq!("off".parse::<Mode>().unwrap(), Mode::Off);
        assert_eq!(
            "/dev/ttyACM1".parse::<Mode>().unwrap(),
            Mode::Port("/dev/ttyACM1".into())
        );
    }
}
