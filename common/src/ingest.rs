//! The gateway's side of `POST /ingest` (DESIGN.md, "Server ↔ gateway protocol"):
//! writing the JSON body and reading the response, without an allocator or a
//! JSON library. The server's tests parse this output with serde to keep the
//! two in sync.

use core::fmt::{self, Write};

use crate::frame::{Addr, Data, Info, Values, caps};
use crate::onewire::RomName;
use crate::pairing::{Sealed, sealed_from_hex};

pub struct Hex<'a>(pub &'a [u8]);

impl fmt::Display for Hex<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for b in self.0 {
            write!(f, "{b:02x}")?;
        }
        Ok(())
    }
}

/// Hundredths as a JSON number ("21.53", "-0.05"), or `null`.
struct Centi(Option<i32>);

impl fmt::Display for Centi {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            None => f.write_str("null"),
            Some(v) => {
                let sign = if v < 0 { "-" } else { "" };
                write!(f, "{sign}{}.{:02}", v.unsigned_abs() / 100, v.unsigned_abs() % 100)
            }
        }
    }
}

/// Streams `{"nonce":"..","nodes":[ ... ]}`. Call [`node`](Self::node) per
/// node, then [`finish`](Self::finish). The server echoes the nonce in its
/// signed response, so an old response can't be replayed.
pub struct IngestWriter<W> {
    w: W,
    first: bool,
}

impl<W: Write> IngestWriter<W> {
    pub fn new(mut w: W, nonce: &[u8; 16]) -> Result<Self, fmt::Error> {
        write!(w, "{{\"nonce\":\"{}\",\"nodes\":[", Hex(nonce))?;
        Ok(Self { w, first: true })
    }

    pub fn node<'d>(
        &mut self,
        id: &Addr,
        info: Option<&Info>,
        frames: impl IntoIterator<Item = &'d Data>,
    ) -> fmt::Result {
        let w = &mut self.w;
        if !self.first {
            w.write_char(',')?;
        }
        self.first = false;
        write!(w, "{{\"id\":\"{}\"", Hex(id))?;
        if let Some(i) = info {
            write!(w, ",\"info\":{{\"fw\":\"{}.{}.{}\",\"caps\":[", i.fw[0], i.fw[1], i.fw[2])?;
            let mut sep = "";
            for (bit, name) in [(caps::TEMP, "temp"), (caps::HUM, "hum"), (caps::PRESS, "press"), (caps::PROBES, "probes")] {
                if i.caps & bit != 0 {
                    write!(w, "{sep}\"{name}\"")?;
                    sep = ",";
                }
            }
            write!(
                w,
                "],\"parent\":\"{}\",\"hops\":{},\"rssi\":{},\"uptime\":{}",
                Hex(&i.parent),
                i.hops,
                i.rssi,
                i.uptime
            )?;
            if i.probes.iter().any(Option::is_some) {
                w.write_str(",\"probes\":{")?;
                let mut sep = "";
                for (slot, rom) in i.probes.iter().enumerate() {
                    if let Some(rom) = rom {
                        write!(w, "{sep}\"{}\":\"{}\"", slot + 1, RomName(rom))?;
                        sep = ",";
                    }
                }
                w.write_char('}')?;
            }
            w.write_char('}')?;
        }
        w.write_str(",\"records\":[")?;
        let mut sep = "";
        for d in frames {
            for r in &d.records {
                write!(w, "{sep}{{\"seq\":{},", r.seq)?;
                if d.untimed {
                    write!(w, "\"boot\":{},\"up\":{},", d.boot, r.time)?;
                } else {
                    write!(w, "\"t\":{},", r.time)?;
                }
                match r.values {
                    Values::Main { temp, hum, press } => {
                        write!(w, "\"temp\":{},\"hum\":{}", Centi(temp.map(i32::from)), Centi(hum.map(i32::from)))?;
                        // hPa with two decimals (Pa / 100); only from nodes with a pressure sensor.
                        if let Some(p) = press {
                            write!(w, ",\"press\":{}", Centi(i32::try_from(p).ok()))?;
                        }
                        w.write_char('}')?
                    }
                    // Slots are 1-based outside the node; empty slots and failed reads left out.
                    Values::Probes { temps } => {
                        w.write_str("\"probes\":{")?;
                        let mut sep = "";
                        for (slot, t) in temps.iter().enumerate() {
                            if let Some(t) = t {
                                write!(w, "{sep}\"{}\":{}", slot + 1, Centi(Some(i32::from(*t))))?;
                                sep = ",";
                            }
                        }
                        w.write_str("}}")?
                    }
                }
                sep = ",";
            }
        }
        w.write_str("]}")
    }

    pub fn finish(self) -> Result<W, fmt::Error> {
        self.finish_with(&Extra::default())
    }

    /// End the body, with the pairing fields that apply.
    pub fn finish_with(mut self, extra: &Extra) -> Result<W, fmt::Error> {
        let w = &mut self.w;
        w.write_char(']')?;
        if !extra.joins.is_empty() {
            w.write_str(",\"joins\":[")?;
            for (i, id) in extra.joins.iter().enumerate() {
                write!(w, "{}\"{}\"", if i > 0 { "," } else { "" }, Hex(id))?;
            }
            w.write_char(']')?;
        }
        if extra.need_key {
            w.write_str(",\"need_key\":true")?;
        }
        if let Some(b) = extra.backup {
            write!(w, ",\"backup\":\"{}\"", Hex(b))?;
        }
        w.write_char('}')?;
        Ok(self.w)
    }
}

