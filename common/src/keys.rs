//! The device's keys, kept in their own flash sector (the `keys` partition),
//! not in the firmware image. See DESIGN.md, "Pairing".
//!
//! ```text
//! 0..4    magic "HSK1"
//! 4       flags: bit 0 net, bit 1 gateway, bit 2 server
//! 5..21   network key (AES-128)
//! 21..53  gateway Ed25519 secret key (the gateway only)
//! 53..85  server Ed25519 public key, pinned on first contact (the gateway only)
//! 85      crc8 of 0..85
//! ```
//!
//! Erased flash (all 0xFF) or a bad crc reads as "no keys".

use embedded_storage::nor_flash::NorFlash;

use crate::crc::crc8;
use crate::pairing::NetKey;

const MAGIC: &[u8; 4] = b"HSK1";
pub const LEN: usize = 86;
/// LEN rounded up to whole words: the ESP32's flash reads and writes 4 bytes
/// at a time and refuses anything else.
const STORED: usize = LEN.next_multiple_of(4);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Keys {
    /// The radio network key: a node gets it by pairing, the gateway makes it
    /// (or restores it from the server).
    pub net: Option<NetKey>,
    /// The gateway's signing key (its public key is what the server approves).
    pub gateway: Option<[u8; 32]>,
    /// The server's public key, pinned on the first signed response.
    pub server: Option<[u8; 32]>,
}

impl Keys {
    pub fn encode(&self) -> [u8; LEN] {
        let mut b = [0u8; LEN];
        b[..4].copy_from_slice(MAGIC);
        b[4] = self.net.is_some() as u8 | (self.gateway.is_some() as u8) << 1 | (self.server.is_some() as u8) << 2;
        b[5..21].copy_from_slice(&self.net.unwrap_or_default());
        b[21..53].copy_from_slice(&self.gateway.unwrap_or_default());
        b[53..85].copy_from_slice(&self.server.unwrap_or_default());
        b[85] = crc8(&b[..85]);
        b
    }

    pub fn decode(b: &[u8; LEN]) -> Self {
        if &b[..4] != MAGIC || crc8(&b[..85]) != b[85] {
            return Self::default();
        }
        let f = b[4];
        Keys {
            net: (f & 1 != 0).then(|| b[5..21].try_into().unwrap_or_default()),
            gateway: (f & 2 != 0).then(|| b[21..53].try_into().unwrap_or_default()),
            server: (f & 4 != 0).then(|| b[53..85].try_into().unwrap_or_default()),
        }
    }

    /// Read from the sector at `base`.
    pub fn read<F: NorFlash>(flash: &mut F, base: u32) -> Result<Self, F::Error> {
        let mut b = [0u8; STORED];
        flash.read(base, &mut b[..LEN.next_multiple_of(F::READ_SIZE)])?;
        Ok(Self::decode(b[..LEN].try_into().expect("LEN")))
    }

    /// Replace the sector at `base` (erase, write). A power cut in between
    /// leaves no keys: the device pairs again.
    pub fn write<F: NorFlash>(&self, flash: &mut F, base: u32) -> Result<(), F::Error> {
        flash.erase(base, base + F::ERASE_SIZE as u32)?;
        // Writes must be a multiple of the write size: pad with erased bytes.
        let mut b = [0xFFu8; STORED];
        b[..LEN].copy_from_slice(&self.encode());
        flash.write(base, &b[..LEN.next_multiple_of(F::WRITE_SIZE)])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log::mock::MockFlash;

    #[test]
    fn roundtrip_and_blank() {
        let mut f = MockFlash::new(8192);
        assert_eq!(Keys::read(&mut f, 4096).unwrap(), Keys::default(), "erased flash: no keys");
        let k = Keys { net: Some([1; 16]), gateway: None, server: Some([3; 32]) };
        k.write(&mut f, 4096).unwrap();
        assert_eq!(Keys::read(&mut f, 4096).unwrap(), k);
        let k2 = Keys { gateway: Some([2; 32]), ..k };
        k2.write(&mut f, 4096).unwrap();
        assert_eq!(Keys::read(&mut f, 4096).unwrap(), k2, "rewrite");
        let mut b = k2.encode();
        b[10] ^= 1;
        assert_eq!(Keys::decode(&b), Keys::default(), "bad crc");
    }
}
