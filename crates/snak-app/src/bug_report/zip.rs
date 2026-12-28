//! A zip of uncompressed entries, enough for a bug report: `unzip`, Finder
//! and `unpack-report` all open it.

const LOCAL_HEADER: u32 = 0x0403_4b50;
const CENTRAL_HEADER: u32 = 0x0201_4b50;
const END_OF_CENTRAL: u32 = 0x0605_4b50;
const VERSION: u16 = 20;
const STORED: u16 = 0;
const UTF8_NAMES: u16 = 1 << 11;
const DOS_DATE_1980_01_01: u16 = 0x0021;

/// The zip holding `entries` as `(name, bytes)`, in order. Every entry is
/// dated 1980-01-01, so the same input always gives the same bytes.
pub fn store(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, bytes) in entries {
        let offset = u32_len(out.len());
        let crc = crc32(bytes);
        let size = u32_len(bytes.len());
        let name_len = u16_len(name.len());

        put32(&mut out, LOCAL_HEADER);
        put_common(&mut out, crc, size, name_len);
        put16(&mut out, 0);
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(bytes);

        put32(&mut central, CENTRAL_HEADER);
        put16(&mut central, VERSION);
        put_common(&mut central, crc, size, name_len);
        put16(&mut central, 0);
        put16(&mut central, 0);
        put16(&mut central, 0);
        put16(&mut central, 0);
        put32(&mut central, 0);
        put32(&mut central, offset);
        central.extend_from_slice(name.as_bytes());
    }
    let central_offset = u32_len(out.len());
    let central_size = u32_len(central.len());
    out.extend_from_slice(&central);
    let count = u16_len(entries.len());
    put32(&mut out, END_OF_CENTRAL);
    put16(&mut out, 0);
    put16(&mut out, 0);
    put16(&mut out, count);
    put16(&mut out, count);
    put32(&mut out, central_size);
    put32(&mut out, central_offset);
    put16(&mut out, 0);
    out
}

fn put_common(out: &mut Vec<u8>, crc: u32, size: u32, name_len: u16) {
    put16(out, VERSION);
    put16(out, UTF8_NAMES);
    put16(out, STORED);
    put16(out, 0);
    put16(out, DOS_DATE_1980_01_01);
    put32(out, crc);
    put32(out, size);
    put32(out, size);
    put16(out, name_len);
}

fn put16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn u32_len(len: usize) -> u32 {
    u32::try_from(len).unwrap_or(u32::MAX)
}

fn u16_len(len: usize) -> u16 {
    u16::try_from(len).unwrap_or(u16::MAX)
}

/// CRC-32 as zip uses it (IEEE, reflected).
pub fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_matches_the_published_check_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn same_entries_give_the_bytes_unpack_report_is_tested_against() {
        let zip = store(&[
            ("report.txt", b"Snak bug report\n".as_slice()),
            ("snak.log", b"INFO snak: started\n".as_slice()),
        ]);
        assert_eq!(
            zip,
            include_bytes!("../../../../tools/unpack-report/tests/report.zip")
        );
    }
}
