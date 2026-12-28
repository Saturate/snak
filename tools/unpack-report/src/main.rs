//! unpack-report <snak-report.zip> [out dir]: checks a bug report zip from
//! Snak's "Report a bug", writes its files into a new folder and prints
//! report.txt. Only the files Snak writes are taken, so a zip someone edited
//! can't place files elsewhere.

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const LOCAL_HEADER: u32 = 0x0403_4b50;
const CENTRAL_HEADER: u32 = 0x0201_4b50;
const END_OF_CENTRAL: u32 = 0x0605_4b50;
const STORED: u16 = 0;
const UTF8_NAMES_FLAG: u16 = 1 << 11;
const LOCAL_HEADER_LEN: usize = 30;
const CENTRAL_HEADER_LEN: usize = 46;
/// A central header has "version made by" before the fields it shares
/// with a local header.
const CENTRAL_SHIFT: usize = 2;
const END_OF_CENTRAL_LEN: usize = 22;
const MAX_COMMENT_LEN: usize = u16::MAX as usize;
const ALLOWED: &[&str] = &["report.txt", "snak.log", "screenshot.png", "screenshot.jpg"];
const REPORT: &str = "report.txt";
const MAX_ENTRY_BYTES: usize = 16 * 1024 * 1024;
const MAX_ZIP_BYTES: u64 = 64 * 1024 * 1024;
const PNG_MAGIC: &[u8] = b"\x89PNG\r\n\x1a\n";
const JPEG_MAGIC: &[u8] = b"\xff\xd8\xff";

#[derive(Debug, PartialEq, Eq)]
struct Entry {
    name: String,
    data: Vec<u8>,
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("unpack-report: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let mut args = std::env::args_os().skip(1);
    let Some(zip) = args.next().map(PathBuf::from) else {
        return Err("usage: unpack-report <snak-report.zip> [out dir]".into());
    };
    let out = args
        .next()
        .map_or_else(|| zip.with_extension(""), PathBuf::from);
    let bytes = read_capped(&zip)?;
    let entries = parse(&bytes)?;
    write_all(&out, &entries)?;
    for entry in &entries {
        if entry.name == REPORT {
            print!("{}", printable(&String::from_utf8_lossy(&entry.data)));
        }
    }
    println!();
    for entry in &entries {
        println!("{}", out.join(&entry.name).display());
    }
    Ok(())
}

/// The zip's bytes, from a regular file of at most [`MAX_ZIP_BYTES`].
fn read_capped(path: &Path) -> Result<Vec<u8>, String> {
    let file =
        std::fs::File::open(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let is_file = file
        .metadata()
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?
        .is_file();
    if !is_file {
        return Err(format!("{} is not a file", path.display()));
    }
    let mut bytes = Vec::new();
    file.take(MAX_ZIP_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_ZIP_BYTES {
        return Err(format!("{} is larger than 64 MB", path.display()));
    }
    Ok(bytes)
}

/// Text from the zip with control characters other than newline and tab
/// replaced, so it can't drive the terminal (colours, clipboard, links).
fn printable(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_control() && c != '\n' && c != '\t' {
                char::REPLACEMENT_CHARACTER
            } else {
                c
            }
        })
        .collect()
}

/// Writes the entries into `out`, which must not exist yet. On unix the
/// folder is owner-only and so are the files: a log is still private.
fn write_all(out: &Path, entries: &[Entry]) -> Result<(), String> {
    let mut folder = std::fs::DirBuilder::new();
    let mut file = std::fs::OpenOptions::new();
    file.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
        folder.mode(0o700);
        file.mode(0o600);
    }
    folder
        .create(out)
        .map_err(|e| format!("cannot create {}: {e}", out.display()))?;
    for entry in entries {
        let path = out.join(&entry.name);
        file.open(&path)
            .and_then(|mut file| std::io::Write::write_all(&mut file, &entry.data))
            .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    }
    Ok(())
}