/// Pairing fields of a request (DESIGN.md, "Pairing").
#[derive(Default)]
pub struct Extra<'a> {
    /// Devices asking to join, for approval on the dashboard.
    pub joins: &'a [Addr],
    /// The gateway has no network key: send the backup, if there is one.
    pub need_key: bool,
    /// The network key sealed to the server, for its backup.
    pub backup: Option<&'a Sealed>,
}

/// Parse the server's response `{"time":N,"acks":{"<id>":N,...}}`, calling
/// `on_ack` per node. Returns the server time. Tolerates whitespace and key order.
pub fn parse_response(s: &str, mut on_ack: impl FnMut(Addr, u32)) -> Option<i64> {
    let time = number_after(s, "\"time\"")?;
    if let Some(i) = s.find("\"acks\"") {
        let mut p = Parser(&s[i + 6..]);
        p.ws();
        p.eat(':')?;
        p.ws();
        p.eat('{')?;
        loop {
            p.ws();
            if p.eat('}').is_some() {
                break;
            }
            p.eat('"')?;
            let id = p.hex_addr()?;
            p.eat('"')?;
            p.ws();
            p.eat(':')?;
            p.ws();
            let seq = p.number()?;
            on_ack(id, u32::try_from(seq).ok()?);
            p.ws();
            let _ = p.eat(',');
        }
    }
    Some(time)
}

/// The response's `"approved"` list: devices approved to join.
pub fn parse_approved(s: &str, mut f: impl FnMut(Addr)) {
    let Some(i) = s.find("\"approved\"") else { return };
    let mut p = Parser(&s[i + 10..]);
    p.ws();
    if p.eat(':').is_none() {
        return;
    }
    p.ws();
    if p.eat('[').is_none() {
        return;
    }
    loop {
        p.ws();
        if p.eat('"').is_none() {
            return;
        }
        let Some(id) = p.hex_addr() else { return };
        if p.eat('"').is_none() {
            return;
        }
        f(id);
        p.ws();
        if p.eat(',').is_none() {
            return;
        }
    }
}

/// The response's `"has_key"`: whether the server holds the network key backup.
pub fn parse_has_key(s: &str) -> bool {
    let Some(i) = s.find("\"has_key\"") else { return false };
    let mut p = Parser(&s[i + 9..]);
    p.ws();
    p.eat(':').is_some() && {
        p.ws();
        p.0.starts_with("true")
    }
}

/// The response's `"net_key"`: the backup, sealed to the gateway.
pub fn parse_net_key(s: &str) -> Option<Sealed> {
    let mut p = Parser(&s[s.find("\"net_key\"")? + 9..]);
    p.ws();
    p.eat(':')?;
    p.ws();
    p.eat('"')?;
    let end = p.0.find('"')?;
    sealed_from_hex(&p.0[..end])
}

/// The `"nonce"` a server response echoes.
pub fn parse_nonce(s: &str) -> Option<[u8; 16]> {
    let mut p = Parser(&s[s.find("\"nonce\"")? + 7..]);
    p.ws();
    p.eat(':')?;
    p.ws();
    p.eat('"')?;
    let mut n = [0u8; 16];
    for b in n.iter_mut() {
        *b = p.hex_byte()?;
    }
    p.eat('"')?;
    Some(n)
}

fn number_after(s: &str, key: &str) -> Option<i64> {
    let mut p = Parser(&s[s.find(key)? + key.len()..]);
    p.ws();
    p.eat(':')?;
    p.ws();
    p.number()
}

struct Parser<'a>(&'a str);

