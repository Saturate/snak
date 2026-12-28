//! "Report a bug": a zip with the version, OS, the end of the log with
//! names, tokens and ids taken out, and a screenshot if the user picks one.
//! The user reads and edits it first; nothing leaves the machine unless they
//! attach it to an issue themselves. `tools/unpack-report` opens it.

mod dialog;
mod scrub;
mod zip;

use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::Path;

pub use dialog::ReportDialog;
pub use scrub::Scrubber;

pub const NEW_ISSUE_URL: &str = "https://github.com/Saturate/snak/issues/new";
const ISSUE_TEMPLATE: &str = "bug.yml";
const VERSION_FIELD: &str = "version";
/// GitHub answers 414 above about 8 KB of URL; stay well under it.
pub const MAX_URL_LEN: usize = 6000;
pub const LOG_LINES: usize = 200;
/// Enough bytes from the end of the log for [`LOG_LINES`] long lines.
const LOG_READ_BYTES: u64 = 256 * 1024;
pub const MAX_SCREENSHOT_BYTES: usize = 10 * 1024 * 1024;
pub const REPORT_FILE: &str = "report.txt";
pub const LOG_FILE: &str = "snak.log";
const PNG_MAGIC: &[u8] = b"\x89PNG\r\n\x1a\n";
const JPEG_MAGIC: &[u8] = b"\xff\xd8\xff";

/// A log for the demo workspace, so screenshots and agent runs never show
/// the user's own log. It carries the kinds of thing the scrubber removes.
pub const DEMO_LOG: &str = "\
2026-12-28T09:12:03.114Z  INFO snak: Snak starting version=0.3.0
2026-12-28T09:12:03.402Z  INFO snak::teams::auth: signed in from /Users/demo/Library/Application Support/Snak
2026-12-28T09:12:04.019Z DEBUG snak::teams::http: GET https://teams.example.com/api/chats?skiptoken=abc123 status=200
2026-12-28T09:12:04.551Z  WARN snak::teams::trouter: reconnecting attempt=2 Authorization: Bearer eyJ0eXAiOiJKV1QiLCJhbGciOi
2026-12-28T09:12:05.870Z DEBUG snak::teams::events: typing in 19:3f2a9c1e-7b44-4d2a-9a10-0c5e7d8b9f01@thread.v2 by Maja Holm
2026-12-28T09:12:06.002Z  WARN snak::teams::graph: photo for jonas.berg@example.com failed status=404
2026-12-28T09:12:07.331Z ERROR snak::app: image decode failed: unsupported format
";

/// The version and platform, as the bug template asks for them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Environment {
    pub version: String,
    pub os: String,
    pub arch: String,
}

impl Environment {
    pub fn current() -> Self {
        Self {
            version: env!("CARGO_PKG_VERSION").to_string(),
            os: os_name(),
            arch: arch_name(std::env::consts::OS, std::env::consts::ARCH),
        }
    }

    /// "0.3.0, macOS 15.2 (Apple Silicon)", the bug template's format.
    pub fn line(&self) -> String {
        format!("{}, {} ({})", self.version, self.os, self.arch)
    }
}

#[cfg(target_os = "macos")]
fn os_name() -> String {
    let version = std::process::Command::new("sw_vers")
        .arg("-productVersion")
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
        .filter(|v| !v.is_empty() && v.len() < 32);
    match version {
        Some(version) => format!("macOS {version}"),
        None => "macOS".to_string(),
    }
}

#[cfg(not(target_os = "macos"))]
fn os_name() -> String {
    std::env::consts::OS.to_string()
}

fn arch_name(os: &str, arch: &str) -> String {
    match (os, arch) {
        ("macos", "aarch64") => "Apple Silicon".to_string(),
        ("macos", "x86_64") => "Intel".to_string(),
        _ => arch.to_string(),
    }
}

/// The last `lines` lines of `text`.
pub fn tail(text: &str, lines: usize) -> &str {
    let trimmed = text.trim_end_matches('\n');
    match trimmed.rmatch_indices('\n').nth(lines.saturating_sub(1)) {
        Some((at, _)) if lines > 0 => &trimmed[at + 1..],
        _ if lines == 0 => "",
        _ => trimmed,
    }
}

/// The end of the log file, or `None` when there is none to read.
pub fn read_log_end(path: &Path) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() {
        return None;
    }
    let start = metadata.len().saturating_sub(LOG_READ_BYTES);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    file.take(LOG_READ_BYTES).read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let text = if start > 0 {
        text.split_once('\n').map_or("", |(_, rest)| rest)
    } else {
        &text
    };
    Some(text.to_string())
}

