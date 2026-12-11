//! The USB gateway: a device plugged into the server's computer, which talks
//! to it over the C3's own USB serial port (`homesh serve` finds it). See
//! DESIGN.md, "USB gateway".
//!
//! The port also carries the log and the console, so protocol messages are
//! whole lines starting with `@@homesh ` (the console doesn't echo lines
//! starting with `@`). Everything else on the port is log or console.
//!
//! ```text
//! server → device   @@homesh hello                      every few seconds
//! device → server   @@homesh req <i> <n> <chunk>        a request in n chunks
//! server → device   @@homesh res <status> <sig> <key> <body>
//! ```
//!
//! - `hello`: a node restarts as the USB gateway (until its next power-up,
//!   when it waits for the next hello). A W5500 gateway or a test gateway
//!   ignores it.
//! - `req`: `<gateway key hex> <signature hex> <body>`, the same as the HTTP
//!   request's headers and body, cut into ~1 KB chunks. Each line is printed
//!   at once, so log lines can come between chunks but never inside one.
//! - `res`: the HTTP response's status, `X-Homesh-Signature` and
//!   `X-Homesh-Server-Key` (`-` when absent), and body, on one line (JSON has
//!   no newlines).

use alloc::string::String;

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use embassy_time::{Duration, with_timeout};
use esp_println::println;

use crate::Role;

pub const PREFIX: &str = "@@homesh ";
const CHUNK: usize = 1024;

/// Responses from the server, as received by the console task.
static RESPONSES: Channel<CriticalSectionRawMutex, String, 1> = Channel::new();

/// A response line's parts (status, signature, server key, body).
pub struct Response {
    pub status: String,
    pub sig: Option<String>,
    pub key: Option<String>,
    pub body: String,
}

/// A protocol line from the server (without the prefix). Returns true if the
/// device must restart as the USB gateway.
pub fn handle(line: &str, role: Role) -> bool {
    match line.split_once(' ').unwrap_or((line, "")) {
        ("hello", _) => match role {
            Role::UsbGateway => {
                println!("{PREFIX}hello gateway");
                false
            }
            Role::Node => {
                println!("{PREFIX}hello restarting as the gateway");
                true
            }
            other => {
                println!("{PREFIX}hello no: already a {}", other.name());
                false
            }
        },
        ("res", rest) => {
            // Only the request in flight waits; a late answer is dropped.
            let _ = RESPONSES.try_send(rest.into());
            false
        }
        _ => false,
    }
}

/// Send a request to the server over USB and wait for its response.
pub async fn exchange(key_hex: &str, sig_hex: &str, body: &str, timeout: Duration) -> Result<Response, &'static str> {
    // A stale response from an earlier, timed-out request.
    let _ = RESPONSES.try_receive();
    let msg = alloc::format!("{key_hex} {sig_hex} {body}");
    let n = msg.len().div_ceil(CHUNK);
    for i in 0..n {
        let chunk = msg.get(i * CHUNK..((i + 1) * CHUNK).min(msg.len())).ok_or("non-ASCII body")?;
        println!("{PREFIX}req {i} {n} {chunk}");
    }
    let line = with_timeout(timeout, RESPONSES.receive()).await.map_err(|_| "no answer over USB (is `homesh serve` running?)")?;
    let mut parts = line.splitn(4, ' ');
    let mut next = || parts.next().ok_or("malformed response");
    let status = next()?.into();
    let opt = |s: &str| (s != "-").then(|| String::from(s));
    let sig = opt(next()?);
    let key = opt(next()?);
    let body = next().unwrap_or("").into();
    Ok(Response { status, sig, key, body })
}