fn parse(bytes: &[u8]) -> Result<Vec<Entry>, String> {
    let mut entries: Vec<Entry> = Vec::new();
    let mut listed: Vec<Listed> = Vec::new();
    let mut at = 0;
    loop {
        let signature = u32_at(bytes, at)?;
        if signature == CENTRAL_HEADER || signature == END_OF_CENTRAL {
            break;
        }
        if signature != LOCAL_HEADER {
            return Err("not a Snak report: unexpected data in the zip".into());
        }
        let (entry, local, next) = read_local_entry(bytes, at)?;
        if entries.iter().any(|e| e.name == entry.name) {
            return Err(format!("{} appears twice", entry.name));
        }
        entries.push(entry);
        listed.push(local);
        at = next;
    }
    check_directory(bytes, at, &listed)?;
    if !entries.iter().any(|e| e.name == REPORT) {
        return Err("not a Snak report: report.txt is missing".into());
    }
    Ok(entries)
}

/// The fixed part of a local or central header that both share.
struct Header {
    flags: u16,
    method: u16,
    crc: u32,
    compressed: usize,
    size: usize,
    name_len: usize,
    extra_len: usize,
}

/// Reads the shared header fields, which start `shift` bytes later in a
/// central header than in a local one.
fn read_header(bytes: &[u8], at: usize, shift: usize) -> Result<Header, String> {
    let at = at + shift;
    Ok(Header {
        flags: u16_at(bytes, at + 6)?,
        method: u16_at(bytes, at + 8)?,
        crc: u32_at(bytes, at + 14)?,
        compressed: usize_at(bytes, at + 18)?,
        size: usize_at(bytes, at + 22)?,
        name_len: usize::from(u16_at(bytes, at + 26)?),
        extra_len: usize::from(u16_at(bytes, at + 28)?),
    })
}

/// Snak writes plain entries: stored, not encrypted, no data descriptor.
fn check_plain(header: &Header) -> Result<(), String> {
    let plain = header.flags & !UTF8_NAMES_FLAG == 0
        && header.method == STORED
        && header.compressed == header.size;
    if plain { Ok(()) } else { Err(REPACKED.into()) }
}

/// One local entry: its file, how the local header lists it, and where
/// the next header starts.
fn read_local_entry(bytes: &[u8], at: usize) -> Result<(Entry, Listed, usize), String> {
    let header = read_header(bytes, at, 0)?;
    check_plain(&header)?;
    if header.size > MAX_ENTRY_BYTES {
        return Err("an entry is larger than 16 MB".into());
    }
    let name_start = at + LOCAL_HEADER_LEN;
    let name = allowed_name(slice(bytes, name_start, header.name_len)?)?;
    let data_start = name_start + header.name_len + header.extra_len;
    check_picture(name, bytes, data_start)?;
    let data = slice(bytes, data_start, header.size)?;
    if crc32(data) != header.crc {
        return Err(format!("{name} is damaged: its checksum doesn't match"));
    }
    let local = Listed {
        name: name.to_string(),
        size: header.size,
        offset: at,
        crc: header.crc,
    };
    let entry = Entry {
        name: name.to_string(),
        data: data.to_vec(),
    };
    Ok((entry, local, data_start + header.size))
}

fn allowed_name(name: &[u8]) -> Result<&str, String> {
    let name = std::str::from_utf8(name).map_err(|_| "an entry name isn't UTF-8")?;
    if ALLOWED.contains(&name) {
        Ok(name)
    } else {
        Err(format!(
            "unexpected entry {name:?}; Snak writes only {ALLOWED:?}"
        ))
    }
}

/// A screenshot entry must start like the picture its name says.
fn check_picture(name: &str, bytes: &[u8], data_start: usize) -> Result<(), String> {
    let magic = match name {
        "screenshot.png" => PNG_MAGIC,
        "screenshot.jpg" => JPEG_MAGIC,
        _ => return Ok(()),
    };
    if data_starts_with(bytes, data_start, magic) {
        Ok(())
    } else {
        Err(format!("{name} is not the picture its name says"))
    }
}

/// An entry as one of the zip's two listings gives it.
#[derive(Debug, PartialEq, Eq)]
struct Listed {
    name: String,
    size: usize,
    offset: usize,
    crc: u32,
}

