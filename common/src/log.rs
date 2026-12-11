//! Append-only ring log on raw NOR flash. See DESIGN.md, "Measuring and storage".
//!
//! The region is split into 4 KiB sectors of 256 slots × 16 bytes. Slot 0 of each
//! sector is a header; slots 1..256 hold [`Entry`]s, written strictly in order.
//!
//! ```text
//! header: 0..4 magic "HSL2" | 4..8 seq of first entry (u32) | 8..10 boot (u16) | 10..15 zero | 15 crc8
//! ```
//!
//! - Entries don't store their seq: the entry in slot `n` of a sector has seq
//!   `header seq + n - 1`. Every slot uses up a seq, even one torn by power
//!   loss (a gap, never a reuse). To jump ahead (`ensure_next_seq`) the log
//!   starts a new sector.
//! - A sector counts only if its header is valid, so whatever was in the flash
//!   before (another firmware's data, random bits) is ignored without a format.
//! - On open, the sector whose header has the highest `seq` is the newest; the
//!   next free slot after its last non-blank slot is the write position.
//!   `seq` and `boot` are recovered from it, so nothing else needs persisting.
//! - A flash still in the previous format ("HSL1", which stored each entry's
//!   seq) is not read, but its seq and boot numbering is continued, so the
//!   server (which ignores seqs it already has) and the radio nonces (which
//!   must never repeat a boot) stay correct across the update.
//! - When the writer enters a sector it erases it (dropping the oldest 255
//!   entries) and writes the header.
//! - Power loss can at worst tear the slot being written: it decodes as corrupt
//!   and is skipped; writing resumes after it.

use embedded_storage::nor_flash::NorFlash;

use crate::crc::crc8;
use crate::entry::{ENTRY_SIZE, Entry, Payload, Slot};

pub const SECTOR_SIZE: u32 = 4096;
const SLOTS: u32 = SECTOR_SIZE / ENTRY_SIZE as u32;
/// Usable entries per sector (slot 0 is the header).
pub const ENTRIES_PER_SECTOR: u32 = SLOTS - 1;
const MAGIC: [u8; 4] = *b"HSL2";
/// The previous format, only read for its numbering (see [`legacy_numbering`]).
const LEGACY_MAGIC: [u8; 4] = *b"HSL1";

#[derive(Debug, PartialEq, Eq)]
pub enum Error<E> {
    Flash(E),
    /// Region not sector-aligned, smaller than 2 sectors, or flash geometry unsupported.
    Geometry,
}

