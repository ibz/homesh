//! The device's keys in the `keys` flash partition (`homesh_common::keys`).
//! The flash belongs to the log, so reads and writes go through it.

use core::cell::Cell;

use embassy_sync::blocking_mutex::Mutex as BlockingMutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use homesh_common::keys::Keys;
use log::error;

use crate::sensing::{FlashLog, SharedLog};

/// Offset of the keys sector, found at boot.
static BASE: BlockingMutex<CriticalSectionRawMutex, Cell<u32>> = BlockingMutex::new(Cell::new(0));

pub fn init(base: u32) {
    BASE.lock(|b| b.set(base));
}

/// The stored keys; none if the sector is blank or can't be read.
pub fn read(log: &mut FlashLog) -> Keys {
    Keys::read(log.flash_mut(), BASE.lock(|b| b.get())).unwrap_or_else(|e| {
        error!("cannot read keys: {e:?}");
        Keys::default()
    })
}

pub fn write(log: &mut FlashLog, keys: &Keys) -> bool {
    match keys.write(log.flash_mut(), BASE.lock(|b| b.get())) {
        Ok(()) => true,
        Err(e) => {
            error!("cannot write keys: {e:?}");
            false
        }
    }
}

/// Change the stored keys. True only if they read back as written.
pub async fn update(log: &SharedLog, f: impl FnOnce(&mut Keys)) -> bool {
    let mut l = log.lock().await;
    let mut k = read(&mut l);
    f(&mut k);
    if !write(&mut l, &k) {
        return false;
    }
    let back = read(&mut l);
    if back != k {
        error!("keys didn't read back as written");
        return false;
    }
    true
}