const REPACKED: &str = "this zip was repacked, compressed or encrypted; Snak writes plain entries only, so open it with `unzip` and read it by hand";

const DIRECTORY_MISMATCH: &str =
    "the zip's directory doesn't match its entries, so other tools would show different files";

/// The central directory, which `unzip` and Finder read, must list exactly
/// the entries read from the local headers, starting where they end.
fn check_directory(bytes: &[u8], entries_end: usize, listed: &[Listed]) -> Result<(), String> {
    let directory = read_end_of_central(bytes)?;
    let fits = directory.count == listed.len()
        && directory.start == entries_end
        && directory.start.checked_add(directory.size) == Some(directory.end);
    if !fits {
        return Err(DIRECTORY_MISMATCH.into());
    }
    let mut at = directory.start;
    for local in listed {
        let (central, next) = read_central_entry(bytes, at)?;
        if central != *local {
            return Err(DIRECTORY_MISMATCH.into());
        }
        at = next;
    }
    if at != directory.end {
        return Err(DIRECTORY_MISMATCH.into());
    }
    Ok(())
}

/// What the end-of-central-directory record says, and where it starts.
struct EndOfCentral {
    end: usize,
    count: usize,
    size: usize,
    start: usize,
}

fn read_end_of_central(bytes: &[u8]) -> Result<EndOfCentral, String> {
    let end = find_end_of_central(bytes).ok_or("not a zip: its directory is missing")?;
    let disk = u16_at(bytes, end + 4)?;
    let directory_disk = u16_at(bytes, end + 6)?;
    let count_here = usize::from(u16_at(bytes, end + 8)?);
    let count = usize::from(u16_at(bytes, end + 10)?);
    if disk != 0 || directory_disk != 0 || count_here != count {
        return Err("a zip split over several disks is not a Snak report".into());
    }
    Ok(EndOfCentral {
        end,
        count,
        size: usize_at(bytes, end + 12)?,
        start: usize_at(bytes, end + 16)?,
    })
}

/// One central directory entry as it lists its file, and where the next
/// entry starts.
fn read_central_entry(bytes: &[u8], at: usize) -> Result<(Listed, usize), String> {
    if u32_at(bytes, at)? != CENTRAL_HEADER {
        return Err(DIRECTORY_MISMATCH.into());
    }
    let header = read_header(bytes, at, CENTRAL_SHIFT)?;
    check_plain(&header)?;
    let comment_len = usize::from(u16_at(bytes, at + 32)?);
    let offset = usize_at(bytes, at + 42)?;
    let name = slice(bytes, at + CENTRAL_HEADER_LEN, header.name_len)?;
    let listed = Listed {
        name: String::from_utf8_lossy(name).into_owned(),
        size: header.size,
        offset,
        crc: header.crc,
    };
    let next = at + CENTRAL_HEADER_LEN + header.name_len + header.extra_len + comment_len;
    Ok((listed, next))
}

/// Where the end-of-central-directory record starts: the last one whose
/// comment runs exactly to the end of the file.
fn find_end_of_central(bytes: &[u8]) -> Option<usize> {
    let last = bytes.len().checked_sub(END_OF_CENTRAL_LEN)?;
    let first = last.saturating_sub(MAX_COMMENT_LEN);
    (first..=last).rev().find(|&at| {
        u32_at(bytes, at).is_ok_and(|sig| sig == END_OF_CENTRAL)
            && u16_at(bytes, at + 20)
                .is_ok_and(|comment| at + END_OF_CENTRAL_LEN + usize::from(comment) == bytes.len())
    })
}

fn data_starts_with(bytes: &[u8], start: usize, magic: &[u8]) -> bool {
    slice(bytes, start, magic.len()).is_ok_and(|head| head == magic)
}

fn slice(bytes: &[u8], start: usize, len: usize) -> Result<&[u8], String> {
    start
        .checked_add(len)
        .and_then(|end| bytes.get(start..end))
        .ok_or_else(|| "the zip is cut short".to_string())
}

fn u16_at(bytes: &[u8], at: usize) -> Result<u16, String> {
    let b = slice(bytes, at, 2)?;
    Ok(u16::from_le_bytes([b[0], b[1]]))
}