/// The scrubbed tail of `log`, as the dialog shows it for review.
pub fn scrubbed_tail(log: &str, scrubber: &Scrubber) -> String {
    tail(log, LOG_LINES)
        .lines()
        .map(|line| scrubber.scrub(line))
        .collect::<Vec<_>>()
        .join("\n")
}

/// When a report was made, in UTC like the log's own timestamps.
pub fn created_now() -> String {
    chrono::Utc::now().format("%Y-%m-%d %H:%M UTC").to_string()
}

/// `report.txt`: what the zip holds and where it came from.
pub fn report_text(env: &Environment, created: &str, screenshot: Option<&Screenshot>) -> String {
    let screenshot = match screenshot {
        Some(shot) => shot.name,
        None => "none",
    };
    format!(
        "Snak bug report\n\
         Version: {}\n\
         OS: {} ({})\n\
         Created: {created}\n\
         Log: {LOG_FILE}, the last {LOG_LINES} lines, scrubbed, then reviewed by the user\n\
         Screenshot: {screenshot}\n",
        env.version, env.os, env.arch
    )
}

/// The zip's file name, from the local time it was made.
pub fn zip_name(stamp: &str) -> String {
    format!("snak-report-{stamp}.zip")
}

/// The zip to attach: `report.txt`, `snak.log` and the screenshot, if any.
pub fn bundle(report: &str, log: &str, screenshot: Option<&Screenshot>) -> Vec<u8> {
    let mut entries: Vec<(&str, &[u8])> =
        vec![(REPORT_FILE, report.as_bytes()), (LOG_FILE, log.as_bytes())];
    if let Some(shot) = screenshot {
        entries.push((shot.name, &shot.bytes));
    }
    zip::store(&entries)
}

/// GitHub's new-issue page on the bug template, with the version field
/// filled in. Nothing else goes in the URL: the log travels in the zip.
pub fn issue_url(env: &Environment) -> String {
    let base = format!("{NEW_ISSUE_URL}?template={ISSUE_TEMPLATE}&{VERSION_FIELD}=");
    let mut url = base.clone();
    for c in env.line().chars() {
        let mut buf = [0; 4];
        let encoded = percent_encode(c.encode_utf8(&mut buf));
        if url.len() + encoded.len() > MAX_URL_LEN {
            break;
        }
        url.push_str(&encoded);
    }
    url
}

fn percent_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// A picture the user chose to attach.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Screenshot {
    pub name: &'static str,
    pub bytes: Vec<u8>,
}