impl Parser<'_> {
    fn ws(&mut self) {
        self.0 = self.0.trim_start();
    }
    fn eat(&mut self, c: char) -> Option<()> {
        self.0 = self.0.strip_prefix(c)?;
        Some(())
    }
    fn number(&mut self) -> Option<i64> {
        let end = self.0.find(|c: char| !(c.is_ascii_digit() || c == '-')).unwrap_or(self.0.len());
        let n = self.0[..end].parse().ok()?;
        self.0 = &self.0[end..];
        Some(n)
    }
    fn hex_byte(&mut self) -> Option<u8> {
        let b = u8::from_str_radix(self.0.get(..2)?, 16).ok()?;
        self.0 = &self.0[2..];
        Some(b)
    }
    fn hex_addr(&mut self) -> Option<Addr> {
        let h = self.0.get(..12)?;
        let mut a = [0u8; 6];
        for (i, b) in a.iter_mut().enumerate() {
            *b = u8::from_str_radix(h.get(i * 2..i * 2 + 2)?, 16).ok()?;
        }
        self.0 = &self.0[12..];
        Some(a)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::DataRecord;

    #[test]
    fn writes_expected_json() {
        let info = Info {
            fw: [0, 1, 0],
            caps: caps::TEMP | caps::HUM | caps::PRESS | caps::PROBES,
            hops: 1,
            parent: [0xab; 6],
            rssi: -60,
            uptime: 7,
            probes: [Some([0x28, 0x5f, 0x4e, 0x3d, 0x2c, 0x1b, 0x0a, 0x99]), None, None, None],
        };
        let mut timed = Data { untimed: false, boot: 0, records: heapless::Vec::new() };
        let main = |temp, hum| Values::Main { temp, hum, press: None };
        timed.records.push(DataRecord { seq: 5, time: 1_796_342_280, values: main(Some(-5), Some(4520)) }).unwrap();
        let probes = Values::Probes { temps: [Some(-1806), None, Some(450), None] };
        timed.records.push(DataRecord { seq: 6, time: 1_796_342_280, values: probes }).unwrap();
        let with_press = Values::Main { temp: Some(2140), hum: None, press: Some(101_325) };
        timed.records.push(DataRecord { seq: 8, time: 1_796_342_340, values: with_press }).unwrap();
        let mut untimed = Data { untimed: true, boot: 3, records: heapless::Vec::new() };
        untimed.records.push(DataRecord { seq: 2, time: 120, values: main(None, Some(10000)) }).unwrap();

        let mut w = IngestWriter::new(String::new(), &[0x11; 16]).unwrap();
        w.node(&[0xa1, 0xb2, 0xc3, 0xd4, 0xe5, 0xf6], Some(&info), [&untimed, &timed]).unwrap();
        w.node(&[1, 2, 3, 4, 5, 6], None, []).unwrap();
        let s = w.finish().unwrap();
        assert_eq!(
            s,
            concat!(
                r#"{"nonce":"11111111111111111111111111111111","nodes":[{"id":"a1b2c3d4e5f6","#,
                r#""info":{"fw":"0.1.0","caps":["temp","hum","press","probes"],"parent":"abababababab","hops":1,"rssi":-60,"uptime":7,"#,
                r#""probes":{"1":"28-0a1b2c3d4e5f"}},"#,
                r#""records":[{"seq":2,"boot":3,"up":120,"temp":null,"hum":100.00},{"seq":5,"t":1796342280,"temp":-0.05,"hum":45.20},"#,
                r#"{"seq":6,"t":1796342280,"probes":{"1":-18.06,"3":4.50}},"#,
                r#"{"seq":8,"t":1796342340,"temp":21.40,"hum":null,"press":1013.25}]},"#,
                r#"{"id":"010203040506","records":[]}]}"#
            )
        );
    }

    #[test]
    fn parses_response() {
        let mut acks = vec![];
        let t = parse_response(r#"{"acks":{"a1b2c3d4e5f6":1002, "010203040506" : 7},"time":1764770460}"#, |a, s| acks.push((a, s)));
        assert_eq!(t, Some(1_764_770_460));
        assert_eq!(acks, vec![([0xa1, 0xb2, 0xc3, 0xd4, 0xe5, 0xf6], 1002), ([1, 2, 3, 4, 5, 6], 7)]);

        assert_eq!(parse_response(r#"{"time":5,"acks":{}}"#, |_, _| panic!()), Some(5));
        assert_eq!(parse_response(r#"{"error":"bad"}"#, |_, _| {}), None);
    }

    #[test]
    fn parses_nonce() {
        let s = r#"{"time": 12, "nonce":"000102030405060708090a0b0c0d0e0f", "acks": {}}"#;
        assert_eq!(parse_nonce(s), Some(core::array::from_fn(|i| i as u8)));
        assert_eq!(parse_nonce(r#"{"nonce":"00"}"#), None);
    }

    #[test]
    fn pairing_fields() {
        let mut w = IngestWriter::new(String::new(), &[0; 16]).unwrap();
        w.node(&[1, 2, 3, 4, 5, 6], None, []).unwrap();
        let sealed = [0xab; crate::pairing::SEALED_LEN];
        let extra = Extra { joins: &[[0xaa; 6], [0xbb; 6]], need_key: true, backup: Some(&sealed) };
        let s = w.finish_with(&extra).unwrap();
        assert!(s.ends_with(&format!(r#"]}}],"joins":["aaaaaaaaaaaa","bbbbbbbbbbbb"],"need_key":true,"backup":"{}"}}"#, "ab".repeat(56))), "{s}");

        let r = format!(r#"{{"time":1,"approved":["aaaaaaaaaaaa", "010203040506"],"has_key": true,"net_key":"{}"}}"#, "ab".repeat(56));
        let mut ids = vec![];
        parse_approved(&r, |a| ids.push(a));
        assert_eq!(ids, vec![[0xaa; 6], [1, 2, 3, 4, 5, 6]]);
        assert!(parse_has_key(&r));
        assert_eq!(parse_net_key(&r), Some(sealed));
        let none = r#"{"time":1,"acks":{},"has_key":false}"#;
        parse_approved(none, |_| panic!());
        assert!(!parse_has_key(none));
        assert_eq!(parse_net_key(none), None);
    }
}