fn u32_at(bytes: &[u8], at: usize) -> Result<u32, String> {
    let b = slice(bytes, at, 4)?;
    Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn usize_at(bytes: &[u8], at: usize) -> Result<usize, String> {
    usize::try_from(u32_at(bytes, at)?).map_err(|_| "an entry size doesn't fit".to_string())
}

/// CRC-32 as zip uses it (IEEE, reflected).
fn crc32(bytes: &[u8]) -> u32 {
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

    const FIXTURE: &[u8] = include_bytes!("../tests/report.zip");

    #[test]
    fn reads_the_zip_snak_writes() {
        assert_eq!(
            parse(FIXTURE),
            Ok(vec![
                Entry {
                    name: "report.txt".into(),
                    data: b"Snak bug report\n".to_vec(),
                },
                Entry {
                    name: "snak.log".into(),
                    data: b"INFO snak: started\n".to_vec(),
                },
            ])
        );
    }

    fn renamed(from: &str, to: &str) -> Vec<u8> {
        assert_eq!(from.len(), to.len());
        let mut bytes = FIXTURE.to_vec();
        let at = bytes
            .windows(from.len())
            .position(|w| w == from.as_bytes())
            .unwrap_or_else(|| panic!("{from} not in the fixture"));
        bytes[at..at + to.len()].copy_from_slice(to.as_bytes());
        bytes
    }

    #[test]
    fn refuses_entries_snak_does_not_write() {
        let err = parse(&renamed("snak.log", "../a.log")).unwrap_err();
        assert!(err.contains("unexpected entry"), "{err}");
    }

    #[test]
    fn refuses_a_damaged_entry() {
        let err = parse(&renamed("started", "STARTED")).unwrap_err();
        assert!(err.contains("damaged"), "{err}");
    }

    #[test]
    fn control_characters_are_not_printed() {
        assert_eq!(
            printable("ok\n\tline \x1b[31mred\x1b]52;c;aGk=\x07 \u{9b}"),
            "ok\n\tline \u{fffd}[31mred\u{fffd}]52;c;aGk=\u{fffd} \u{fffd}"
        );
    }

    #[test]
    fn refuses_a_screenshot_that_is_not_a_picture() {
        let fake = store_for_test(&[("report.txt", b"r"), ("screenshot.png", b"not a png")]);
        let err = parse(&fake).err().unwrap_or_default();
        assert!(err.contains("not the picture"), "{err}");
        let real = store_for_test(&[("report.txt", b"r"), ("screenshot.png", PNG_MAGIC)]);
        assert!(parse(&real).is_ok());
    }

    #[test]
    fn refuses_a_zip_that_is_not_a_regular_file() {
        let err = read_capped(&std::env::temp_dir()).err().unwrap_or_default();
        assert!(err.contains("not a file"), "{err}");
    }

    /// A zip laid out the way Snak writes one.
    fn store_for_test(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for (name, data) in entries {
            let offset = u32::try_from(out.len()).unwrap_or(0);
            let mut common = vec![20, 0, 0, 0x08, 0, 0, 0, 0, 0x21, 0];
            common.extend_from_slice(&crc32(data).to_le_bytes());
            let len = u32::try_from(data.len()).unwrap_or(0).to_le_bytes();
            common.extend_from_slice(&len);
            common.extend_from_slice(&len);
            common.extend_from_slice(&u16::try_from(name.len()).unwrap_or(0).to_le_bytes());
            out.extend_from_slice(&LOCAL_HEADER.to_le_bytes());
            out.extend_from_slice(&common);
            out.extend_from_slice(&[0, 0]);
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(data);
            central.extend_from_slice(&CENTRAL_HEADER.to_le_bytes());
            central.extend_from_slice(&[20, 0]);
            central.extend_from_slice(&common);
            central.extend_from_slice(&[0; 12]);
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(name.as_bytes());
        }
        let start = u32::try_from(out.len()).unwrap_or(0);
        let size = u32::try_from(central.len()).unwrap_or(0);
        out.extend_from_slice(&central);
        let count = u16::try_from(entries.len()).unwrap_or(0).to_le_bytes();
        out.extend_from_slice(&END_OF_CENTRAL.to_le_bytes());
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(&count);
        out.extend_from_slice(&count);
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&start.to_le_bytes());
        out.extend_from_slice(&[0, 0]);
        out
    }

    #[test]
    fn the_test_writer_matches_the_fixture() {
        let zip = store_for_test(&[
            ("report.txt", b"Snak bug report\n"),
            ("snak.log", b"INFO snak: started\n"),
        ]);
        assert_eq!(zip, FIXTURE);
    }

    #[test]
    fn refuses_a_directory_that_lists_other_files() {
        let mut bytes = FIXTURE.to_vec();
        let at = bytes
            .windows(8)
            .rposition(|w| w == b"snak.log")
            .unwrap_or_default();
        bytes[at..at + 8].copy_from_slice(b"evil.exe");
        let err = parse(&bytes).err().unwrap_or_default();
        assert!(err.contains("directory doesn't match"), "{err}");
    }

    fn patched(at: usize, value: &[u8]) -> Vec<u8> {
        let mut bytes = FIXTURE.to_vec();
        bytes[at..at + value.len()].copy_from_slice(value);
        bytes
    }

    fn central_start() -> usize {
        FIXTURE
            .windows(4)
            .position(|w| w == CENTRAL_HEADER.to_le_bytes())
            .unwrap_or_default()
    }

    #[test]
    fn refuses_encrypted_entries() {
        let err = parse(&patched(6, &[1, 0])).err().unwrap_or_default();
        assert!(err.contains("encrypted"), "{err}");
        let err = parse(&patched(central_start() + 8, &[1, 8]))
            .err()
            .unwrap_or_default();
        assert!(err.contains("encrypted"), "{err}");
    }

    #[test]
    fn refuses_a_compressed_entry_in_the_directory() {
        let err = parse(&patched(central_start() + 10, &[8, 0]))
            .err()
            .unwrap_or_default();
        assert!(err.contains("compressed"), "{err}");
    }

    #[test]
    fn refuses_a_directory_checksum_that_differs() {
        let err = parse(&patched(central_start() + 16, &[0, 0, 0, 0]))
            .err()
            .unwrap_or_default();
        assert!(err.contains("directory doesn't match"), "{err}");
    }

    #[test]
    fn refuses_a_zip_split_over_disks() {
        let end = FIXTURE.len() - END_OF_CENTRAL_LEN;
        let err = parse(&patched(end + 4, &[1, 0])).err().unwrap_or_default();
        assert!(err.contains("several disks"), "{err}");
    }

    #[test]
    fn refuses_a_zip_without_its_directory() {
        let err = parse(&FIXTURE[..FIXTURE.len() - END_OF_CENTRAL_LEN])
            .err()
            .unwrap_or_default();
        assert!(err.contains("directory is missing"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn unpacked_files_are_owner_only() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = std::env::temp_dir().join(format!("unpack-report-mode-{}", std::process::id()));
        let entries = parse(FIXTURE).unwrap_or_default();
        let written = write_all(&dir, &entries);
        let mode = |p: &Path| {
            std::fs::metadata(p)
                .map(|m| m.permissions().mode() & 0o777)
                .unwrap_or(0)
        };
        let (folder, file) = (mode(&dir), mode(&dir.join("snak.log")));
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(written, Ok(()));
        assert_eq!((folder, file), (0o700, 0o600));
    }

    #[test]
    fn refuses_a_cut_short_zip() {
        let err = parse(&FIXTURE[..40]).unwrap_err();
        assert!(err.contains("cut short"), "{err}");
    }

    #[test]
    fn writes_into_a_new_folder_only() {
        let dir = std::env::temp_dir().join(format!("unpack-report-test-{}", std::process::id()));
        let entries = parse(FIXTURE).unwrap_or_default();
        let first = write_all(&dir, &entries);
        let second = write_all(&dir, &entries);
        let log = std::fs::read_to_string(dir.join("snak.log")).unwrap_or_default();
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(first, Ok(()));
        assert!(second.is_err());
        assert_eq!(log, "INFO snak: started\n");
    }
}
