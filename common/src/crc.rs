/// CRC-8, polynomial 0x31, init 0xFF (the Sensirion CRC; also used for log entries).
pub fn crc8(data: &[u8]) -> u8 {
    let mut crc: u8 = 0xFF;
    for &b in data {
        crc ^= b;
        for _ in 0..8 {
            crc = if crc & 0x80 != 0 { (crc << 1) ^ 0x31 } else { crc << 1 };
        }
    }
    crc
}

#[cfg(test)]
mod tests {
    #[test]
    fn sensirion_example() {
        // From the SHT4x datasheet: CRC(0xBEEF) = 0x92.
        assert_eq!(super::crc8(&[0xBE, 0xEF]), 0x92);
    }
}