impl<E> From<E> for Error<E> {
    fn from(e: E) -> Self {
        Error::Flash(e)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Header {
    seq: u32,
    boot: u16,
}

impl Header {
    fn encode(&self) -> [u8; ENTRY_SIZE] {
        let mut b = [0u8; ENTRY_SIZE];
        b[0..4].copy_from_slice(&MAGIC);
        b[4..8].copy_from_slice(&self.seq.to_le_bytes());
        b[8..10].copy_from_slice(&self.boot.to_le_bytes());
        b[15] = crc8(&b[..15]);
        b
    }

    fn decode(b: &[u8; ENTRY_SIZE]) -> Option<Self> {
        Self::decode_as(b, MAGIC)
    }

    fn decode_as(b: &[u8; ENTRY_SIZE], magic: [u8; 4]) -> Option<Self> {
        if b[0..4] != magic || b[15] != crc8(&b[..15]) {
            return None;
        }
        Some(Header {
            seq: u32::from_le_bytes([b[4], b[5], b[6], b[7]]),
            boot: u16::from_le_bytes([b[8], b[9]]),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stats {
    pub boot: u16,
    pub next_seq: u32,
    pub sectors: u32,
    pub capacity: u32,
}

pub struct Log<F> {
    flash: F,
    base: u32,
    sectors: u32,
    /// Sector being written, and the next slot in it. Slot 0 means the sector
    /// must be erased and given a header before the next write.
    sector: u32,
    slot: u32,
    next_seq: u32,
    boot: u16,
}

impl<F: NorFlash> Log<F> {
    /// Open the log in `[base, base + size)` and start a new boot.
    pub fn open(mut flash: F, base: u32, size: u32) -> Result<Self, Error<F::Error>> {
        let geometry_ok = base.is_multiple_of(SECTOR_SIZE)
            && size.is_multiple_of(SECTOR_SIZE)
            && size >= 2 * SECTOR_SIZE
            && (SECTOR_SIZE as usize).is_multiple_of(F::ERASE_SIZE)
            && ENTRY_SIZE.is_multiple_of(F::WRITE_SIZE)
            && ENTRY_SIZE.is_multiple_of(F::READ_SIZE)
            && (base as usize).saturating_add(size as usize) <= flash.capacity();
        if !geometry_ok {
            return Err(Error::Geometry);
        }
        let sectors = size / SECTOR_SIZE;

        let mut newest: Option<(u32, Header)> = None;
        for s in 0..sectors {
            let mut b = [0u8; ENTRY_SIZE];
            flash.read(base + s * SECTOR_SIZE, &mut b)?;
            if let Some(h) = Header::decode(&b)
                && newest.is_none_or(|(_, n)| h.seq > n.seq)
            {
                newest = Some((s, h));
            }
        }

        let Some((sector, header)) = newest else {
            let (next_seq, boot) = legacy_numbering(&mut flash, base, sectors)?.unwrap_or((1, 1));
            return Ok(Self { flash, base, sectors, sector: 0, slot: 0, next_seq, boot });
        };

        let mut log = Self { flash, base, sectors, sector, slot: 0, next_seq: header.seq, boot: header.boot };
        let mut last_used = 0;
        let mut max_boot = header.boot;
        log.scan_sector(sector, header.seq, |slot, s| {
            if s != Slot::Blank {
                last_used = slot;
            }
            if let Slot::Valid(e) = s {
                max_boot = max_boot.max(e.boot);
            }
        })?;
        // The seq of the first free slot.
        log.next_seq = header.seq.wrapping_add(last_used);
        log.boot = max_boot.wrapping_add(1);
        log.slot = last_used + 1;
        if log.slot == SLOTS {
            log.sector = (sector + 1) % sectors;
            log.slot = 0;
        }
        Ok(log)
    }

    pub fn stats(&self) -> Stats {
        Stats { boot: self.boot, next_seq: self.next_seq, sectors: self.sectors, capacity: self.sectors * ENTRIES_PER_SECTOR }
    }

    pub fn boot(&self) -> u16 {
        self.boot
    }

    /// Make the next seq at least `min`. Used when the server already has
    /// higher seqs than this log (the flash was erased): new entries must not
    /// reuse numbers the server would ignore. A jump starts a new sector (the
    /// seq follows from the position), persisted by the next append.
    pub fn ensure_next_seq(&mut self, min: u32) {
        if min > self.next_seq {
            self.next_seq = min;
            if self.slot != 0 {
                self.sector = (self.sector + 1) % self.sectors;
                self.slot = 0;
            }
        }
    }

    /// Append an entry for the current boot. Returns the entry as written.
    pub fn append(&mut self, uptime: u32, payload: Payload) -> Result<Entry, Error<F::Error>> {
        if self.slot == 0 {
            self.start_sector()?;
        }
        let entry = Entry { seq: self.next_seq, boot: self.boot, uptime, payload };
        let addr = self.slot_addr(self.sector, self.slot);
        // Advance first: if the write fails halfway, that slot is never reused.
        self.next_seq = self.next_seq.wrapping_add(1);
        self.slot += 1;
        if self.slot == SLOTS {
            self.sector = (self.sector + 1) % self.sectors;
            self.slot = 0;
        }
        self.flash.write(addr, &entry.encode())?;
        Ok(entry)
    }

    /// Visit every valid entry, oldest first. Return `false` from `f` to stop.
    pub fn for_each(&mut self, f: impl FnMut(&Entry) -> bool) -> Result<(), Error<F::Error>> {
        self.for_each_from(0, f)
    }

    /// Visit valid entries with `seq >= from`, oldest first. Sectors that can
    /// only hold older entries are skipped without being read: every entry of a
    /// sector is older than the next sector's header `seq`.
    pub fn for_each_from(&mut self, from: u32, mut f: impl FnMut(&Entry) -> bool) -> Result<(), Error<F::Error>> {
        // The sector after the newest one is the oldest. The newest is the
        // current one, or the previous one if we're about to start a new sector.
        let newest = if self.slot == 0 { (self.sector + self.sectors - 1) % self.sectors } else { self.sector };
        let mut go = true;
        // Previous valid sector and its first seq, not yet scanned.
        let mut pending: Option<(u32, u32)> = None;
        for i in 1..=self.sectors {
            let s = (newest + i) % self.sectors;
            let Some(h) = self.read_header(s)? else { continue };
            if let Some((p, first)) = pending
                && h.seq > from
            {
                self.scan_into(p, first, from, &mut go, &mut f)?;
                if !go {
                    return Ok(());
                }
            }
            pending = Some((s, h.seq));
        }
        if let Some((p, first)) = pending {
            self.scan_into(p, first, from, &mut go, &mut f)?;
        }
        Ok(())
    }

    fn scan_into(
        &mut self,
        sector: u32,
        first_seq: u32,
        from: u32,
        go: &mut bool,
        f: &mut impl FnMut(&Entry) -> bool,
    ) -> Result<(), Error<F::Error>> {
        self.scan_sector(sector, first_seq, |_, slot| {
            if *go
                && let Slot::Valid(e) = slot
                && e.seq >= from
            {
                *go = f(&e);
            }
        })
    }

    /// Erase the whole region, keeping `seq` and `boot` (the server relies on
    /// `seq` never going backwards).
    pub fn format(&mut self) -> Result<(), Error<F::Error>> {
        self.flash.erase(self.base, self.base + self.sectors * SECTOR_SIZE)?;
        self.sector = 0;
        self.start_sector()
    }

    /// The flash, for other partitions on it (the keys). Leave the log's
    /// region alone.
    pub fn flash_mut(&mut self) -> &mut F {
        &mut self.flash
    }

    pub fn into_inner(self) -> F {
        self.flash
    }

    fn start_sector(&mut self) -> Result<(), Error<F::Error>> {
        let addr = self.base + self.sector * SECTOR_SIZE;
        self.flash.erase(addr, addr + SECTOR_SIZE)?;
        self.slot = 1;
        let h = Header { seq: self.next_seq, boot: self.boot };
        self.flash.write(addr, &h.encode())?;
        Ok(())
    }

    fn slot_addr(&self, sector: u32, slot: u32) -> u32 {
        self.base + sector * SECTOR_SIZE + slot * ENTRY_SIZE as u32
    }

    fn read_header(&mut self, sector: u32) -> Result<Option<Header>, Error<F::Error>> {
        let mut b = [0u8; ENTRY_SIZE];
        self.flash.read(self.slot_addr(sector, 0), &mut b)?;
        Ok(Header::decode(&b))
    }

    /// Decode slots 1..256 of a sector whose header says `first_seq`.
    fn scan_sector(&mut self, sector: u32, first_seq: u32, mut f: impl FnMut(u32, Slot)) -> Result<(), Error<F::Error>> {
        let base = self.base;
        for_each_raw(&mut self.flash, base + sector * SECTOR_SIZE, |slot, raw| {
            f(slot, Entry::decode(raw, first_seq.wrapping_add(slot - 1)))
        })
    }
}

/// Visit the raw slots 1..256 of the sector at `addr`, reading 16 at a time.
fn for_each_raw<F: NorFlash>(
    flash: &mut F,
    addr: u32,
    mut f: impl FnMut(u32, &[u8; ENTRY_SIZE]),
) -> Result<(), Error<F::Error>> {
    const CHUNK: usize = 16;
    let mut buf = [0u8; ENTRY_SIZE * CHUNK];
    for chunk in 0..SLOTS / CHUNK as u32 {
        let first = chunk * CHUNK as u32;
        flash.read(addr + first * ENTRY_SIZE as u32, &mut buf)?;
        for i in 0..CHUNK {
            let slot = first + i as u32;
            if slot != 0 {
                f(slot, buf[i * ENTRY_SIZE..][..ENTRY_SIZE].try_into().unwrap());
            }
        }
    }
    Ok(())
}

/// The next seq and boot after a log in the previous format, if there is one.
/// Its entries were: kind (0xA1..=0xA8), crc8 over bytes 0 and 2..16, boot
/// u16, seq u32, ...
fn legacy_numbering<F: NorFlash>(flash: &mut F, base: u32, sectors: u32) -> Result<Option<(u32, u16)>, Error<F::Error>> {
    let mut newest: Option<(u32, Header)> = None;
    for s in 0..sectors {
        let mut b = [0u8; ENTRY_SIZE];
        flash.read(base + s * SECTOR_SIZE, &mut b)?;
        if let Some(h) = Header::decode_as(&b, LEGACY_MAGIC)
            && newest.is_none_or(|(_, n)| h.seq > n.seq)
        {
            newest = Some((s, h));
        }
    }
    let Some((sector, header)) = newest else { return Ok(None) };
    let (mut next_seq, mut boot) = (header.seq, header.boot);
    for_each_raw(flash, base + sector * SECTOR_SIZE, |_, b| {
        let mut covered = [0u8; ENTRY_SIZE - 1];
        covered[0] = b[0];
        covered[1..].copy_from_slice(&b[2..]);
        if (0xA1..=0xA8).contains(&b[0]) && b[1] == crc8(&covered) {
            boot = boot.max(u16::from_le_bytes([b[2], b[3]]));
            next_seq = next_seq.max(u32::from_le_bytes([b[4], b[5], b[6], b[7]]).wrapping_add(1));
        }
    })?;
    Ok(Some((next_seq, boot.wrapping_add(1))))
}

#[cfg(test)]
pub mod mock {
    //! NOR flash simulator: erase sets bytes to 0xFF, writes can only clear bits,
    //! and power can be "cut" after a byte budget, leaving a torn write.
    use embedded_storage::nor_flash::{ErrorType, NorFlash, NorFlashErrorKind, ReadNorFlash};

    pub struct MockFlash {
        pub data: Vec<u8>,
        /// Bytes that may still be written before "power loss".
        pub budget: Option<usize>,
        pub erases: usize,
    }

    impl MockFlash {
        pub fn new(size: usize) -> Self {
            Self { data: vec![0xFF; size], budget: None, erases: 0 }
        }
    }

    impl ErrorType for MockFlash {
        type Error = NorFlashErrorKind;
    }

    impl ReadNorFlash for MockFlash {
        /// As strict as the ESP32's flash (esp-storage without bytewise-read).
        const READ_SIZE: usize = 4;
        fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), Self::Error> {
            if !(offset as usize).is_multiple_of(Self::READ_SIZE) || !bytes.len().is_multiple_of(Self::READ_SIZE) {
                return Err(NorFlashErrorKind::NotAligned);
            }
            let o = offset as usize;
            bytes.copy_from_slice(self.data.get(o..o + bytes.len()).ok_or(NorFlashErrorKind::OutOfBounds)?);
            Ok(())
        }
        fn capacity(&self) -> usize {
            self.data.len()
        }
    }

    impl NorFlash for MockFlash {
        const WRITE_SIZE: usize = 4;
        const ERASE_SIZE: usize = 4096;
        fn erase(&mut self, from: u32, to: u32) -> Result<(), Self::Error> {
            if self.budget == Some(0) {
                return Err(NorFlashErrorKind::Other);
            }
            self.erases += 1;
            self.data[from as usize..to as usize].fill(0xFF);
            Ok(())
        }
        fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), Self::Error> {
            if !(offset as usize).is_multiple_of(Self::WRITE_SIZE) || !bytes.len().is_multiple_of(Self::WRITE_SIZE) {
                return Err(NorFlashErrorKind::NotAligned);
            }
            let n = match self.budget {
                Some(b) => b.min(bytes.len()),
                None => bytes.len(),
            };
            for (i, &b) in bytes[..n].iter().enumerate() {
                self.data[offset as usize + i] &= b;
            }
            if let Some(b) = &mut self.budget {
                *b -= n;
            }
            if n < bytes.len() { Err(NorFlashErrorKind::Other) } else { Ok(()) }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::mock::MockFlash;
    use super::*;

    const BASE: u32 = 0x2000;
    const SECTORS: u32 = 4;
    const SIZE: u32 = SECTORS * SECTOR_SIZE;

    fn flash() -> MockFlash {
        MockFlash::new((BASE + SIZE + 0x1000) as usize)
    }

    fn reading(t: i16) -> Payload {
        Payload::Reading { temp: Some(t), hum: Some(5000), press: None }
    }

    fn collect(log: &mut Log<MockFlash>) -> Vec<Entry> {
        let mut v = vec![];
        log.for_each(|e| {
            v.push(*e);
            true
        })
        .unwrap();
        v
    }

    #[test]
    fn empty_then_append_and_reopen() {
        let mut log = Log::open(flash(), BASE, SIZE).unwrap();
        assert_eq!(log.stats(), Stats { boot: 1, next_seq: 1, sectors: 4, capacity: 1020 });
        assert!(collect(&mut log).is_empty());

        for i in 0..10 {
            let e = log.append(i * 60, reading(i as i16)).unwrap();
            assert_eq!(e.seq, i + 1);
        }
        let mut log = Log::open(log.into_inner(), BASE, SIZE).unwrap();
        assert_eq!(log.boot(), 2);
        assert_eq!(log.stats().next_seq, 11);
        log.append(0, Payload::Anchor { epoch: 42 }).unwrap();

        let all = collect(&mut log);
        assert_eq!(all.len(), 11);
        assert_eq!(all.iter().map(|e| e.seq).collect::<Vec<_>>(), (1..=11).collect::<Vec<_>>());
        assert_eq!(all[10].boot, 2);
        assert_eq!(all[10].payload, Payload::Anchor { epoch: 42 });
    }

    #[test]
    fn wraps_and_drops_oldest_sector() {
        let mut log = Log::open(flash(), BASE, SIZE).unwrap();
        let total = ENTRIES_PER_SECTOR * SECTORS + 10; // past one full wrap
        for i in 0..total {
            log.append(i, reading(0)).unwrap();
        }
        let all = collect(&mut log);
        // The sector being written replaced the oldest; 3 full sectors + 10 remain.
        assert_eq!(all.len() as u32, ENTRIES_PER_SECTOR * 3 + 10);
        assert_eq!(all.last().unwrap().seq, total);
        assert!(all.windows(2).all(|w| w[1].seq == w[0].seq + 1), "oldest first, contiguous");

        // Reopen: same view, continues where it left off.
        let mut log = Log::open(log.into_inner(), BASE, SIZE).unwrap();
        assert_eq!(collect(&mut log), all);
        assert_eq!(log.append(0, reading(1)).unwrap().seq, total + 1);
    }

    #[test]
    fn reopen_at_exact_sector_boundary() {
        let mut log = Log::open(flash(), BASE, SIZE).unwrap();
        for i in 0..ENTRIES_PER_SECTOR {
            log.append(i, reading(0)).unwrap();
        }
        let mut log = Log::open(log.into_inner(), BASE, SIZE).unwrap();
        let e = log.append(0, reading(0)).unwrap();
        assert_eq!(e.seq, ENTRIES_PER_SECTOR + 1);
        assert_eq!(collect(&mut log).len() as u32, ENTRIES_PER_SECTOR + 1);
    }

    #[test]
    fn torn_write_is_skipped() {
        let mut log = Log::open(flash(), BASE, SIZE).unwrap();
        for i in 0..5 {
            log.append(i, reading(0)).unwrap();
        }
        let mut f = log.into_inner();
        f.budget = Some(6); // power dies 6 bytes into the next entry
        let mut log = Log::open(f, BASE, SIZE).unwrap();
        assert!(log.append(0, reading(1)).is_err());

        let mut f = log.into_inner();
        f.budget = None;
        let mut log = Log::open(f, BASE, SIZE).unwrap();
        // The torn entry is skipped; its slot, and so its seq (6), stay used.
        let e = log.append(0, reading(2)).unwrap();
        assert_eq!(e.seq, 7);
        let seqs: Vec<u32> = collect(&mut log).iter().map(|e| e.seq).collect();
        assert_eq!(seqs, vec![1, 2, 3, 4, 5, 7]);
        assert_eq!(collect(&mut log)[5].payload, reading(2));
    }

    #[test]
    fn power_loss_during_sector_start() {
        let mut log = Log::open(flash(), BASE, SIZE).unwrap();
        for i in 0..ENTRIES_PER_SECTOR {
            log.append(i, reading(0)).unwrap();
        }
        let mut f = log.into_inner();
        f.budget = Some(3); // the new sector gets erased, header write is torn
        let mut log = Log::open(f, BASE, SIZE).unwrap();
        assert!(log.append(0, reading(1)).is_err());
        let mut f = log.into_inner();
        f.budget = None;
        let mut log = Log::open(f, BASE, SIZE).unwrap();
        assert_eq!(log.append(0, reading(1)).unwrap().seq, ENTRIES_PER_SECTOR + 1);
        assert_eq!(collect(&mut log).len() as u32, ENTRIES_PER_SECTOR + 1);
    }

    #[test]
    fn ignores_garbage_flash() {
        let mut f = flash();
        // Pseudo-random junk everywhere, as if another firmware used the region.
        let mut x: u32 = 12345;
        for b in f.data.iter_mut() {
            x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
            *b = (x >> 16) as u8;
        }
        let mut log = Log::open(f, BASE, SIZE).unwrap();
        assert!(collect(&mut log).is_empty());
        assert_eq!(log.append(0, reading(0)).unwrap().seq, 1);
        assert_eq!(collect(&mut log).len(), 1);
    }

    #[test]
    fn format_keeps_seq() {
        let mut log = Log::open(flash(), BASE, SIZE).unwrap();
        for i in 0..300 {
            log.append(i, reading(0)).unwrap();
        }
        log.format().unwrap();
        assert!(collect(&mut log).is_empty());
        let mut log = Log::open(log.into_inner(), BASE, SIZE).unwrap();
        assert_eq!(log.append(0, reading(0)).unwrap().seq, 301);
    }

    #[test]
    fn for_each_from_skips_old_sectors() {
        let mut log = Log::open(flash(), BASE, SIZE).unwrap();
        for i in 0..700 {
            log.append(i, reading(0)).unwrap();
        }
        for from in [0, 1, 255, 256, 257, 600, 700, 701, 9999] {
            let mut got = vec![];
            log.for_each_from(from, |e| {
                got.push(e.seq);
                true
            })
            .unwrap();
            let want: Vec<u32> = (from.max(1)..=700).collect();
            assert_eq!(got, want, "from {from}");
        }
    }

    #[test]
    fn ensure_next_seq_persists() {
        let mut log = Log::open(flash(), BASE, SIZE).unwrap();
        log.append(0, reading(0)).unwrap();
        log.ensure_next_seq(5000);
        log.ensure_next_seq(10); // never goes backwards
        assert_eq!(log.append(0, Payload::Boot).unwrap().seq, 5000);
        let mut log = Log::open(log.into_inner(), BASE, SIZE).unwrap();
        assert_eq!(log.append(0, reading(0)).unwrap().seq, 5001);
        // Both sides of the jump read back with their own seqs.
        let seqs: Vec<u32> = collect(&mut log).iter().map(|e| e.seq).collect();
        assert_eq!(seqs, vec![1, 5000, 5001]);
        let mut got = vec![];
        log.for_each_from(2, |e| {
            got.push(e.seq);
            true
        })
        .unwrap();
        assert_eq!(got, vec![5000, 5001]);
    }

    /// Writes a log in the previous format (seq stored in each entry).
    fn legacy_log(f: &mut MockFlash, sector: u32, first_seq: u32, boot: u16, entries: u32) {
        let addr = (BASE + sector * SECTOR_SIZE) as usize;
        let mut h = [0u8; ENTRY_SIZE];
        h[0..4].copy_from_slice(b"HSL1");
        h[4..8].copy_from_slice(&first_seq.to_le_bytes());
        h[8..10].copy_from_slice(&boot.to_le_bytes());
        h[15] = crc8(&h[..15]);
        f.data[addr..addr + ENTRY_SIZE].copy_from_slice(&h);
        for i in 0..entries {
            let mut e = [0u8; ENTRY_SIZE];
            e[0] = 0xA1;
            e[2..4].copy_from_slice(&(boot + 1).to_le_bytes());
            e[4..8].copy_from_slice(&(first_seq + i).to_le_bytes());
            let mut covered = [0u8; ENTRY_SIZE - 1];
            covered[0] = e[0];
            covered[1..].copy_from_slice(&e[2..]);
            e[1] = crc8(&covered);
            let o = addr + (i as usize + 1) * ENTRY_SIZE;
            f.data[o..o + ENTRY_SIZE].copy_from_slice(&e);
        }
    }

    #[test]
    fn continues_numbering_of_previous_format() {
        let mut f = flash();
        legacy_log(&mut f, 0, 1, 2, 255);
        legacy_log(&mut f, 1, 256, 2, 40); // newest: entries up to seq 295, boot 3
        let mut log = Log::open(f, BASE, SIZE).unwrap();
        assert!(collect(&mut log).is_empty(), "old entries are not read");
        assert_eq!((log.stats().next_seq, log.boot()), (296, 4));
        log.append(0, Payload::Boot).unwrap();
        // From now on the new format; the old sectors no longer matter.
        let log = Log::open(log.into_inner(), BASE, SIZE).unwrap();
        assert_eq!((log.stats().next_seq, log.boot()), (297, 5));
    }

    #[test]
    fn rejects_bad_geometry() {
        assert!(matches!(Log::open(flash(), BASE + 1, SIZE), Err(Error::Geometry)));
        assert!(matches!(Log::open(flash(), BASE, SECTOR_SIZE), Err(Error::Geometry)));
        assert!(matches!(Log::open(flash(), BASE, SIZE * 4), Err(Error::Geometry)));
    }
}
