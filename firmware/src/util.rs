//! Small helpers shared by both binaries.

use core::fmt;

use esp_storage::FlashStorage;

/// The log partition name in partitions.csv.
pub const LOG_PARTITION: &str = "homesh";
/// The keys partition (one sector), see `homesh_common::keys`.
pub const KEYS_PARTITION: &str = "keys";

/// Find a partition by label: (offset, size).
pub fn find_partition(flash: &mut FlashStorage<'_>, label: &str) -> Option<(u32, u32)> {
    let mut buf = [0u8; esp_bootloader_esp_idf::partitions::PARTITION_TABLE_MAX_LEN];
    let table = esp_bootloader_esp_idf::partitions::read_partition_table(flash, &mut buf).ok()?;
    table.iter().find(|p| p.label_as_str() == label).map(|p| (p.offset(), p.len()))
}

/// Formats hundredths as a decimal ("-3.05"), or "-" for a missing value.
pub struct Centi(pub Option<i32>);

impl fmt::Display for Centi {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            None => f.write_str("-"),
            Some(v) => {
                let sign = if v < 0 { "-" } else { "" };
                write!(f, "{sign}{}.{:02}", v.unsigned_abs() / 100, v.unsigned_abs() % 100)
            }
        }
    }
}

/// A MAC address as "aa:bb:cc:dd:ee:ff".
pub struct Mac<'a>(pub &'a [u8; 6]);

impl fmt::Display for Mac<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let m = self.0;
        write!(f, "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}", m[0], m[1], m[2], m[3], m[4], m[5])
    }
}

/// A tiny fixed-capacity ASCII line buffer (for the serial console).
pub struct Line {
    buf: [u8; 128],
    len: usize,
}

impl Default for Line {
    fn default() -> Self {
        Self { buf: [0; 128], len: 0 }
    }
}

impl Line {
    pub fn as_str(&self) -> &str {
        // Only ASCII is ever pushed/written.
        core::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }
    pub fn clear(&mut self) {
        self.len = 0;
    }
    pub fn push(&mut self, b: u8) -> bool {
        if self.len == self.buf.len() {
            return false;
        }
        self.buf[self.len] = b;
        self.len += 1;
        true
    }
    pub fn pop(&mut self) -> bool {
        if self.len == 0 {
            return false;
        }
        self.len -= 1;
        true
    }
}

impl fmt::Write for Line {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for &b in s.as_bytes() {
            if !self.push(b) {
                return Err(fmt::Error);
            }
        }
        Ok(())
    }
}

/// Longest typed line, and longest protocol line (see [`LineReader`]).
const MAX_TYPED: usize = 128;
const MAX_RAW: usize = 32 * 1024;

/// Reads console lines from a serial port. Typed lines are echoed and edited
/// (backspace) and limited to 128 characters. Lines starting with `@` are
/// for programs (the USB gateway protocol, see `usb`): not echoed, up to
/// 32 KiB, no prompt.
#[derive(Default)]
pub struct LineReader {
    line: alloc::vec::Vec<u8>,
    raw: bool,
    overflow: bool,
    /// Print the prompt before the next line (not after a protocol line).
    quiet: bool,
    buf: [u8; 32],
    pos: usize,
    len: usize,
}

impl LineReader {
    /// Wait for the next non-empty line (trimmed).
    pub async fn next<R: embedded_io_async::Read>(&mut self, rx: &mut R) -> &str {
        use esp_println::{print, println};
        self.line.clear();
        (self.raw, self.overflow) = (false, false);
        if !self.quiet {
            print!("> ");
        }
        self.quiet = false;
        loop {
            while self.pos < self.len {
                let b = self.buf[self.pos];
                self.pos += 1;
                if self.line.is_empty() && b == b'@' {
                    self.raw = true;
                }
                if self.raw {
                    match b {
                        b'\n' if self.overflow => {
                            (self.raw, self.overflow) = (false, false);
                            self.line.clear();
                        }
                        b'\n' => {
                            self.quiet = true;
                            return core::str::from_utf8(&self.line).unwrap_or("").trim();
                        }
                        b'\r' => {}
                        _ if self.line.len() < MAX_RAW => self.line.push(b),
                        _ => self.overflow = true,
                    }
                    continue;
                }
                match b {
                    b'\r' | b'\n' => {
                        println!();
                        if !self.line.trim_ascii().is_empty() {
                            return core::str::from_utf8(&self.line).unwrap_or("").trim();
                        }
                        print!("> ");
                    }
                    0x08 | 0x7F => {
                        if self.line.pop().is_some() {
                            print!("\x08 \x08");
                        }
                    }
                    0x20..=0x7E if self.line.len() < MAX_TYPED => {
                        self.line.push(b);
                        print!("{}", b as char);
                    }
                    _ => {}
                }
            }
            self.pos = 0;
            self.len = rx.read(&mut self.buf).await.unwrap_or(0);
        }
    }
}