impl Screenshot {
    /// Reads a picture the user picked: a regular file, at most
    /// [`MAX_SCREENSHOT_BYTES`], without reading past that.
    pub fn read(path: &Path) -> Result<Self, &'static str> {
        const UNREADABLE: &str = "Couldn't read that file";
        let file = std::fs::File::open(path).map_err(|_| UNREADABLE)?;
        if !file.metadata().map_err(|_| UNREADABLE)?.is_file() {
            return Err("Pick a PNG or JPEG file");
        }
        let limit = u64::try_from(MAX_SCREENSHOT_BYTES + 1).unwrap_or(u64::MAX);
        let mut bytes = Vec::new();
        file.take(limit)
            .read_to_end(&mut bytes)
            .map_err(|_| UNREADABLE)?;
        Self::from_bytes(bytes)
    }

    /// Accepts PNG and JPEG up to [`MAX_SCREENSHOT_BYTES`], by content.
    pub fn from_bytes(bytes: Vec<u8>) -> Result<Self, &'static str> {
        if bytes.len() > MAX_SCREENSHOT_BYTES {
            return Err("The screenshot is larger than 10 MB");
        }
        let name = if bytes.starts_with(PNG_MAGIC) {
            "screenshot.png"
        } else if bytes.starts_with(JPEG_MAGIC) {
            "screenshot.jpg"
        } else {
            return Err("Pick a PNG or JPEG screenshot");
        };
        Ok(Self { name, bytes })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env() -> Environment {
        Environment {
            version: "0.3.0".into(),
            os: "macOS 15.2".into(),
            arch: "Apple Silicon".into(),
        }
    }

    #[test]
    fn the_environment_line_matches_the_bug_template() {
        assert_eq!(env().line(), "0.3.0, macOS 15.2 (Apple Silicon)");
        assert_eq!(arch_name("macos", "x86_64"), "Intel");
        assert_eq!(arch_name("linux", "aarch64"), "aarch64");
    }

    #[test]
    fn tail_keeps_the_last_lines() {
        assert_eq!(tail("a\nb\nc\n", 2), "b\nc");
        assert_eq!(tail("a\nb", 5), "a\nb");
        assert_eq!(tail("a\nb", 0), "");
    }

    #[test]
    fn issue_url_opens_the_bug_template_with_the_version_encoded() {
        assert_eq!(
            issue_url(&env()),
            "https://github.com/Saturate/snak/issues/new?template=bug.yml&version=0.3.0%2C%20macOS%2015.2%20%28Apple%20Silicon%29"
        );
    }

    #[test]
    fn issue_url_stays_under_the_length_cap() {
        let long = Environment {
            os: "ø&?#".repeat(5000),
            ..env()
        };
        let url = issue_url(&long);
        assert!(url.len() <= MAX_URL_LEN, "{} bytes", url.len());
        let (_, query) = url.split_once('?').unwrap_or_default();
        assert!(!query.contains(['?', '#', ' ']), "{query}");
        assert_eq!(query.matches('&').count(), 1);
    }

    #[test]
    fn the_report_never_names_the_home_folder() {
        let home = std::env::home_dir().unwrap_or_else(|| "/Users/alice".into());
        let scrubber = Scrubber::new(Some(&home), []);
        let log = format!(
            "ERROR snak: cannot open {}/Library/Logs/Snak/snak.log\n",
            home.display()
        );
        let scrubbed = scrubbed_tail(&log, &scrubber);
        assert!(!scrubbed.contains(&*home.to_string_lossy()), "{scrubbed}");
        assert!(
            scrubbed.contains("~/Library/Logs/Snak/snak.log"),
            "{scrubbed}"
        );
    }

    #[test]
    fn the_demo_log_comes_out_clean() {
        let scrubber = Scrubber::new(None, ["Maja Holm".into(), "Jonas Berg".into()]);
        let scrubbed = scrubbed_tail(DEMO_LOG, &scrubber);
        for leak in [
            "/Users/demo",
            "abc123",
            "eyJ0eX",
            "3f2a9c1e",
            "Maja",
            "jonas.berg@",
        ] {
            assert!(!scrubbed.contains(leak), "{leak} left in:\n{scrubbed}");
        }
        assert!(scrubbed.contains("status=404"));
    }

    #[test]
    fn only_png_and_jpeg_screenshots_are_taken() {
        assert_eq!(
            Screenshot::from_bytes(b"\x89PNG\r\n\x1a\nrest".to_vec()).map(|s| s.name),
            Ok("screenshot.png")
        );
        assert_eq!(
            Screenshot::from_bytes(b"\xff\xd8\xff\xe0".to_vec()).map(|s| s.name),
            Ok("screenshot.jpg")
        );
        assert!(Screenshot::from_bytes(b"GIF89a".to_vec()).is_err());
        assert!(Screenshot::from_bytes(vec![0; MAX_SCREENSHOT_BYTES + 1]).is_err());
    }

    #[test]
    fn screenshots_are_read_from_regular_files_only_and_up_to_the_cap() {
        let dir = std::env::temp_dir().join(format!("snak-shot-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).ok();
        let big = dir.join("big.png");
        let mut bytes = PNG_MAGIC.to_vec();
        bytes.resize(MAX_SCREENSHOT_BYTES + 10, 0);
        std::fs::write(&big, &bytes).ok();
        let small = dir.join("small.png");
        std::fs::write(&small, PNG_MAGIC).ok();
        let folder = Screenshot::read(&dir);
        let too_big = Screenshot::read(&big);
        let fine = Screenshot::read(&small);
        std::fs::remove_dir_all(&dir).ok();
        assert!(folder.is_err());
        assert!(too_big.is_err());
        assert_eq!(fine.map(|s| s.name), Ok("screenshot.png"));
    }

    #[test]
    fn the_bundle_holds_the_report_log_and_screenshot() {
        let shot = Screenshot::from_bytes(b"\x89PNG\r\n\x1a\n".to_vec()).ok();
        let zip = bundle("report", "log", shot.as_ref());
        let text = String::from_utf8_lossy(&zip);
        for name in [REPORT_FILE, LOG_FILE, "screenshot.png"] {
            assert!(text.contains(name), "{name} missing");
        }
    }

    #[test]
    fn the_log_end_starts_at_a_whole_line() {
        let dir = std::env::temp_dir().join(format!("snak-report-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).ok();
        let path = dir.join("snak.log");
        let line = "x".repeat(99) + "\n";
        let body = line.repeat(usize::try_from(LOG_READ_BYTES / 100 + 50).unwrap_or(3000));
        std::fs::write(&path, format!("partial{body}")).ok();
        let read = read_log_end(&path).unwrap_or_default();
        std::fs::remove_dir_all(&dir).ok();
        assert!(
            read.lines().all(|l| l.len() == 99),
            "a cut line came through"
        );
        assert!(!read.is_empty());
    }

    #[test]
    fn a_folder_is_not_read_as_the_log() {
        assert_eq!(read_log_end(&std::env::temp_dir()), None);
    }
}
