//! W9: the Nasdaq Trader symbol directories, archived raw from the first day (`SOURCES.md` Nasdaq
//! Trader, DECISIONS D13). The site serves only the latest copy of each file, so the history is
//! built forward, one copy a day; the parse into `listings` (#35) runs later, from the raw files.
//! The only reading done here is [`check`]: is the body one of the two files, and whole.

use chrono::NaiveDateTime;

/// `(kind, url)` of the two files; `kind` is the manifest entity.
pub const FILES: [(&str, &str); 2] = [
    (
        "nasdaqlisted",
        "https://www.nasdaqtrader.com/dynamic/SymDir/nasdaqlisted.txt",
    ),
    (
        "otherlisted",
        "https://www.nasdaqtrader.com/dynamic/SymDir/otherlisted.txt",
    ),
];

/// `(kind, first line)`, as the live files had them on 2026-10-14 (`SOURCES.md` Nasdaq Trader).
const HEADERS: [(&str, &str); 2] = [
    (
        "nasdaqlisted",
        "Symbol|Security Name|Market Category|Test Issue|Financial Status|Round Lot Size|ETF|NextShares",
    ),
    (
        "otherlisted",
        "ACT Symbol|Security Name|Exchange|CQS Symbol|ETF|Round Lot Size|Test Issue|NASDAQ Symbol",
    ),
];

/// The last line is this, a time `MMDDYYYYHH:MM`, and `|` fillers.
const TRAILER: &str = "File Creation Time:";

/// The creation time in the trailer of a `kind` file, if `body` is the whole file. The file gives
/// Eastern time without a zone.
///
/// A fetch lands any non-empty 200 as data, so a maintenance page arrives here as a body.
///
/// # Errors
///
/// A message when the first line is not the header of `kind` (an HTML page, the other file), when
/// the last non-empty line is not the trailer (a download cut short), or when its time is unreadable.
pub fn check(kind: &str, body: &[u8]) -> Result<NaiveDateTime, String> {
    let (_, header) = HEADERS
        .iter()
        .find(|(k, _)| *k == kind)
        .ok_or_else(|| format!("unknown file {kind:?}"))?;
    let text = String::from_utf8_lossy(body);
    // The files end their lines with CRLF.
    let mut lines = text.lines().map(|l| l.trim_end_matches('\r'));
    let first = lines.next().unwrap_or_default();
    if first != *header {
        let shown: String = first.chars().take(60).collect();
        return Err(format!("not a {kind} file: first line {shown:?}"));
    }
    let last = lines
        .rev()
        .find(|l| !l.trim().is_empty())
        .ok_or("no trailer after the header")?;
    let rest = last.strip_prefix(TRAILER).ok_or_else(|| {
        let shown: String = last.chars().take(60).collect();
        format!("no {TRAILER:?} trailer (cut short?): last line {shown:?}")
    })?;
    let time = rest.split('|').next().unwrap_or_default().trim();
    NaiveDateTime::parse_from_str(time, "%m%d%Y%H:%M")
        .map_err(|e| format!("creation time {time:?}: {e}"))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "test")]

    use chrono::NaiveDateTime;

    use super::check;

    const NASDAQ: &str = include_str!("../tests/fixtures/nasdaqlisted.csv");
    const OTHER: &str = include_str!("../tests/fixtures/otherlisted.csv");

    fn stamp() -> NaiveDateTime {
        "2026-10-14T19:00:00".parse().unwrap()
    }

    #[test]
    fn check_reads_the_creation_stamp() {
        assert_eq!(check("nasdaqlisted", NASDAQ.as_bytes()), Ok(stamp()));
        assert_eq!(check("otherlisted", OTHER.as_bytes()), Ok(stamp()));
    }

    #[test]
    fn check_reads_crlf_lines() {
        // The vendor ends its lines with CRLF.
        let crlf = NASDAQ.replace('\n', "\r\n");
        assert_eq!(check("nasdaqlisted", crlf.as_bytes()), Ok(stamp()));
    }

    #[test]
    fn check_reads_a_trailer_without_pipes() {
        let bare = NASDAQ.trim_end().trim_end_matches('|');
        assert_eq!(check("nasdaqlisted", bare.as_bytes()), Ok(stamp()));
    }

    #[test]
    fn check_rejects_html() {
        // A maintenance page is served with HTTP 200 and lands as data.
        let page = b"<html><body>Maintenance</body></html>";
        assert!(check("nasdaqlisted", page).is_err());
        assert!(check("otherlisted", page).is_err());
    }

    #[test]
    fn check_rejects_a_truncated_file() {
        let (cut, _trailer) = NASDAQ.trim_end().rsplit_once('\n').unwrap();
        assert!(check("nasdaqlisted", cut.as_bytes()).is_err());
    }

    #[test]
    fn check_rejects_the_other_header() {
        assert!(check("nasdaqlisted", OTHER.as_bytes()).is_err());
        assert!(check("otherlisted", NASDAQ.as_bytes()).is_err());
        assert!(check("nope", NASDAQ.as_bytes()).is_err(), "an unknown kind");
    }

    #[test]
    fn check_rejects_an_unreadable_stamp() {
        let header = NASDAQ.lines().next().unwrap();
        let body = format!("{header}\nFile Creation Time: 99992026 99:99||\n");
        assert!(check("nasdaqlisted", body.as_bytes()).is_err());
    }
}
