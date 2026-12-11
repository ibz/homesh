//! Choosing what a node sends next. See DESIGN.md, "Reliable delivery".

use embedded_storage::nor_flash::NorFlash;

use crate::entry::Payload;
use crate::frame::{Data, DataRecord, Values};
use crate::log::{Error, Log};
use crate::time::Anchors;

/// Fill `out` with DATA payloads holding the readings after `acked` (all
/// readings if `None`), oldest first, up to `M` frames.
///
/// Readings whose boot has a time anchor go in timed frames. Readings of the
/// *current* boot without an anchor are held back (the time will come with the
/// next beacon). Readings of an older boot that never got an anchor are sent
/// untimed, grouped per boot.
///
pub fn collect<F: NorFlash, const A: usize, const M: usize>(
    log: &mut Log<F>,
    acked: Option<u32>,
    anchors: &Anchors<A>,
    current_boot: u16,
    out: &mut heapless::Vec<Data, M>,
) -> Result<(), Error<F::Error>> {
    out.clear();
    let from = acked.map_or(0, |s| s.saturating_add(1));
    log.for_each_from(from, |e| {
        let values = match e.payload {
            Payload::Reading { temp, hum, press } => Values::Main { temp, hum, press },
            Payload::Probes { temps } => Values::Probes { temps },
            _ => return true,
        };
        let (untimed, boot, time) = match anchors.resolve(e.boot, e.uptime) {
            Some(t) => (false, 0, t),
            None if e.boot == current_boot => return false, // wait for time
            None => (true, e.boot, e.uptime),
        };
        let fits = out.last().is_some_and(|d| d.untimed == untimed && d.boot == boot && d.has_room(&values));
        if !fits && out.push(Data { untimed, boot, records: heapless::Vec::new() }).is_err() {
            return false; // M frames full
        }
        let rec = DataRecord { seq: e.seq, time, values };
        // Cannot fail: a fresh or non-full frame was ensured above.
        let _ = out.last_mut().map(|d| d.records.push(rec));
        true
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::MAX_RECORDS;
    use crate::log::mock::MockFlash;
    use crate::time::Anchor;

    fn reading(t: i16) -> Payload {
        Payload::Reading { temp: Some(t), hum: Some(5000), press: None }
    }

    /// Boot 1: 25 readings, no anchor. Boot 2: anchor, 30 readings. Returns the log
    /// (now in boot 3) and the anchors a node would have loaded.
    fn setup() -> (Log<MockFlash>, Anchors<8>) {
        let size = 8 * crate::log::SECTOR_SIZE;
        let mut log = Log::open(MockFlash::new(size as usize), 0, size).unwrap();
        log.append(0, Payload::Boot).unwrap();
        for i in 0..25 {
            log.append(i * 60, reading(i as i16)).unwrap();
        }
        let mut log = Log::open(log.into_inner(), 0, size).unwrap();
        log.append(0, Payload::Boot).unwrap();
        log.append(5, Payload::Anchor { epoch: 1_000_000 }).unwrap();
        for i in 0..30 {
            log.append(60 + i * 60, reading(100 + i as i16)).unwrap();
        }
        let mut anchors = Anchors::default();
        anchors.insert(Anchor { boot: 2, uptime: 5, epoch: 1_000_000 });
        let log = Log::open(log.into_inner(), 0, size).unwrap();
        (log, anchors)
    }

    #[test]
    fn untimed_then_timed() {
        let (mut log, anchors) = setup();
        let mut out = heapless::Vec::<Data, 8>::new();
        collect(&mut log, None, &anchors, 3, &mut out).unwrap();

        let sizes: Vec<(bool, u16, usize)> = out.iter().map(|d| (d.untimed, d.boot, d.records.len())).collect();
        let m = MAX_RECORDS;
        assert_eq!(sizes, vec![(true, 1, m), (true, 1, 25 - m), (false, 0, m), (false, 0, 30 - m)]);
        assert_eq!(out[0].records[0].seq, 2, "seq 1 is the boot marker");
        assert_eq!(out[0].records[1].time, 60, "untimed carries uptime");
        // Boot 2 readings: seq 29.. ; first at uptime 60 => epoch 1_000_055.
        assert_eq!(out[2].records[0].seq, 29);
        assert_eq!(out[2].records[0].time, 1_000_055);
    }

    #[test]
    fn resumes_after_ack_and_respects_frame_limit() {
        let (mut log, anchors) = setup();
        let mut out = heapless::Vec::<Data, 1>::new();
        collect(&mut log, Some(40), &anchors, 3, &mut out).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].records.first().unwrap().seq, 41);
        assert_eq!(out[0].records.len(), MAX_RECORDS);

        collect(&mut log, Some(1000), &anchors, 3, &mut out).unwrap();
        assert!(out.is_empty());
    }

    #[test]
    fn probe_entries_travel_in_seq_order_with_readings() {
        let size = 4 * crate::log::SECTOR_SIZE;
        let mut log = Log::open(MockFlash::new(size as usize), 0, size).unwrap();
        log.append(0, Payload::Boot).unwrap(); // seq 1
        log.append(0, Payload::ProbeSlot { slot: 0, rom: [0x28; 8] }).unwrap(); // 2: not sent
        log.append(1, Payload::Anchor { epoch: 5_000 }).unwrap(); // 3
        for i in 0..3 {
            log.append(60 * i, reading(1)).unwrap();
            log.append(60 * i, Payload::Probes { temps: [Some(-1800), None, None, None] }).unwrap();
        }
        let boot = log.boot();
        let mut anchors = Anchors::<4>::default();
        anchors.insert(Anchor { boot, uptime: 1, epoch: 5_000 });
        let mut out = heapless::Vec::<Data, 2>::new();
        collect(&mut log, None, &anchors, boot, &mut out).unwrap();
        assert_eq!(out.len(), 1, "one frame holds both kinds");
        let got: Vec<(u32, bool)> =
            out[0].records.iter().map(|r| (r.seq, matches!(r.values, Values::Probes { .. }))).collect();
        assert_eq!(got, vec![(4, false), (5, true), (6, false), (7, true), (8, false), (9, true)]);
        assert_eq!(out[0].records[1].values, Values::Probes { temps: [Some(-1800), None, None, None] });
        assert_eq!(out[0].records[1].time, 4_999);
    }

    #[test]
    fn longer_records_fill_frames_by_size() {
        let size = 4 * crate::log::SECTOR_SIZE;
        let mut log = Log::open(MockFlash::new(size as usize), 0, size).unwrap();
        log.append(0, Payload::Boot).unwrap(); // seq 1
        log.append(1, Payload::Anchor { epoch: 5_000 }).unwrap(); // 2
        for i in 0..20 {
            let press = if i == 1 { None } else { Some(100_000 + i) };
            log.append(60 * i, Payload::Reading { temp: Some(i as i16), hum: None, press }).unwrap();
        }
        let boot = log.boot();
        let mut anchors = Anchors::<4>::default();
        anchors.insert(Anchor { boot, uptime: 1, epoch: 5_000 });
        let mut out = heapless::Vec::<Data, 4>::new();
        collect(&mut log, None, &anchors, boot, &mut out).unwrap();

        let all: Vec<&DataRecord> = out.iter().flat_map(|d| d.records.iter()).collect();
        assert_eq!(all.len(), 20);
        assert_eq!(*all[0], DataRecord { seq: 3, time: 4_999, values: Values::Main { temp: Some(0), hum: None, press: Some(100_000) } });
        assert_eq!(all[1].values, Values::Main { temp: Some(1), hum: None, press: None });
        assert!(out.iter().all(|d| d.encoded_len() <= crate::frame::MAX_PAYLOAD));
        assert!(out[0].records.len() < MAX_RECORDS, "longer records, fewer per frame");
    }

    #[test]
    fn holds_back_current_boot_until_anchor() {
        let (mut log, mut anchors) = setup();
        let boot = log.boot(); // 3: the boot that `setup` opened but never wrote
        log.append(0, Payload::Boot).unwrap(); // seq 59
        for i in 0..3 {
            log.append(i * 60, reading(0)).unwrap(); // seq 60..62
        }
        let mut out = heapless::Vec::<Data, 8>::new();
        collect(&mut log, Some(58), &anchors, boot, &mut out).unwrap();
        assert!(out.is_empty(), "no time yet for the current boot");

        anchors.insert(Anchor { boot, uptime: 0, epoch: 2_000_000 });
        collect(&mut log, Some(58), &anchors, boot, &mut out).unwrap();
        assert_eq!(out.len(), 1);
        let got: Vec<(u32, u32)> = out[0].records.iter().map(|r| (r.seq, r.time)).collect();
        assert_eq!(got, vec![(60, 2_000_000), (61, 2_000_060), (62, 2_000_120)]);
    }
}
