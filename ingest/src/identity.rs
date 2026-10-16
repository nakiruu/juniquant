//! J4a: the identity job (DECISIONS D17, `docs/adr/0001-figi-security-key.md`). Every EODHD
//! code of the D12 scope is resolved to its US composite FIGI: through its EODHD ISIN, or,
//! without one, through a CUSIP from the SEC 13(f) lists whose OpenFIGI name equals the
//! code's name. The result is `security_master` (#31) and `security_spells` (#36).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use arrow::array::{
    ArrayRef, BooleanArray, Date32Array, RecordBatch, StringArray, TimestampNanosecondArray,
};
use arrow::datatypes::{DataType, Field, Schema, TimeUnit};
use chrono::{DateTime, NaiveDate, Utc};
use serde_json::{Value, json};

use crate::eodhd::Code;
use crate::infra::quality::{Level, QualityLog, Row};

/// A 9-character CUSIP with a valid check digit (the modulus-10 "double add double" rule).
#[must_use]
pub fn cusip_valid(c: &str) -> bool {
    let b = c.as_bytes();
    let (Some(body), Some(&check)) = (b.get(..8), b.get(8)) else {
        return false;
    };
    if b.len() != 9 || !check.is_ascii_digit() {
        return false;
    }
    let mut sum = 0u32;
    for (i, &ch) in body.iter().enumerate() {
        let v = match ch {
            b'0'..=b'9' => u32::from(ch - b'0'),
            b'A'..=b'Z' => u32::from(ch - b'A') + 10,
            b'*' => 36,
            b'@' => 37,
            b'#' => 38,
            _ => return false,
        };
        let v = if i % 2 == 1 { v * 2 } else { v };
        sum += v / 10 + v % 10;
    }
    (10 - sum % 10) % 10 == u32::from(check - b'0')
}

/// The CUSIPs of a 13(f) list, from the text file (`037833100 APPLE INC ...`) or the text a
/// PDF yields (`037833 10 0 APPLE INC ...`). A line counts only if its CUSIP checks.
#[must_use]
pub fn parse_13f(text: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for line in text.lines() {
        let t = line.trim_start();
        let pdf_form = t
            .get(..11)
            .filter(|s| s.as_bytes().get(6) == Some(&b' ') && s.as_bytes().get(9) == Some(&b' '));
        let cusip = match pdf_form {
            Some(s) => s.replace(' ', ""),
            None => t.get(..9).unwrap_or_default().to_owned(),
        };
        if cusip_valid(&cusip) {
            out.insert(cusip);
        }
    }
    out
}

/// The CUSIP inside a US ISIN (`US` + CUSIP + check).
#[must_use]
pub fn isin_cusip(isin: &str) -> Option<&str> {
    isin.strip_prefix("US")
        .and_then(|r| r.get(..9))
        .filter(|c| cusip_valid(c))
}

/// Calendar quarters from `from` to `to`, inclusive, as `(year, quarter)`.
#[must_use]
pub fn quarters(from: (i32, u32), to: (i32, u32)) -> Vec<(i32, u32)> {
    let mut out = Vec::new();
    let (mut y, mut q) = from;
    while (y, q) <= to {
        out.push((y, q));
        (y, q) = if q == 4 { (y + 1, 1) } else { (y, q + 1) };
    }
    out
}

/// Candidate URLs of one quarter's list, in the order to try (`(ext, url)`): text from 2020,
/// PDFs at the two paths the SEC has used.
#[must_use]
pub fn list_urls(y: i32, q: u32) -> Vec<(&'static str, String)> {
    let files = |ext: &str| format!("https://www.sec.gov/files/investment/13flist{y}q{q}.{ext}");
    let mut v = Vec::new();
    if y >= 2020 {
        v.push(("txt", files("txt")));
    }
    v.push(("pdf", files("pdf")));
    v.push((
        "pdf",
        format!("https://www.sec.gov/divisions/investment/13f/13flist{y}q{q}.pdf"),
    ));
    v
}

/// The text of a PDF, page by page.
///
/// # Errors
///
/// A message if the PDF cannot be read.
pub fn pdf_text(bytes: &[u8]) -> Result<String, String> {
    let doc = pdf_oxide::PdfDocument::from_bytes(bytes.to_vec()).map_err(|e| e.to_string())?;
    let n = doc.page_count().map_err(|e| e.to_string())?;
    let mut out = String::new();
    for p in 0..n {
        out.push_str(&doc.extract_text(p).map_err(|e| e.to_string())?);
        out.push('\n');
    }
    Ok(out)
}

/// Words dropped when comparing company names (`UNIVERSE.md` §4).
const NAME_NOISE: &[&str] = &[
    "INC",
    "INCORPORATED",
    "CORP",
    "CORPORATION",
    "CO",
    "COMPANY",
    "LTD",
    "LIMITED",
    "PLC",
    "LP",
    "LLC",
    "THE",
    "NEW",
    "CL",
    "CLASS",
    "COM",
    "COMMON",
    "STOCK",
    "SHS",
    "ORD",
    "A",
    "B",
    "C",
];

/// A company name reduced for exact comparison: upper case, `&` as `AND`, punctuation as
/// spaces, legal-form and share-class words dropped.
#[must_use]
pub fn normalize_name(s: &str) -> String {
    // Periods and apostrophes vanish (`P.F. CHANG'S` -> `PF CHANGS`); other punctuation splits.
    let up = s
        .to_ascii_uppercase()
        .replace('&', " AND ")
        .replace(['.', '\''], "");
    let cleaned: String = up
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { ' ' })
        .collect();
    cleaned
        .split_whitespace()
        .filter(|w| !NAME_NOISE.contains(w))
        .collect::<Vec<_>>()
        .join(" ")
}

/// A pre-merger SPAC (blank-check company) by its name: `ACQUISITION` or `BLANK CHECK` in the
/// normalized name (DECISIONS D19). Shells are outside the training scope and not an identity
/// gap.
///
/// shortcut: a name rule; replace it with EDGAR SIC 6770 ("blank checks") once the EDGAR
/// worker fills `security_master.sic` (W6).
#[must_use]
pub fn is_spac_name(s: &str) -> bool {
    let n = normalize_name(s);
    n.split_whitespace().any(|w| w == "ACQUISITION") || n.contains("BLANK CHECK")
}

/// The comparison key of a name: [`normalize_name`] without spaces, so `P F CHANGS` and
/// `PF CHANGS` are one name.
#[must_use]
pub fn name_key(s: &str) -> String {
    normalize_name(s).replace(' ', "")
}

/// One OpenFIGI answer kept: the US composite listing of an equity (common stock or not;
/// [`resolve`] keeps only common stock in scope).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Figi {
    /// US composite FIGI.
    pub figi: String,
    /// Share-class FIGI.
    pub share_class: Option<String>,
    /// OpenFIGI `name`.
    pub name: String,
    /// OpenFIGI `securityType`.
    pub security_type: Option<String>,
    /// OpenFIGI `securityType2` (`Common Stock`, `Depositary Receipt`, `Mutual Fund`, ...).
    pub security_type2: String,
}

/// The OpenFIGI mapping request body for `values` of `id_type` (`ID_ISIN`, `ID_CUSIP`).
#[must_use]
pub fn jobs_json(id_type: &str, values: &[String]) -> String {
    let jobs: Vec<Value> = values
        .iter()
        .map(|v| json!({"idType": id_type, "idValue": v, "exchCode": "US", "includeUnlistedEquities": true}))
        .collect();
    Value::Array(jobs).to_string()
}

/// A when-issued or when-distributed line of a stock, which OpenFIGI lists under the same
/// ISIN with its own composite: the ticker `SWC/WD`, `X/WI` or `RBC-W` (a class share is also
/// written with a slash, `BRK/B`, and is kept), or the name's last word `WI`, `W/I`, `WD` or
/// `W/D` (`NEOGEN CORP-WI` for `NEOGV`).
fn when_issued(r: &Value) -> bool {
    let text = |k: &str| r.get(k).and_then(Value::as_str).unwrap_or_default();
    let ticker = text("ticker");
    ticker
        .rsplit_once('/')
        .is_some_and(|(_, s)| matches!(s, "WI" | "WD"))
        || ticker.ends_with("-W")
        || text("name")
            .rsplit([' ', '-'])
            .next()
            .is_some_and(|w| matches!(w, "WI" | "W/I" | "WD" | "W/D"))
}

/// One answer per job: the US composite equity listing, or `None` (no match, an error,
/// or more than one US composite, which is ambiguous).
#[must_use]
pub fn parse_mapping(body: &[u8]) -> Vec<Option<Figi>> {
    let answers: Vec<Value> = serde_json::from_slice(body).unwrap_or_default();
    answers
        .iter()
        .map(|a| {
            let rows = a.get("data")?.as_array()?;
            let us: Vec<&Value> = rows
                .iter()
                .filter(|r| {
                    r.get("exchCode").and_then(Value::as_str) == Some("US")
                        && r.get("marketSector").and_then(Value::as_str) == Some("Equity")
                        && !when_issued(r)
                })
                .collect();
            let composites: BTreeSet<&str> = us
                .iter()
                .filter_map(|r| r.get("compositeFIGI").and_then(Value::as_str))
                .collect();
            if composites.len() != 1 {
                return None;
            }
            let r = us.first()?;
            Some(Figi {
                figi: (*composites.iter().next()?).to_owned(),
                share_class: r
                    .get("shareClassFIGI")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                name: r
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                security_type: r
                    .get("securityType")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                security_type2: r
                    .get("securityType2")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            })
        })
        .collect()
}

/// How a code was resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    /// Through its EODHD ISIN.
    Isin(String),
    /// Through a 13(f) CUSIP whose OpenFIGI name equals the code's name.
    Cusip13f(String),
    /// Through a 13(f) CUSIP whose OpenFIGI name, cut at 28 characters (`FIGI_NAME_MAX`), starts
    /// the code's name.
    Cusip13fCut(String),
    /// A rename or vendor twin of the resolved code given (same name, continuous or identical
    /// price series); the string is the evidence.
    Rename(String),
    /// No FIGI exists: the training-only key `EOD:<code>` of a delisted code whose name names one
    /// domestic EDGAR filer (D17, amended 2026-10-12): that filer's CIK and the evidence.
    EodCode(String, String),
}

/// A resolved code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    /// The EODHD code.
    pub code: Code,
    /// Its security.
    pub figi: Figi,
    /// The evidence.
    pub how: Resolution,
}

/// Why a code is unresolved (`data_quality` notes, gate G5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unresolved {
    /// No ISIN route and no 13(f) FIGI with the same name.
    NoMatch,
    /// More than one 13(f) FIGI with the same name (never a guess).
    Ambiguous(Vec<String>),
    /// Found, but not a common stock (`securityType2`): outside the D12 scope (ADRs, funds,
    /// rights, units). Not a gap.
    OutOfScope(String),
}

/// OpenFIGI `securityType2` values in the D12 scope (a REIT is a common stock; ADRs, funds,
/// units, warrants, rights and partnership units are not).
const IN_SCOPE: &[&str] = &["Common Stock", "REIT"];

/// OpenFIGI cuts `name` at this many characters (`PREFERRED APARTMENT COMMUNIT`).
const FIGI_NAME_MAX: usize = 28;

/// A cut name matches by its start only with a key this long (shorter starts are generic).
const MIN_CUT_KEY: usize = 12;

/// Words of an EODHD name that mark an instrument beside a stock: such a code never matches a
/// cut OpenFIGI name by its start (the stock's name starts the warrant's).
const INSTRUMENT_WORDS: &[&str] = &[
    "WARRANT",
    "WARRANTS",
    "UNIT",
    "UNITS",
    "RIGHT",
    "RIGHTS",
    "PREFERRED",
    "PFD",
    "NOTE",
    "NOTES",
    "DEBENTURE",
    "DEBENTURES",
    "DEPOSITARY",
    "SERIES",
    "SUBORDINATED",
];

/// Resolve every code (ADR 0001 decision 3): ISIN first, then a unique name match against the
/// FIGIs reached from 13(f) CUSIPs.
#[must_use]
pub fn resolve(
    codes: &[Code],
    by_isin: &BTreeMap<String, Figi>,
    by_cusip: &BTreeMap<String, Figi>,
) -> (Vec<Resolved>, Vec<(Code, Unresolved)>) {
    let mut by_name: BTreeMap<String, BTreeMap<String, (&Figi, &str)>> = BTreeMap::new();
    for (cusip, f) in by_cusip
        .iter()
        .filter(|(_, f)| IN_SCOPE.contains(&f.security_type2.as_str()))
    {
        by_name
            .entry(name_key(&f.name))
            .or_default()
            .insert(f.figi.clone(), (f, cusip.as_str()));
    }
    let cut: Vec<(String, &Figi, &str)> = by_cusip
        .iter()
        .filter(|(_, f)| {
            IN_SCOPE.contains(&f.security_type2.as_str()) && f.name.chars().count() >= FIGI_NAME_MAX
        })
        .map(|(cusip, f)| (name_key(&f.name), f, cusip.as_str()))
        .filter(|(k, _, _)| k.len() >= MIN_CUT_KEY)
        .collect();
    let by_code: BTreeMap<&str, &Code> = codes.iter().map(|c| (c.code.as_str(), c)).collect();
    let (mut ok, mut bad) = (Vec::new(), Vec::new());
    for c in codes {
        let reference = crate::eodhd::run::REFERENCE
            .iter()
            .any(|(r, _)| *r == c.code);
        // Before every route: a SPAC is out of scope even when its ISIN or name resolves (D19).
        if !reference && is_spac_name(&c.name) {
            bad.push((
                c.clone(),
                Unresolved::OutOfScope("SPAC shell (name, D19)".into()),
            ));
            continue;
        }
        if let Some((isin, f)) = c.isin.as_ref().and_then(|i| by_isin.get(i).map(|f| (i, f))) {
            if !reference && !IN_SCOPE.contains(&f.security_type2.as_str()) {
                bad.push((c.clone(), Unresolved::OutOfScope(f.security_type2.clone())));
                continue;
            }
            ok.push(Resolved {
                code: c.clone(),
                figi: f.clone(),
                how: Resolution::Isin(isin.clone()),
            });
            continue;
        }
        if let Some(kind) = instrument_suffix(c, &by_code) {
            bad.push((
                c.clone(),
                Unresolved::OutOfScope(format!("{kind} (code suffix)")),
            ));
            continue;
        }
        let name = name_key(&c.name);
        match by_name.get(&name).filter(|_| !name.is_empty()) {
            Some(m) if m.len() == 1 => {
                if let Some((f, cusip)) = m.values().next() {
                    ok.push(Resolved {
                        code: c.clone(),
                        figi: (*f).clone(),
                        how: Resolution::Cusip13f((*cusip).to_owned()),
                    });
                }
            }
            Some(m) => bad.push((
                c.clone(),
                Unresolved::Ambiguous(m.keys().cloned().collect()),
            )),
            None => {
                // A name OpenFIGI cut short: the code's name must start with it.
                let instrument = normalize_name(&c.name)
                    .split_whitespace()
                    .any(|w| INSTRUMENT_WORDS.contains(&w));
                let hits: BTreeMap<&str, (&Figi, &str)> = cut
                    .iter()
                    .filter(|(k, _, _)| !instrument && name.starts_with(k.as_str()))
                    .map(|(_, f, cusip)| (f.figi.as_str(), (*f, *cusip)))
                    .collect();
                match (hits.len(), hits.values().next()) {
                    (1, Some((f, cusip))) => ok.push(Resolved {
                        code: c.clone(),
                        figi: (*f).clone(),
                        how: Resolution::Cusip13fCut((*cusip).to_owned()),
                    }),
                    (0, _) => bad.push((c.clone(), Unresolved::NoMatch)),
                    _ => bad.push((
                        c.clone(),
                        Unresolved::Ambiguous(hits.keys().map(|f| (*f).to_owned()).collect()),
                    )),
                }
            }
        }
    }
    (ok, bad)
}

/// A warrant, unit or right listed beside a stock: the code is another in-scope code plus a
/// suffix (`-WT`, `-WS`, `-U`, `-UN`, `-RT`, `-R`, or a fifth letter `W` / `U` / `R` / `Z` after a
/// four-letter base), and that base has the same name. Requiring the base keeps an ordinary
/// five-letter ticker out.
#[must_use]
pub fn instrument_suffix(c: &Code, by_code: &BTreeMap<&str, &Code>) -> Option<&'static str> {
    let code = c.code.as_str();
    let (base, kind) = if let Some((base, s)) = code.rsplit_once('-') {
        let kind = match s {
            "WT" | "WS" => "warrant",
            "U" | "UN" => "unit",
            "RT" | "R" => "right",
            _ => return None,
        };
        (base, kind)
    } else if code.len() == 5 {
        let kind = match code.as_bytes().get(4) {
            Some(b'W') => "warrant",
            Some(b'U') => "unit",
            Some(b'R') => "right",
            Some(b'Z') => "other instrument",
            _ => return None,
        };
        (code.get(..4)?, kind)
    } else {
        return None;
    };
    let b = by_code.get(base)?;
    (name_key(&b.name) == name_key(&c.name) && !name_key(&c.name).is_empty()).then_some(kind)
}

/// Daily closes of an `/api/eod` body.
#[must_use]
pub fn closes(body: &[u8]) -> BTreeMap<NaiveDate, f64> {
    let rows: Vec<Value> = serde_json::from_slice(body).unwrap_or_default();
    rows.iter()
        .filter_map(|r| {
            let d = NaiveDate::parse_from_str(r.get("date")?.as_str()?, "%Y-%m-%d").ok()?;
            Some((d, r.get("close")?.as_f64()?))
        })
        .collect()
}

/// How an unresolved code's prices relate to a resolved code's: a ticker change (its last bar
/// at most 10 days before the other's first) or the same series under two codes (at least 20
/// common dates, closes within 0.5% on 95% of them).
#[must_use]
pub fn same_security(
    a: &BTreeMap<NaiveDate, f64>,
    b: &BTreeMap<NaiveDate, f64>,
) -> Option<&'static str> {
    let (a_last, b_first) = (*a.keys().next_back()?, *b.keys().next()?);
    if a_last < b_first && (b_first - a_last).num_days() <= 10 {
        return Some("continuation");
    }
    let common: Vec<(f64, f64)> = a
        .iter()
        .filter_map(|(d, x)| b.get(d).map(|y| (*x, *y)))
        .collect();
    let agree = common
        .iter()
        .filter(|(x, y)| *y != 0.0 && ((x / y) - 1.0).abs() <= 0.005)
        .count();
    (common.len() >= 20 && agree * 100 >= common.len() * 95).then_some("same series")
}

/// Renames and vendor twins (ADR 0001 rule 4): an unresolved code whose name equals the name of
/// exactly one resolved security and whose prices continue or repeat that security's series
/// takes its FIGI. `bars` gives a code's closes (from the landing zone).
pub fn rename_links(
    unresolved: &[Code],
    resolved: &[Resolved],
    bars: &mut dyn FnMut(&str) -> Option<BTreeMap<NaiveDate, f64>>,
) -> Vec<Resolved> {
    let mut by_name: BTreeMap<String, Vec<&Resolved>> = BTreeMap::new();
    for r in resolved {
        by_name.entry(name_key(&r.code.name)).or_default().push(r);
    }
    let mut out = Vec::new();
    for u in unresolved {
        let key = name_key(&u.name);
        let Some(cands) = by_name.get(&key).filter(|_| key.len() > 3) else {
            continue;
        };
        let figis: BTreeSet<&str> = cands.iter().map(|r| r.figi.figi.as_str()).collect();
        let Some(r) = cands.first().filter(|_| figis.len() == 1) else {
            continue;
        };
        let (Some(ub), Some(rb)) = (bars(&u.code), bars(&r.code.code)) else {
            continue;
        };
        if let Some(how) = same_security(&ub, &rb) {
            out.push(Resolved {
                code: u.clone(),
                figi: r.figi.clone(),
                how: Resolution::Rename(format!("{how} of {}", r.code.code)),
            });
        }
    }
    out
}

/// The periodic report forms of a domestic filer (a foreign private issuer files 20-F / 40-F).
const DOMESTIC_FORMS: &[&str] = &["10-K", "10-K405", "10-KSB", "10-KT", "10-Q", "10-QSB"];

/// The reports that confirm a filer found by name: a domestic filer's 10-K/10-Q, a foreign
/// private issuer's 20-F/40-F.
const REPORT_FORMS: &[&str] = &[
    "10-K", "10-K405", "10-KSB", "10-KT", "10-Q", "10-QSB", "20-F", "40-F",
];

/// A successor issuer's notice that it took over another's registration (Rule 12g-3: a new
/// holding company, a redomicile).
const SUCCESSION_FORMS: &[&str] = &["8-K12B", "8-K12G3"];

/// The end of a listing (Form 25) or of a registration (Form 15).
const DEREGISTRATION_FORMS: &[&str] = &["25", "25-NSE", "15-12B", "15-12G", "15-15D"];

/// Days between a successor's notice and the predecessor's Form 25 or 15.
const SUCCESSION_DAYS: u64 = 30;

/// Days before a succession within which the predecessor still filed a report.
const SUCCESSION_REPORT_DAYS: u64 = 400;

/// A filer's `(form, filing_date)` list.
pub type Forms = Vec<(String, NaiveDate)>;

/// A filer's 10-K/10-Q filing dates and its first and last filing of any form.
pub type Filer = (Vec<NaiveDate>, (NaiveDate, NaiveDate));

/// The [`Filer`] of a `(form, filing_date)` list; `None` without a filing.
#[must_use]
pub fn filer(forms: &Forms) -> Option<Filer> {
    let periodic = forms
        .iter()
        .filter(|(form, _)| DOMESTIC_FORMS.contains(&form.as_str()))
        .map(|x| x.1)
        .collect();
    let first = forms.iter().map(|x| x.1).min()?;
    let last = forms.iter().map(|x| x.1).max()?;
    Some((periodic, (first, last)))
}

/// First and last report (`REPORT_FORMS`) of a filer; `None` without one.
#[must_use]
pub fn report_range(forms: &Forms) -> Option<(NaiveDate, NaiveDate)> {
    let mut d = forms
        .iter()
        .filter(|(f, _)| REPORT_FORMS.contains(&f.as_str()))
        .map(|x| x.1);
    let first = d.next()?;
    Some(d.fold((first, first), |(a, z), x| (a.min(x), z.max(x))))
}

/// The day the filer of `later` took over the registration of the filer of `earlier`: `later`
/// filed an 8-K12B or 8-K12G3 (`SUCCESSION_FORMS`) within `SUCCESSION_DAYS` of a Form 25 or
/// 15 of `earlier` (`DEREGISTRATION_FORMS`), and `earlier` filed a report (`REPORT_FORMS`) in
/// the `SUCCESSION_REPORT_DAYS` before. Exxon Mobil (CIK 34088) to ExxonMobil Holdings
/// (2115436) on 2026-07-01; `None` when `later` succeeded no filer of `earlier`'s kind.
#[must_use]
pub fn succession(earlier: &Forms, later: &Forms) -> Option<NaiveDate> {
    let near = |d: NaiveDate, s: NaiveDate, days: u64| {
        let n = chrono::Days::new(days);
        s.checked_sub_days(n).unwrap_or(NaiveDate::MIN) <= d
            && d <= s.checked_add_days(n).unwrap_or(NaiveDate::MAX)
    };
    later
        .iter()
        .filter(|(f, _)| SUCCESSION_FORMS.contains(&f.as_str()))
        .map(|x| x.1)
        .find(|&s| {
            earlier.iter().any(|(f, d)| {
                DEREGISTRATION_FORMS.contains(&f.as_str()) && near(*d, s, SUCCESSION_DAYS)
            }) && earlier.iter().any(|(f, d)| {
                REPORT_FORMS.contains(&f.as_str()) && *d < s && near(*d, s, SUCCESSION_REPORT_DAYS)
            })
        })
}

/// Of the EDGAR filers `ciks` with a security's name, the one that filed one of `reports`
/// (`DOMESTIC_FORMS` for a training-only key; `REPORT_FORMS` for a listed security, whose
/// 20-F or 40-F the D12 scope needs) while the security traded (`priced`, a year of slack each
/// side, [`cik_confirmed`]). Of several, in order: the one that filed one between its first and
/// last bar (Bear Stearns Companies Inc, not the LLC that filed after the merger); the last of
/// a chain of [`succession`]s (WestRock 2015 taken over by WestRock 2018); the one whose
/// reports span more of the price history by a year (Cott, renamed Primo Water in 2020, not the
/// Primo it bought); the one `exact` names as filed ([`exact_candidates`]). `None` for none or
/// a tie. `forms` gives a filer's filings. Returns the CIK and the filer's filing span.
pub fn pick_filer<'a>(
    ciks: impl IntoIterator<Item = &'a String>,
    priced: (NaiveDate, NaiveDate),
    reports: &[&str],
    forms: &mut dyn FnMut(&str) -> Option<Forms>,
    exact: &dyn Fn(&str) -> bool,
) -> Option<(String, (NaiveDate, NaiveDate))> {
    let mut ok: Vec<(String, Forms, Filer)> = Vec::new();
    for cik in ciks {
        let Some(f) = forms(cik) else {
            continue;
        };
        let Some((_, span)) = filer(&f) else {
            continue;
        };
        let periodic: Vec<NaiveDate> = f
            .iter()
            .filter(|(x, _)| reports.contains(&x.as_str()))
            .map(|x| x.1)
            .collect();
        let range = periodic
            .iter()
            .min()
            .copied()
            .zip(periodic.iter().max().copied());
        if cik_confirmed(Some(priced), range) {
            ok.push((cik.clone(), f, (periodic, span)));
        }
    }
    if ok.len() > 1 {
        ok.retain(|(_, _, (p, _))| p.iter().any(|d| priced.0 <= *d && *d <= priced.1));
    }
    if ok.len() > 1 {
        ok.sort_by_key(|(_, _, (p, _))| p.iter().min().copied());
        if ok
            .windows(2)
            .all(|w| matches!(w, [a, b] if succession(&a.1, &b.1).is_some()))
        {
            ok.drain(..ok.len() - 1);
        }
    }
    if ok.len() > 1 {
        // Days of the price history between a filer's first and last report.
        let cover = |p: &[NaiveDate]| {
            let (Some(a), Some(z)) = (p.iter().min(), p.iter().max()) else {
                return 0;
            };
            (priced.1.min(*z) - priced.0.max(*a)).num_days().max(0)
        };
        ok.sort_by_key(|(_, _, (p, _))| std::cmp::Reverse(cover(p)));
        let at = |i: usize| ok.get(i).map_or(0, |x| cover(&x.2.0));
        if at(0) - at(1) >= 365 {
            ok.truncate(1);
        }
    }
    if ok.len() > 1 && ok.iter().filter(|x| exact(&x.0)).count() == 1 {
        ok.retain(|x| exact(&x.0));
    }
    match ok.as_slice() {
        [(cik, _, (_, span))] => Some((cik.clone(), *span)),
        _ => None,
    }
}

/// A predecessor filer of a security: its CIK and the last day its filings are the security's.
pub type Predecessor = (String, NaiveDate);

/// The filers a security's filer `cik` took over ([`succession`]) after the first bar `p0`,
/// newest first: among the filers with one of the security's name `keys` ([`name_key`], from
/// `candidates`) and not `taken` by another security, the one `cik` succeeded, then the one
/// that filer succeeded, up to three. Each ends the day before its successor's notice (the
/// later filings of a predecessor that stays a debt issuer are not the security's). Two
/// candidates for one link end the chain: never guessed.
pub fn predecessors(
    cik: &str,
    p0: NaiveDate,
    keys: &[String],
    candidates: &BTreeMap<String, BTreeSet<String>>,
    taken: &dyn Fn(&str) -> bool,
    forms: &mut dyn FnMut(&str) -> Option<Forms>,
) -> Vec<Predecessor> {
    let pool: BTreeSet<&String> = keys
        .iter()
        .filter_map(|k| candidates.get(k))
        .flatten()
        .collect();
    let mut out: Vec<Predecessor> = Vec::new();
    let mut current = cik.to_owned();
    while out.len() < 3 {
        let Some(later) = forms(&current) else {
            break;
        };
        let mut found = Vec::new();
        for k in &pool {
            if k.as_str() == cik || taken(k) || out.iter().any(|(o, _)| o == *k) {
                continue;
            }
            if let Some(s) = forms(k)
                .and_then(|e| succession(&e, &later))
                .filter(|s| *s > p0)
            {
                found.push(((*k).clone(), s));
            }
        }
        let [(k, s)] = found.as_slice() else {
            break;
        };
        out.push((k.clone(), s.pred_opt().unwrap_or(*s)));
        current.clone_from(k);
    }
    out
}

/// A filer's name, SIC code, business address and phone, from its submissions JSON.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FilerMeta {
    /// The filer's name.
    pub name: String,
    /// SIC code.
    pub sic: Option<String>,
    /// Business address: street line 1 (letters and digits, upper case) and the 5-digit ZIP.
    pub address: Option<String>,
    /// Phone: its last ten digits.
    pub phone: Option<String>,
}

/// The [`FilerMeta`] of a submissions JSON (`CIK##########.json`).
#[must_use]
pub fn filer_meta(v: &Value) -> FilerMeta {
    let text = |p: &str| {
        v.pointer(p)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let only = |s: &str, keep: fn(&char) -> bool| -> String {
        s.chars()
            .filter(keep)
            .collect::<String>()
            .to_ascii_uppercase()
    };
    let street = text("/addresses/business/street1").map(|s| only(s, char::is_ascii_alphanumeric));
    let zip = text("/addresses/business/zipCode").map(|z| z.get(..5).unwrap_or(z));
    let phone = text("/phone")
        .map(|p| only(p, char::is_ascii_digit))
        .filter(|d| !d.is_empty());
    FilerMeta {
        name: text("/name").unwrap_or_default().to_owned(),
        sic: text("/sic").map(str::to_owned),
        address: street.zip(zip).map(|(s, z)| format!("{s} {z}")),
        phone: phone.map(|d| d.get(d.len().saturating_sub(10)..).unwrap_or(&d).to_owned()),
    }
}

/// A filer that may be a security's predecessor, for the owner's review (O6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// The security.
    pub figi: String,
    /// Its filer, the successor issuer.
    pub successor_cik: String,
    /// The successor's 8-K12B or 8-K12G3 ([`succession`]).
    pub notice: NaiveDate,
    /// The candidate filer.
    pub cik: String,
    /// Its name.
    pub name: String,
    /// Same SIC as the successor 4, same business address 2, same phone 1 (0-7).
    pub score: u8,
}

/// Every filer of `forms` that passes [`succession`] for the filer of a security of
/// `successors` (`(figi, cik)`), each security's best first: by the same SIC, then the same
/// business address, then the same phone as its filer (`meta`, [`FilerMeta`]); then by CIK.
#[must_use]
pub fn succession_candidates(
    successors: &[(String, String)],
    forms: &HashMap<String, Forms>,
    meta: &HashMap<String, FilerMeta>,
) -> Vec<Candidate> {
    let none = FilerMeta::default();
    let meta_of = |c: &str| meta.get(c).unwrap_or(&none);
    let same = |a: &Option<String>, b: &Option<String>| u8::from(a.is_some() && a == b);
    let mut out = Vec::new();
    for (figi, cik) in successors {
        let Some(later) = forms
            .get(cik)
            .filter(|f| f.iter().any(|x| SUCCESSION_FORMS.contains(&x.0.as_str())))
        else {
            continue;
        };
        let m = meta_of(cik);
        let mut found: Vec<Candidate> = forms
            .iter()
            .filter(|(k, _)| *k != cik)
            .filter_map(|(k, earlier)| {
                let c = meta_of(k);
                Some(Candidate {
                    figi: figi.clone(),
                    successor_cik: cik.clone(),
                    notice: succession(earlier, later)?,
                    cik: k.clone(),
                    name: c.name.clone(),
                    score: 4 * same(&m.sic, &c.sic)
                        + 2 * same(&m.address, &c.address)
                        + same(&m.phone, &c.phone),
                })
            })
            .collect();
        found.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.cik.cmp(&b.cik)));
        out.extend(found);
    }
    out
}

/// `(CIK, filing span, price span)` of a security whose name several filers share.
pub type SharedCik = (String, (NaiveDate, NaiveDate), (NaiveDate, NaiveDate));

/// The CIK of each resolved code whose name several EDGAR filers share ([`pick_filer`]; a
/// name of one filer goes through `cik_by_name` in [`master_batch`], and an active code's
/// current ticker comes first there): EODHD code -> [`SharedCik`]. Lehman Brothers Holdings
/// and Fannie Mae had no CIK, so no filings, no fundamentals and no delisting record.
pub fn shared_name_ciks(
    resolved: &[Resolved],
    candidates: &BTreeMap<String, BTreeSet<String>>,
    exact: &BTreeMap<String, BTreeSet<String>>,
    spans: &mut dyn FnMut(&str) -> Option<(NaiveDate, NaiveDate)>,
    forms: &mut dyn FnMut(&str) -> Option<Forms>,
) -> BTreeMap<String, SharedCik> {
    resolved
        .iter()
        .filter_map(|r| {
            let key = name_key(&r.code.name);
            let ciks = candidates.get(&key).filter(|c| c.len() > 1)?;
            let priced = spans(&r.code.code)?;
            let named = exact.get(&key);
            let (cik, filed) = pick_filer(ciks, priced, REPORT_FORMS, forms, &|c| {
                named.is_some_and(|s| s.contains(c))
            })?;
            Some((r.code.code.clone(), (cik, filed, priced)))
        })
        .collect()
}

/// A code given a training-only key by [`eod_keys`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EodKeyed {
    /// The code, its key `EOD:<code>` and the evidence.
    pub resolved: Resolved,
    /// The filer found by name.
    pub cik: String,
    /// First and last bar of the code.
    pub priced: (NaiveDate, NaiveDate),
    /// First and last filing of the filer.
    pub filed: (NaiveDate, NaiveDate),
}

/// Training-only keys (DECISIONS D17, amended 2026-10-12) for delisted codes no FIGI route
/// reached: the key is `EOD:<code>` when [`pick_filer`] finds the code's EDGAR filer, a 10-K or
/// 10-Q filer, among those with its name (`candidates`, [`cik_candidates`]; `exact`,
/// [`exact_candidates`]). Left out, never guessed: a code without bars, a code whose filer a
/// resolved security already has (`taken`: a twin or another class, never the next filer of
/// the name: old Allergan is not Allergan plc), and every code of a filer whose candidate codes
/// trade over overlapping dates. `spans` gives a code's first and last bar, `forms` a filer's
/// filings.
pub fn eod_keys(
    unresolved: &[Code],
    candidates: &BTreeMap<String, BTreeSet<String>>,
    exact: &BTreeMap<String, BTreeSet<String>>,
    taken: &BTreeSet<String>,
    spans: &mut dyn FnMut(&str) -> Option<(NaiveDate, NaiveDate)>,
    forms: &mut dyn FnMut(&str) -> Option<Forms>,
) -> Vec<EodKeyed> {
    let mut by_cik: BTreeMap<String, Vec<EodKeyed>> = BTreeMap::new();
    for c in unresolved.iter().filter(|c| c.delisted) {
        let key = name_key(&c.name);
        let Some(ciks) = candidates.get(&key) else {
            continue;
        };
        let named = exact.get(&key);
        let Some(priced) = spans(&c.code) else {
            continue;
        };
        let Some((cik, filed)) = pick_filer(ciks, priced, DOMESTIC_FORMS, forms, &|c| {
            named.is_some_and(|s| s.contains(c))
        })
        .filter(|(cik, _)| !taken.contains(cik)) else {
            continue;
        };
        by_cik.entry(cik.clone()).or_default().push(EodKeyed {
            resolved: Resolved {
                code: c.clone(),
                figi: Figi {
                    figi: format!("EOD:{}", c.code),
                    share_class: None,
                    name: c.name.clone(),
                    security_type: Some("Common Stock".into()),
                    security_type2: "Common Stock".into(),
                },
                how: Resolution::EodCode(
                    cik.clone(),
                    format!(
                        "no FIGI; CIK {cik} by name {:?} ({} filers of that name), 10-K/10-Q filer, \
                         filed {}..{}, priced {}..{}",
                        normalize_name(&c.name),
                        ciks.len(),
                        filed.0,
                        filed.1,
                        priced.0,
                        priced.1
                    ),
                ),
            },
            cik,
            priced,
            filed,
        });
    }
    by_cik
        .into_values()
        .filter(|g| {
            g.iter().enumerate().all(|(i, a)| {
                g.iter()
                    .skip(i + 1)
                    .all(|b| a.priced.1 < b.priced.0 || b.priced.1 < a.priced.0)
            })
        })
        .flatten()
        .collect()
}

fn nullable(fields: &[(&str, DataType)]) -> Arc<Schema> {
    Arc::new(Schema::new(
        fields
            .iter()
            .map(|(n, t)| Field::new(*n, t.clone(), true))
            .collect::<Vec<_>>(),
    ))
}

/// An EDGAR name without its trailing jurisdiction tag: `ALLEGHANY CORP /DE` and
/// `PLANTRONICS INC /CA/` are Alleghany Corporation and Plantronics Inc.
fn without_jurisdiction(name: &str) -> &str {
    let t = name.trim_end().trim_end_matches('/');
    match t.rsplit_once('/') {
        Some((head, tag))
            if (2..=3).contains(&tag.trim().len())
                && tag.trim().bytes().all(|b| b.is_ascii_alphabetic()) =>
        {
            head
        }
        _ => name,
    }
}

/// EDGAR's `cik-lookup-data.txt` (`NAME:CIK:` per line, current and former names of every
/// filer) as [`name_key`] -> every CIK with that key; a name with a jurisdiction tag counts
/// with and without it.
#[must_use]
pub fn cik_candidates(text: &str) -> BTreeMap<String, BTreeSet<String>> {
    lookup_keys(text, true)
}

/// [`cik_candidates`] by the names as filed (a jurisdiction tag kept): the filers whose own
/// name a security has, preferred in a tie ([`pick_filer`]). W. R. Grace & Co, not Sealed Air
/// (once `W R GRACE & CO /DE/`).
#[must_use]
pub fn exact_candidates(text: &str) -> BTreeMap<String, BTreeSet<String>> {
    lookup_keys(text, false)
}

fn lookup_keys(text: &str, untagged: bool) -> BTreeMap<String, BTreeSet<String>> {
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for line in text.lines() {
        let Some((name, cik)) = line
            .trim_end()
            .strip_suffix(':')
            .and_then(|l| l.rsplit_once(':'))
        else {
            continue;
        };
        if cik.len() != 10 || !cik.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let tagless = untagged.then(|| name_key(without_jurisdiction(name)));
        for key in std::iter::once(name_key(name)).chain(tagless) {
            if !key.is_empty() {
                out.entry(key).or_default().insert(cik.to_owned());
            }
        }
    }
    out
}

/// [`cik_candidates`] with one CIK per key; `None` when the key belongs to more than one.
#[must_use]
pub fn unique_ciks(c: &BTreeMap<String, BTreeSet<String>>) -> BTreeMap<String, Option<String>> {
    c.iter()
        .map(|(k, v)| (k.clone(), v.first().filter(|_| v.len() == 1).cloned()))
        .collect()
}

/// EDGAR's `cik-lookup-data.txt` as [`name_key`] -> CIK; `None` when the key belongs to more
/// than one CIK.
#[must_use]
pub fn parse_cik_lookup(text: &str) -> BTreeMap<String, Option<String>> {
    unique_ciks(&cik_candidates(text))
}

/// A CIK found by name is kept only when the filer's filings overlap the price history, with
/// a year of slack each side: an unrelated filer that shares the name filed in another era.
/// Either span unknown: not confirmed.
#[must_use]
pub fn cik_confirmed(
    prices: Option<(NaiveDate, NaiveDate)>,
    filings: Option<(NaiveDate, NaiveDate)>,
) -> bool {
    let (Some((p0, p1)), Some((f0, f1))) = (prices, filings) else {
        return false;
    };
    let slack = chrono::Days::new(365);
    p0 <= f1.checked_add_days(slack).unwrap_or(NaiveDate::MAX)
        && f0.checked_sub_days(slack).unwrap_or(NaiveDate::MIN) <= p1
}

/// `security_master` rows, one per FIGI. When several codes share a FIGI (a vendor rename),
/// the active code wins, then the plain code over an `_old` one. The CIK is the current
/// ticker's for an active security, else the one CIK whose EDGAR name or former name has the
/// security's [`name_key`] (`cik_by_name`, from [`parse_cik_lookup`]) that `confirm` accepts
/// (see [`cik_confirmed`]), or for a name several filers share the one [`shared_name_ciks`]
/// chose (`chosen`, by EODHD code); otherwise null. A training-only key carries its CIK.
///
/// # Errors
///
/// Arrow errors (a bug).
pub fn master_batch(
    resolved: &[Resolved],
    cik_by_ticker: &BTreeMap<String, String>,
    cik_by_name: &BTreeMap<String, Option<String>>,
    chosen: &BTreeMap<String, String>,
    confirm: &dyn Fn(&Resolved, &str) -> bool,
    now: DateTime<Utc>,
) -> Result<RecordBatch, arrow::error::ArrowError> {
    let mut by_figi: BTreeMap<&str, Vec<&Resolved>> = BTreeMap::new();
    for r in resolved {
        by_figi.entry(r.figi.figi.as_str()).or_default().push(r);
    }
    let mut rows = Vec::new();
    for group in by_figi.values() {
        let mut g = group.clone();
        g.sort_by_key(|r| {
            (
                r.code.delisted,
                r.code.code.contains("_old"),
                r.code.code.clone(),
            )
        });
        if let Some(top) = g.first() {
            let delisted = g.iter().all(|r| r.code.delisted);
            rows.push((*top, delisted));
        }
    }
    let s = |f: &dyn Fn(&(&Resolved, bool)) -> Option<String>| -> ArrayRef {
        Arc::new(StringArray::from(rows.iter().map(f).collect::<Vec<_>>()))
    };
    let n = rows.len();
    // `(cik, by name)`; a delisted ticker may now belong to another issuer, so only its name counts.
    let cik = |(r, d): &(&Resolved, bool)| {
        if let Resolution::EodCode(c, _) = &r.how {
            return Some((c.clone(), true));
        }
        let by_ticker = if *d {
            None
        } else {
            cik_by_ticker.get(&r.code.ticker)
        };
        by_ticker
            .map(|c| (c.clone(), false))
            .or_else(|| chosen.get(&r.code.code).map(|c| (c.clone(), true)))
            .or_else(|| {
                cik_by_name
                    .get(&name_key(&r.code.name))
                    .cloned()
                    .flatten()
                    .filter(|c| confirm(r, c))
                    .map(|c| (c, true))
            })
    };
    let note = |r: &Resolved| match &r.how {
        Resolution::Isin(i) => ("isin", format!("ISIN {i}")),
        Resolution::Cusip13f(c) => (
            "cusip_13f",
            format!(
                "CUSIP {c}; name {:?} = {:?}",
                normalize_name(&r.code.name),
                normalize_name(&r.figi.name)
            ),
        ),
        Resolution::Cusip13fCut(c) => (
            "cusip_13f",
            format!(
                "CUSIP {c}; name {:?} starts with the cut OpenFIGI name {:?}",
                normalize_name(&r.code.name),
                normalize_name(&r.figi.name)
            ),
        ),
        Resolution::Rename(e) => ("rename", e.clone()),
        Resolution::EodCode(_, e) => ("eod_code", e.clone()),
    };
    let cols: Vec<ArrayRef> = vec![
        s(&|(r, _)| Some(r.figi.figi.clone())),
        s(&|(r, _)| r.figi.share_class.clone()),
        s(&|row| cik(row).map(|c| c.0)),
        s(&|(r, _)| Some(r.code.ticker.clone())),
        s(&|(r, _)| Some(r.code.name.clone())),
        s(&|(r, _)| Some(r.code.code.clone())),
        s(&|(r, _)| Some(r.code.exchange.clone()).filter(|e| !e.is_empty())),
        Arc::new(BooleanArray::from(
            rows.iter().map(|(_, d)| *d).collect::<Vec<_>>(),
        )),
        s(&|(r, _)| r.figi.security_type.clone()),
        s(&|(r, _)| Some(r.figi.name.clone())),
        s(&|(r, _)| Some(note(r).0.to_owned())),
        s(&|row| {
            let by_name = cik(row).is_some_and(|c| c.1);
            Some(format!(
                "{}{}",
                note(row.0).1,
                if by_name { "; cik:name" } else { "" }
            ))
        }),
        Arc::new(
            TimestampNanosecondArray::from(vec![now.timestamp_nanos_opt().unwrap_or_default(); n])
                .with_timezone("UTC"),
        ),
        s(&|_| None),
        s(&|_| None),
        Arc::new(Date32Array::from(vec![None; n])),
    ];
    let ts = DataType::Timestamp(TimeUnit::Nanosecond, Some("UTC".into()));
    let schema = nullable(&[
        ("figi", DataType::Utf8),
        ("share_class_figi", DataType::Utf8),
        ("cik", DataType::Utf8),
        ("ticker", DataType::Utf8),
        ("name", DataType::Utf8),
        ("eodhd_code", DataType::Utf8),
        ("exchange", DataType::Utf8),
        ("delisted", DataType::Boolean),
        ("security_type", DataType::Utf8),
        ("figi_name", DataType::Utf8),
        ("resolution", DataType::Utf8),
        ("resolution_note", DataType::Utf8),
        ("updated_at", ts),
        ("sic", DataType::Utf8),
        ("sic_description", DataType::Utf8),
        ("sic_asof", DataType::Date32),
    ]);
    RecordBatch::try_new(schema, cols)
}

/// An issuer's `(sic, sic_description, sic_asof)` (J4).
pub type Sic = (Option<String>, Option<String>, Option<NaiveDate>);

/// The SIC columns of a `security_master` batch, by CIK (rows without a CIK, or with neither a
/// SIC nor a `sic_asof`, skipped: a filer stamped blank by `edgar sic` keeps its stamp).
#[must_use]
pub fn sic_by_cik(master: &RecordBatch) -> BTreeMap<String, Sic> {
    use arrow::array::{Array, AsArray};
    let col = |n: &str| {
        master
            .column_by_name(n)
            .map(|c| c.as_string::<i32>().clone())
    };
    let (Some(cik), Some(sic), Some(desc)) = (col("cik"), col("sic"), col("sic_description"))
    else {
        return BTreeMap::new();
    };
    let asof = master
        .column_by_name("sic_asof")
        .map(|c| c.as_primitive::<arrow::datatypes::Date32Type>().clone());
    let get = |a: &StringArray, i| a.is_valid(i).then(|| a.value(i).to_owned());
    (0..master.num_rows())
        .filter(|&i| {
            cik.is_valid(i) && (sic.is_valid(i) || asof.as_ref().is_some_and(|a| a.is_valid(i)))
        })
        .map(|i| {
            let d = asof
                .as_ref()
                .and_then(|a| a.is_valid(i).then(|| a.value_as_date(i)).flatten());
            (cik.value(i).to_owned(), (get(&sic, i), get(&desc, i), d))
        })
        .collect()
}

/// `master` with its SIC columns set from `sic` by CIK (null for a CIK not in the map).
///
/// # Errors
///
/// Arrow errors (a batch without the `security_master` columns).
pub fn with_sic(
    master: &RecordBatch,
    sic: &BTreeMap<String, Sic>,
) -> Result<RecordBatch, arrow::error::ArrowError> {
    use arrow::array::{Array, AsArray};
    let schema = master.schema();
    let cik = master
        .column(schema.index_of("cik")?)
        .as_string::<i32>()
        .clone();
    let row = |i: usize| cik.is_valid(i).then(|| sic.get(cik.value(i))).flatten();
    let n = master.num_rows();
    let epoch = NaiveDate::default();
    let text = |f: fn(&Sic) -> Option<String>| -> ArrayRef {
        Arc::new(StringArray::from(
            (0..n).map(|i| row(i).and_then(f)).collect::<Vec<_>>(),
        ))
    };
    let cols = schema
        .fields()
        .iter()
        .zip(master.columns())
        .map(|(f, c)| match f.name().as_str() {
            "sic" => text(|s| s.0.clone()),
            "sic_description" => text(|s| s.1.clone()),
            "sic_asof" => Arc::new(Date32Array::from(
                (0..n)
                    .map(|i| {
                        row(i)
                            .and_then(|s| s.2)
                            .and_then(|d| i32::try_from((d - epoch).num_days()).ok())
                    })
                    .collect::<Vec<_>>(),
            )),
            _ => c.clone(),
        })
        .collect();
    RecordBatch::try_new(schema, cols)
}

/// The [`predecessors`] of every security of `master` (`security_master` rows) with a CIK and a
/// `first_bar` (by FIGI), by FIGI. The names are the EODHD and OpenFIGI names; a filer that
/// another security has as its CIK is not a predecessor, and one that securities of two
/// different filers would take goes to neither.
pub fn master_predecessors(
    master: &RecordBatch,
    first_bar: &BTreeMap<String, NaiveDate>,
    candidates: &BTreeMap<String, BTreeSet<String>>,
    forms: &mut dyn FnMut(&str) -> Option<Forms>,
) -> BTreeMap<String, Vec<Predecessor>> {
    use arrow::array::{Array, AsArray};
    let col = |n: &str| {
        master
            .column_by_name(n)
            .map(|c| c.as_string::<i32>().clone())
    };
    let (Some(figi), Some(cik), Some(name), Some(figi_name)) =
        (col("figi"), col("cik"), col("name"), col("figi_name"))
    else {
        return BTreeMap::new();
    };
    let taken: BTreeSet<&str> = cik.iter().flatten().collect();
    let mut found: Vec<(&str, &str, Vec<Predecessor>)> = Vec::new();
    for i in (0..master.num_rows()).filter(|&i| cik.is_valid(i)) {
        let Some(p0) = first_bar.get(figi.value(i)) else {
            continue;
        };
        let keys: Vec<String> = [&name, &figi_name]
            .iter()
            .filter(|a| a.is_valid(i))
            .map(|a| name_key(a.value(i)))
            .collect();
        let p = predecessors(
            cik.value(i),
            *p0,
            &keys,
            candidates,
            &|k| taken.contains(k),
            forms,
        );
        if !p.is_empty() {
            found.push((figi.value(i), cik.value(i), p));
        }
    }
    let mut owners: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (_, c, p) in &found {
        for (k, _) in p {
            owners.entry(k.as_str()).or_default().insert(*c);
        }
    }
    found
        .iter()
        .map(|(f, _, p)| {
            let kept = p
                .iter()
                .take_while(|(k, _)| owners.get(k.as_str()).is_some_and(|o| o.len() == 1))
                .cloned()
                .collect::<Vec<_>>();
            ((*f).to_owned(), kept)
        })
        .filter(|(_, p)| !p.is_empty())
        .collect()
}

/// `(figi, id_type, value)`.
type SpellKey<'a> = (String, &'a str, String);
/// `(valid_from, valid_to, source)`.
type Span<'a> = (Option<NaiveDate>, Option<NaiveDate>, &'a str);

/// A reviewed predecessor filer: `(figi, 10-digit CIK, from_date, to_date)`.
pub type Override = (String, String, Option<NaiveDate>, NaiveDate);

/// The owner's predecessor filers in `path` (`config/identifier_overrides.csv`, columns
/// `figi,cik,from_date,to_date,note`; `UNIVERSE.md` §4 rule 1). An empty `from_date` is
/// unknown; `note` is for the reader. Each row becomes a `cik` spell ([`spells_batch`]).
///
/// # Errors
///
/// The file cannot be read or has other columns; a row's FIGI is not in `figis`, its CIK is
/// not a number, a date does not parse, `to_date` is empty or `from_date` is after it.
pub fn overrides(path: &Path, figis: &HashSet<String>) -> Result<Vec<Override>, String> {
    let at = |line: u64, e: &dyn std::fmt::Display| format!("{}:{line}: {e}", path.display());
    let mut r = csv::ReaderBuilder::new()
        .trim(csv::Trim::All)
        .from_path(path)
        .map_err(|e| at(0, &e))?;
    let columns = "figi,cik,from_date,to_date,note";
    let head = r.headers().map_err(|e| at(1, &e))?;
    if head.iter().collect::<Vec<_>>().join(",") != columns {
        return Err(at(1, &format!("the columns must be {columns}")));
    }
    let mut out = Vec::new();
    for row in r.records() {
        let row = row.map_err(|e| at(0, &e))?;
        let line = row.position().map_or(0, csv::Position::line);
        let get = |i| row.get(i).unwrap_or_default();
        let date = |s: &str| {
            NaiveDate::parse_from_str(s, "%Y-%m-%d").map_err(|e| at(line, &format!("{s:?}: {e}")))
        };
        let figi = get(0);
        if !figis.contains(figi) {
            return Err(at(line, &format!("unknown figi {figi:?}")));
        }
        let cik: u64 = get(1)
            .parse()
            .map_err(|_| at(line, &format!("cik {:?} is not a number", get(1))))?;
        let from = Some(get(2))
            .filter(|s| !s.is_empty())
            .map(date)
            .transpose()?;
        let to = match get(3) {
            "" => return Err(at(line, &"no to_date")),
            s => date(s)?,
        };
        if from.is_some_and(|f| f > to) {
            return Err(at(line, &"from_date is after to_date"));
        }
        out.push((figi.to_owned(), format!("{cik:010}"), from, to));
    }
    Ok(out)
}

/// The rules of the owner's rows ([`overrides`]) that need the whole run: `current` is each
/// FIGI's `security_master` CIK, `preds` the automatic predecessors ([`master_predecessors`])
/// and `pool` every filer's filings (the form indexes). The `taken` rule does not apply.
///
/// # Errors
///
/// A row names the security's own filer; another `cik` spell of its FIGI (automatic or a row)
/// has another CIK and the same end (one predecessor per notice); its filer filed no report
/// (`REPORT_FORMS`) in the `SUCCESSION_REPORT_DAYS` to `to_date`; or `to_date` is not before
/// the latest 8-K12B or 8-K12G3 of the security's filer.
pub fn check_overrides(
    ovr: &[Override],
    current: &HashMap<String, String>,
    preds: &BTreeMap<String, Vec<Predecessor>>,
    pool: &HashMap<String, Forms>,
) -> Result<(), String> {
    let filed = |c: &str, kinds: &'static [&'static str]| {
        pool.get(c)
            .into_iter()
            .flatten()
            .filter(move |(f, _)| kinds.contains(&f.as_str()))
            .map(|x| x.1)
    };
    for (figi, cik, _, to) in ovr {
        if current.get(figi) == Some(cik) {
            return Err(format!("{figi} {cik} is the security's own filer"));
        }
        let auto = preds.get(figi).into_iter().flatten().map(|p| (&p.0, p.1));
        let rows = ovr.iter().filter(|o| &o.0 == figi).map(|o| (&o.1, o.3));
        if let Some((other, _)) = auto.chain(rows).find(|(c, d)| *c != cik && d == to) {
            return Err(format!(
                "{figi}: {cik} and {other} both end {to}: one predecessor per notice"
            ));
        }
        let from = to
            .checked_sub_days(chrono::Days::new(SUCCESSION_REPORT_DAYS))
            .unwrap_or(NaiveDate::MIN);
        if !filed(cik, REPORT_FORMS).any(|d| from <= d && d <= *to) {
            return Err(format!(
                "{figi} {cik}: no 10-K/10-Q/20-F/40-F in the {SUCCESSION_REPORT_DAYS} days to {to}"
            ));
        }
        let notice = current
            .get(figi)
            .and_then(|c| filed(c, SUCCESSION_FORMS).max());
        if let Some(n) = notice.filter(|n| to >= n) {
            return Err(format!(
                "{figi} {cik}: to_date {to} is not before its filer's notice {n}"
            ));
        }
    }
    Ok(())
}

/// The days of `eligible` (a security's eligible `universe` dates) a predecessor could fill:
/// from [`crate::gates::xbrl_start`], before both the `notice` and the security's first
/// fundamentals row `first_filed` (any day without one).
fn gap_days(eligible: &[NaiveDate], notice: NaiveDate, first_filed: Option<NaiveDate>) -> usize {
    let end = first_filed.map_or(notice, |f| f.min(notice));
    eligible
        .iter()
        .filter(|d| crate::gates::xbrl_start() <= **d && **d < end)
        .count()
}

/// `security_spells` rows: each code's EODHD code, ticker, ISIN and CUSIP; the CUSIP of a
/// 13(f) resolution carries the first and last quarter it was listed; a predecessor filer's
/// CIK (`preds`, by FIGI, [`master_predecessors`]) is valid to the day before its successor's
/// notice (source `edgar_succession`); an owner's row ([`overrides`]) from its `from_date` to its
/// `to_date` (source `override`).
///
/// # Errors
///
/// Arrow errors (a bug).
pub fn spells_batch(
    resolved: &[Resolved],
    cusip_span: &BTreeMap<String, (NaiveDate, NaiveDate)>,
    preds: &BTreeMap<String, Vec<Predecessor>>,
    ovr: &[Override],
    quality: &QualityLog,
) -> Result<RecordBatch, arrow::error::ArrowError> {
    let mut rows: BTreeMap<SpellKey<'_>, Span<'_>> = BTreeMap::new();
    for (figi, p) in preds {
        for (cik, to) in p {
            rows.insert(
                (figi.clone(), "cik", cik.clone()),
                (None, Some(*to), "edgar_succession"),
            );
        }
    }
    // The owner's rows skip the `taken` rule of `master_predecessors`; a repeat is dropped.
    for (figi, cik, from, to) in ovr {
        match rows.entry((figi.clone(), "cik", cik.clone())) {
            std::collections::btree_map::Entry::Vacant(v) => {
                v.insert((*from, Some(*to), "override"));
            }
            std::collections::btree_map::Entry::Occupied(o) => quality.push(Row {
                source: "SEC",
                dataset: "security_spells".into(),
                entity: figi.clone(),
                chunk: format!("override {cik}"),
                level: Level::Warn,
                attempts: 0,
                notes: Some(format!(
                    "identifier_overrides: {figi} {cik} repeats its {} spell (to {}); row dropped",
                    o.get().2,
                    o.get().1.map_or("open".into(), |d| d.to_string())
                )),
            }),
        }
    }
    for r in resolved {
        let f = r.figi.figi.clone();
        rows.insert(
            (f.clone(), "eodhd_code", r.code.code.clone()),
            (None, None, "eodhd_symbols"),
        );
        rows.insert(
            (f.clone(), "ticker", r.code.ticker.clone()),
            (None, None, "eodhd_symbols"),
        );
        if let Some(i) = &r.code.isin {
            rows.insert(
                (f.clone(), "isin", i.clone()),
                (None, None, "eodhd_symbols"),
            );
        }
        let cusip = match &r.how {
            Resolution::Isin(i) => isin_cusip(i).map(|c| (c.to_owned(), "eodhd_symbols")),
            Resolution::Cusip13f(c) | Resolution::Cusip13fCut(c) => Some((c.clone(), "sec_13f")),
            Resolution::Rename(_) | Resolution::EodCode(..) => None,
        };
        if let Some((c, src)) = cusip {
            let span = cusip_span.get(&c);
            rows.insert((f, "cusip", c), (span.map(|s| s.0), span.map(|s| s.1), src));
        }
    }
    let days = |d: Option<NaiveDate>| {
        d.and_then(|d| i32::try_from(d.signed_duration_since(NaiveDate::default()).num_days()).ok())
    };
    let cols: Vec<ArrayRef> = vec![
        Arc::new(StringArray::from(
            rows.keys().map(|k| k.0.clone()).collect::<Vec<_>>(),
        )),
        Arc::new(StringArray::from(
            rows.keys().map(|k| k.1).collect::<Vec<_>>(),
        )),
        Arc::new(StringArray::from(
            rows.keys().map(|k| k.2.clone()).collect::<Vec<_>>(),
        )),
        Arc::new(Date32Array::from(
            rows.values().map(|v| days(v.0)).collect::<Vec<_>>(),
        )),
        Arc::new(Date32Array::from(
            rows.values().map(|v| days(v.1)).collect::<Vec<_>>(),
        )),
        Arc::new(StringArray::from(
            rows.values().map(|v| v.2).collect::<Vec<_>>(),
        )),
    ];
    let schema = nullable(&[
        ("figi", DataType::Utf8),
        ("id_type", DataType::Utf8),
        ("value", DataType::Utf8),
        ("valid_from", DataType::Date32),
        ("valid_to", DataType::Date32),
        ("source", DataType::Utf8),
    ]);
    RecordBatch::try_new(schema, cols)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing, reason = "test")]

    use super::*;
    use arrow::array::Array;

    fn day(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    #[test]
    fn instruments_need_a_base_code_with_the_same_name() {
        let c = |code: &str, name: &str| Code {
            code: code.into(),
            name: name.into(),
            ..Code::default()
        };
        let all = [
            c("DKNG", "DraftKings Inc"),
            c("DKNGW", "DraftKings Inc"),
            c("MPLN", "MultiPlan Corp"),
            c("MPLN-WT", "MultiPlan Corporation"),
            c("GOOGL", "Alphabet Inc"),
            c("ABCDW", "Other Co"),
        ];
        let by: BTreeMap<&str, &Code> = all.iter().map(|x| (x.code.as_str(), x)).collect();
        assert_eq!(instrument_suffix(&all[1], &by), Some("warrant"));
        assert_eq!(instrument_suffix(&all[3], &by), Some("warrant"));
        assert_eq!(
            instrument_suffix(&all[4], &by),
            None,
            "five letters, no base code"
        );
        assert_eq!(instrument_suffix(&all[5], &by), None, "no ABCD code");
        assert_eq!(instrument_suffix(&all[0], &by), None);
    }

    #[test]
    fn renames_link_by_name_and_price_series() {
        let series = |from: NaiveDate, n: i64, px: f64| {
            (0..n)
                .map(|i| (from + chrono::Days::new(u64::try_from(i).unwrap()), px))
                .collect::<BTreeMap<_, _>>()
        };
        let old = series(day(2010, 1, 1), 100, 5.0);
        let new = series(day(2010, 4, 15), 100, 6.0);
        assert_eq!(same_security(&old, &new), Some("continuation"));
        assert_eq!(
            same_security(&old, &series(day(2010, 1, 1), 300, 5.0)),
            Some("same series")
        );
        assert_eq!(
            same_security(&old, &series(day(2010, 1, 1), 300, 9.0)),
            None,
            "same dates, different prices"
        );
        assert_eq!(
            same_security(&old, &series(day(2012, 1, 1), 100, 5.0)),
            None,
            "a two-year gap is not a rename"
        );
        let f = Figi {
            figi: "BBG_PGEN".into(),
            share_class: None,
            name: "PRECIGEN INC".into(),
            security_type: None,
            security_type2: "Common Stock".into(),
        };
        let pgen = Resolved {
            code: Code {
                code: "PGEN".into(),
                name: "Precigen Inc".into(),
                ..Code::default()
            },
            figi: f,
            how: Resolution::Isin("US74017N1054".into()),
        };
        let xon = Code {
            code: "XON".into(),
            name: "Precigen Inc".into(),
            ..Code::default()
        };
        let mut bars = |code: &str| {
            Some(if code == "XON" {
                old.clone()
            } else {
                new.clone()
            })
        };
        let links = rename_links(
            std::slice::from_ref(&xon),
            std::slice::from_ref(&pgen),
            &mut bars,
        );
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].figi.figi, "BBG_PGEN");
        assert_eq!(
            links[0].how,
            Resolution::Rename("continuation of PGEN".into())
        );
    }

    #[test]
    fn cusip_check_digits() {
        for ok in [
            "037833100",
            "524908100",
            "812350106",
            "464289503",
            "G0084W101",
        ] {
            assert!(cusip_valid(ok), "{ok}");
        }
        for bad in [
            "037833101",
            "03783310",
            "0378331000",
            "03783310X",
            "037833 10",
        ] {
            assert!(!cusip_valid(bad), "{bad}");
        }
        assert_eq!(isin_cusip("US61166W1018"), Some("61166W101"));
        assert_eq!(isin_cusip("BMG1234567"), None);
    }

    #[test]
    fn thirteen_f_lines_in_both_formats() {
        let txt = "B38564108*CMB.TECH NV                   SHS              N\nG0084W101*ADIENT PLC                    ORD SHS          N\nnot a line\n037833101 BAD CHECK DIGIT\n";
        assert_eq!(
            parse_13f(txt).into_iter().collect::<Vec<_>>(),
            ["B38564108", "G0084W101"]
        );
        let pdf = "Run Date: 3/29/2010 ** List of Section 13F Securities ** Page 227\nCUSIP NO ISSUER NAME ISSUER DESCRIPTION STATUS\n464289 50 3 ISHARES TR S&P TARGET 25\n524908 10 0 LEHMAN BROS HLDGS INC COM\n";
        assert_eq!(
            parse_13f(pdf).into_iter().collect::<Vec<_>>(),
            ["464289503", "524908100"]
        );
        assert_eq!(
            quarters((2004, 4), (2005, 2)),
            [(2004, 4), (2005, 1), (2005, 2)]
        );
        assert_eq!(list_urls(2010, 1).len(), 2);
        assert_eq!(list_urls(2024, 4)[0].0, "txt");
    }

    #[test]
    fn names_compare_without_legal_form_and_punctuation() {
        assert!(
            is_spac_name("Golden Path Acquisition Corp")
                && is_spac_name("Colombier Acquisition Corp. II")
        );
        assert!(
            !is_spac_name("Stillwater Mining Co") && !is_spac_name("Acquisitions Group Inc"),
            "the whole word only"
        );
        assert_eq!(
            name_key("P F Changs China Bistro Inc"),
            name_key("PF CHANG'S CHINA BISTRO INC")
        );
        assert_eq!(
            name_key("P.F. Chang's China Bistro, Inc."),
            "PFCHANGSCHINABISTRO"
        );
        assert_eq!(
            normalize_name("Lehman Brothers Holdings Inc"),
            normalize_name("LEHMAN BROTHERS HOLDINGS INC")
        );
        assert_eq!(
            normalize_name("Monsanto"),
            normalize_name("MONSANTO CO NEW")
        );
        assert_eq!(normalize_name("AT&T Inc."), "AT AND T");
        assert_ne!(
            normalize_name("General Motors Co"),
            normalize_name("General Mills Inc")
        );
    }

    fn figi(id: &str, name: &str) -> Value {
        json!({"figi": id, "compositeFIGI": id, "shareClassFIGI": "BBG001", "name": name, "exchCode": "US", "marketSector": "Equity", "securityType": "Common Stock", "securityType2": "Common Stock"})
    }

    #[test]
    fn mapping_keeps_one_us_composite_common_stock() {
        let wd = json!({"figi": "BBG_WD", "compositeFIGI": "BBG_WD", "ticker": "SWC/WD", "name": "STILLWATER MINING CO- W/D", "exchCode": "US", "marketSector": "Equity", "securityType2": "Common Stock"});
        let only = parse_mapping(
            json!([{"data": [figi("BBG000HYNVL9", "STILLWATER MINING CO"), wd]}])
                .to_string()
                .as_bytes(),
        );
        assert_eq!(
            only[0].as_ref().map(|f| f.figi.as_str()),
            Some("BBG000HYNVL9"),
            "a /WD line is not a second security"
        );
        // Regal Rexnord's ISIN also answers Regal Beloit's when-issued line; NEOGV is named -WI.
        let line = |id: &str, ticker: &str, name: &str| json!({"figi": id, "compositeFIGI": id, "ticker": ticker, "name": name, "exchCode": "US", "marketSector": "Equity", "securityType2": "Common Stock"});
        let m = parse_mapping(
            json!([
                {"data": [line("BBG000BRRG02", "RRX", "REGAL REXNORD CORP"), line("BBG_RBCW", "RBC-W", "REGAL BELOIT CORP - W/I")]},
                {"data": [line("BBG000BZPV39", "NEOG", "NEOGEN CORP"), line("BBG_NEOGV", "NEOGV", "NEOGEN CORP-WI")]},
            ])
            .to_string()
            .as_bytes(),
        );
        assert_eq!(
            m.iter()
                .map(|f| f.as_ref().map(|f| f.figi.as_str()))
                .collect::<Vec<_>>(),
            [Some("BBG000BRRG02"), Some("BBG000BZPV39")],
            "a when-issued line is not a second security"
        );
        let brk = json!({"figi": "BBG000DWG505", "compositeFIGI": "BBG000DWG505", "ticker": "BRK/B", "name": "BERKSHIRE HATHAWAY INC-CL B", "exchCode": "US", "marketSector": "Equity", "securityType2": "Common Stock"});
        let class = parse_mapping(json!([{"data": [brk]}]).to_string().as_bytes());
        assert_eq!(
            class[0].as_ref().map(|f| f.figi.as_str()),
            Some("BBG000DWG505"),
            "a class share keeps its slash ticker"
        );
        let foreign = json!({"figi": "BBGX", "compositeFIGI": "BBGX", "exchCode": "GR", "marketSector": "Equity", "securityType2": "Common Stock"});
        let body = json!([
            {"data": [foreign, figi("BBG000BKRK35", "LEHMAN BROTHERS HOLDINGS INC")]},
            {"warning": "No identifier found."},
            {"data": [figi("BBG1", "X"), figi("BBG2", "X")]},
        ])
        .to_string();
        let m = parse_mapping(body.as_bytes());
        assert_eq!(m[0].as_ref().map(|f| f.figi.as_str()), Some("BBG000BKRK35"));
        assert_eq!(m[1], None);
        assert_eq!(m[2], None, "two US composites are ambiguous");
        assert!(
            jobs_json("ID_CUSIP", &["524908100".into()])
                .contains("\"includeUnlistedEquities\":true")
        );
    }

    #[test]
    fn cut_names_match_by_their_start_and_never_an_instrument() {
        let code = |c: &str, name: &str| Code {
            code: c.into(),
            ticker: c.into(),
            delisted: true,
            name: name.into(),
            ..Code::default()
        };
        let f = |id: &str, name: &str| Figi {
            figi: id.into(),
            share_class: None,
            name: name.into(),
            security_type: None,
            security_type2: "Common Stock".into(),
        };
        let by_cusip = BTreeMap::from([
            (
                "693718108".to_owned(),
                f("BBG_PSUN", "PACIFIC SUNWEAR OF CALIFORNI"),
            ),
            (
                "629337106".to_owned(),
                f("BBG_NETD", "NABORS ENERGY TRANSITION C-A"),
            ),
            (
                "320000001".to_owned(),
                f("BBG_FNB1", "FIRST NATIONAL BANCORP OF IN"),
            ),
        ]);
        let codes = [
            code("PSUNQ", "Pacific Sunwear Of California Inc"),
            code("NETDW", "Nabors Energy Transition Corp. II Warrant"),
            code("FNBO", "First National Bancorp of Ohio"),
        ];
        let (ok, bad) = resolve(&codes, &BTreeMap::new(), &by_cusip);
        assert_eq!(
            ok.iter()
                .map(|r| (r.code.code.as_str(), r.figi.figi.as_str()))
                .collect::<Vec<_>>(),
            [("PSUNQ", "BBG_PSUN")]
        );
        assert_eq!(ok[0].how, Resolution::Cusip13fCut("693718108".into()));
        assert_eq!(bad.len(), 2, "a warrant and another bank stay unresolved");
    }

    #[test]
    fn training_only_keys_need_one_domestic_filer_that_filed_while_priced() {
        let d = |y, m| NaiveDate::from_ymd_opt(y, m, 1).unwrap();
        let code = |c: &str, name: &str| Code {
            code: c.into(),
            ticker: c.into(),
            delisted: true,
            name: name.into(),
            ..Code::default()
        };
        // Bear Stearns shares its name with the LLC that filed after the 2008 merger.
        let names = cik_candidates(
            "BEAR STEARNS COMPANIES INC:0000777001:\nBEAR STEARNS COMPANIES LLC:0001442180:\n\
             NATIONAL CITY CORP:0000069970:\nSOME FOREIGN CO:0000000003:\nTAKEN CORP:0000000004:\n\
             TWIN CORP:0000000005:\nTWO FILERS INC:0000000006:\nTWO FILERS CORP:0000000007:\n\
             SOME FOREIGN CO /UK/:0000000008:\nALLERGAN INC:0000850693:\nALLERGAN PLC:0001578845:\n",
        );
        let codes = [
            code("BSC_old", "Bear Stearns Companies Inc"),
            code("NCC_old", "National City Corp"),
            code("SFC", "Some Foreign Co"),
            code("TKN", "Taken Corp"),
            code("TWN", "Twin Corp"),
            code("TWN_old", "Twin Corp"),
            code("TWO", "Two Filers Inc"),
            code("AGN_old", "Allergan Inc"),
            Code {
                delisted: false,
                ..code("LIVE", "Bear Stearns Companies Inc")
            },
        ];
        let taken = BTreeSet::from(["0000000004".to_owned(), "0000850693".to_owned()]);
        let mut spans = |c: &str| match c {
            "NCC_old" => Some((d(2005, 1), d(2008, 12))),
            _ => Some((d(2005, 1), d(2008, 3))),
        };
        let mut filers = |cik: &str| {
            Some(match cik {
                "0000000003" => vec![("20-F".to_owned(), d(2006, 6))],
                "0000000008" => vec![("8-K".to_owned(), d(2006, 6))],
                "0000069970" => vec![("10-K".to_owned(), d(2001, 3))],
                "0001442180" => vec![("10-K".to_owned(), d(2009, 2))],
                "0000850693" => vec![
                    ("10-Q".to_owned(), d(2005, 5)),
                    ("10-Q".to_owned(), d(2008, 2)),
                ],
                "0001578845" => vec![("10-K".to_owned(), d(2006, 3))],
                _ => vec![
                    ("10-Q".to_owned(), d(2007, 10)),
                    ("8-K".to_owned(), d(2008, 3)),
                ],
            })
        };
        let keyed = eod_keys(&codes, &names, &names, &taken, &mut spans, &mut filers);
        // A FIGI security whose name two filers share takes the one that filed while priced.
        let lehman = Resolved {
            code: code("LEH", "Bear Stearns Companies Inc"),
            figi: keyed[0].resolved.figi.clone(),
            how: Resolution::Cusip13f("524908100".into()),
        };
        // A listed foreign filer whose name a tagged filer shares keeps its 20-F filer (D12).
        let navios = Resolved {
            code: code("SFC", "Some Foreign Co"),
            figi: keyed[0].resolved.figi.clone(),
            how: Resolution::Isin("MHY621971198".into()),
        };
        let shared = shared_name_ciks(&[lehman, navios], &names, &names, &mut spans, &mut filers);
        assert_eq!(shared.get("LEH").map(|s| s.0.as_str()), Some("0000777001"));
        assert_eq!(shared.get("SFC").map(|s| s.0.as_str()), Some("0000000003"));
        assert_eq!(
            keyed
                .iter()
                .map(|k| k.resolved.figi.figi.as_str())
                .collect::<Vec<_>>(),
            ["EOD:BSC_old"],
            "National City stopped filing years before it was priced; a 20-F filer, a taken \
             filer, old Allergan (its filer is taken, the next one of the name is not its), \
             overlapping twins, two filers that both filed while priced and an active code get \
             no key"
        );
        assert_eq!(
            keyed[0].cik, "0000777001",
            "the filer that filed while priced"
        );
        assert!(matches!(&keyed[0].resolved.how, Resolution::EodCode(c, _) if c == "0000777001"));
        let m = master_batch(
            &[keyed[0].resolved.clone()],
            &BTreeMap::new(),
            &BTreeMap::new(),
            &BTreeMap::new(),
            &|_, _| false,
            Utc::now(),
        )
        .unwrap();
        let cik = m.column_by_name("cik").unwrap();
        assert_eq!(
            cik.as_any().downcast_ref::<StringArray>().unwrap().value(0),
            "0000777001",
            "the master row takes the filer even when its name is shared"
        );
    }

    #[test]
    fn edgar_names_match_without_their_jurisdiction_tag() {
        let c = cik_candidates(
            "ALLEGHANY CORP /DE:0000775368:\nPLANTRONICS INC /CA/:0000914025:\n\
             NOVO NORDISK A/S:0000353278:\n",
        );
        let get = |k: &str| c.get(k).map(|s| s.iter().cloned().collect::<Vec<_>>());
        assert_eq!(get("ALLEGHANY"), Some(vec!["0000775368".to_owned()]));
        assert_eq!(get("ALLEGHANYDE"), Some(vec!["0000775368".to_owned()]));
        assert_eq!(get("PLANTRONICS"), Some(vec!["0000914025".to_owned()]));
        assert_eq!(
            get("NOVONORDISKS"),
            Some(vec!["0000353278".to_owned()]),
            "a one-letter part is a legal form, not a tag"
        );
        assert_eq!(get("NOVONORDISK"), None);
    }

    #[test]
    fn successors_take_their_predecessors_filings_up_to_the_notice() {
        let d = |s: &str| NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap();
        let f = |v: &[(&str, &str)]| -> Forms {
            v.iter()
                .map(|(form, day)| ((*form).to_owned(), d(day)))
                .collect()
        };
        let all = BTreeMap::from([
            // Exxon Mobil to ExxonMobil Holdings: the old filer co-filed one 10-Q after.
            (
                "0000034088",
                f(&[
                    ("10-K", "2026-02-25"),
                    ("10-Q", "2026-05-01"),
                    ("25-NSE", "2026-07-02"),
                    ("10-Q", "2026-08-03"),
                ]),
            ),
            (
                "0002115436",
                f(&[("8-K12B", "2026-07-01"), ("10-Q", "2026-08-03")]),
            ),
            // A same-name filer that keeps reporting and never deregistered.
            (
                "0000000777",
                f(&[("10-K", "2026-03-01"), ("10-Q", "2026-08-01")]),
            ),
            // WestRock 2018 took over WestRock 2015, which took over RockTenn.
            (
                "0001732845",
                f(&[("8-K12B", "2018-11-07"), ("10-K", "2018-11-16")]),
            ),
            (
                "0001636023",
                f(&[
                    ("8-K12B", "2015-07-02"),
                    ("10-Q", "2015-08-10"),
                    ("10-Q", "2018-08-03"),
                    ("25-NSE", "2018-11-05"),
                ]),
            ),
            (
                "0000230498",
                f(&[("10-K", "2014-11-20"), ("25-NSE", "2015-07-01")]),
            ),
        ]);
        let mut forms = |c: &str| all.get(c).cloned();
        let candidates = cik_candidates(
            "EXXON MOBIL CORP:0000034088:\nEXXON MOBIL CO:0000000777:\n\
             EXXONMOBIL HOLDINGS CORP:0002115436:\nWESTROCK CO:0001732845:\n\
             WESTROCK CO:0001636023:\nROCK-TENN CO:0000230498:\n",
        );
        let keys = |k: &[&str]| k.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let p0 = d("2005-01-03");
        let none = |_: &str| false;
        assert_eq!(
            predecessors(
                "0002115436",
                p0,
                &keys(&["EXXONMOBIL"]),
                &candidates,
                &none,
                &mut forms
            ),
            [("0000034088".to_owned(), d("2026-06-30"))],
            "the filer that deregistered at the notice, to the day before"
        );
        assert!(
            predecessors(
                "0002115436",
                p0,
                &keys(&["EXXONMOBIL"]),
                &candidates,
                &|k| k == "0000034088",
                &mut forms
            )
            .is_empty(),
            "a filer another security has"
        );
        assert!(
            predecessors(
                "0002115436",
                d("2026-07-06"),
                &keys(&["EXXONMOBIL"]),
                &candidates,
                &none,
                &mut forms
            )
            .is_empty(),
            "a succession before the first bar"
        );
        assert_eq!(
            predecessors(
                "0001732845",
                p0,
                &keys(&["WESTROCK", "ROCKTENN"]),
                &candidates,
                &none,
                &mut forms
            ),
            [
                ("0001636023".to_owned(), d("2018-11-06")),
                ("0000230498".to_owned(), d("2015-07-01"))
            ],
            "a chain, newest first"
        );
        assert_eq!(
            predecessors(
                "0001732845",
                p0,
                &keys(&["WESTROCK"]),
                &candidates,
                &none,
                &mut forms
            )
            .len(),
            1,
            "only filers with the security's names"
        );
        // Two filers with the name both deregistered at the notice: not guessed.
        let mut two = |c: &str| match c {
            "0000000777" => all.get("0000034088").cloned(),
            _ => all.get(c).cloned(),
        };
        assert!(
            predecessors(
                "0002115436",
                p0,
                &keys(&["EXXONMOBIL"]),
                &candidates,
                &none,
                &mut two
            )
            .is_empty()
        );
        // The two WestRock filers share the name and both filed while WRK traded: the chain's last.
        let wrk = BTreeSet::from(["0001636023".to_owned(), "0001732845".to_owned()]);
        assert_eq!(
            pick_filer(
                &wrk,
                (d("2015-07-01"), d("2024-07-05")),
                DOMESTIC_FORMS,
                &mut forms,
                &|_| false
            )
            .map(|x| x.0),
            Some("0001732845".to_owned())
        );
        // A predecessor two securities of different filers would take goes to neither.
        let s = |v: &[&str]| Arc::new(StringArray::from(v.to_vec())) as ArrayRef;
        let master = RecordBatch::try_new(
            nullable(&[
                ("figi", DataType::Utf8),
                ("cik", DataType::Utf8),
                ("name", DataType::Utf8),
                ("figi_name", DataType::Utf8),
            ]),
            vec![
                s(&["BBG_XOM", "BBG_OTHER", "BBG_WRK"]),
                s(&["0002115436", "0000000777", "0001732845"]),
                s(&["Exxon Mobil Corp", "Exxon Mobil Co", "WestRock Co"]),
                s(&["EXXONMOBIL HOLDINGS", "EXXON MOBIL", "WESTROCK CO"]),
            ],
        )
        .unwrap();
        let bars = BTreeMap::from([
            ("BBG_XOM".to_owned(), p0),
            ("BBG_OTHER".to_owned(), p0),
            ("BBG_WRK".to_owned(), d("2015-07-01")),
        ]);
        let mut claims = |c: &str| match c {
            "0000000777" => Some(f(&[("8-K12B", "2026-07-01")])),
            _ => all.get(c).cloned(),
        };
        let p = master_predecessors(&master, &bars, &candidates, &mut claims);
        assert_eq!(
            p.keys().map(String::as_str).collect::<Vec<_>>(),
            ["BBG_WRK"],
            "Exxon's old filer is claimed twice"
        );
    }

    #[test]
    fn shared_name_ties_go_to_more_of_the_history_then_the_name_as_filed() {
        let d = |y, m| NaiveDate::from_ymd_opt(y, m, 1).unwrap();
        let reports =
            |a: i32, z: i32| -> Forms { (a..=z).map(|y| ("10-K".to_owned(), d(y, 3))).collect() };
        // COT: Cott (renamed Primo Water in 2020) and the Primo Water it bought.
        let cot = BTreeSet::from(["0000884713".to_owned(), "0001365101".to_owned()]);
        let mut forms = |c: &str| {
            Some(match c {
                "0000884713" => reports(2005, 2024),
                _ => reports(2010, 2019),
            })
        };
        let priced = (d(2005, 1), d(2024, 6));
        assert_eq!(
            pick_filer(&cot, priced, DOMESTIC_FORMS, &mut forms, &|c| c
                == "0001365101")
            .map(|x| x.0),
            Some("0000884713".to_owned()),
            "ten more years of the history beat the name as filed"
        );
        // GRA: W. R. Grace & Co and Sealed Air (once `W R GRACE & CO /DE/`) both span it.
        let gra = BTreeSet::from(["0001045309".to_owned(), "0001012100".to_owned()]);
        let mut both = |_: &str| Some(reports(2000, 2024));
        let exact = |c: &str| c == "0001045309";
        assert_eq!(
            pick_filer(
                &gra,
                (d(2005, 1), d(2021, 9)),
                DOMESTIC_FORMS,
                &mut both,
                &exact
            )
            .map(|x| x.0),
            Some("0001045309".to_owned())
        );
        assert_eq!(
            pick_filer(
                &gra,
                (d(2005, 1), d(2021, 9)),
                DOMESTIC_FORMS,
                &mut both,
                &|_| false
            ),
            None,
            "still a tie without the name"
        );
    }

    #[test]
    fn resolution_prefers_isin_then_a_unique_name() {
        let code = |c: &str, name: &str, isin: Option<&str>| Code {
            code: c.into(),
            ticker: c.into(),
            delisted: true,
            name: name.into(),
            isin: isin.map(Into::into),
            exchange: "NYSE".into(),
        };
        let f = |id: &str, name: &str| Figi {
            figi: id.into(),
            share_class: None,
            name: name.into(),
            security_type: None,
            security_type2: "Common Stock".into(),
        };
        let adr = Figi {
            security_type2: "Depositary Receipt".into(),
            ..f("BBG_ADR", "SOME ADR")
        };
        let by_isin = BTreeMap::from([
            ("US61166W1018".to_owned(), f("BBG000BFWKC0", "MONSANTO CO")),
            ("US0000000001".to_owned(), adr),
            (
                "US0000000002".to_owned(),
                f("BBG_SPAC", "GOLDEN PATH ACQUISITION CORP"),
            ),
        ]);
        let by_cusip = BTreeMap::from([
            (
                "524908100".to_owned(),
                f("BBG000BKRK35", "LEHMAN BROTHERS HOLDINGS INC"),
            ),
            (
                "370442105".to_owned(),
                f("BBG_OLD_GM", "GENERAL MOTORS CORP"),
            ),
            ("37045V100".to_owned(), f("BBG_NEW_GM", "GENERAL MOTORS CO")),
        ]);
        let codes = [
            code("MON_old", "Monsanto", Some("US61166W1018")),
            code("LEH", "Lehman Brothers Holdings Inc", None),
            code("GM_old", "General Motors Corp", None),
            code("ZZZ", "Nobody Inc", None),
            code("ADRX", "Some ADR", Some("US0000000001")),
            code("GPCO", "Golden Path Acquisition Corp", Some("US0000000002")),
        ];
        let (ok, bad) = resolve(&codes, &by_isin, &by_cusip);
        assert_eq!(ok.len(), 2);
        assert_eq!(ok[0].how, Resolution::Isin("US61166W1018".into()));
        assert_eq!(
            (ok[1].figi.figi.as_str(), &ok[1].how),
            ("BBG000BKRK35", &Resolution::Cusip13f("524908100".into()))
        );
        assert!(
            matches!(&bad[0].1, Unresolved::Ambiguous(v) if v.len() == 2),
            "old and new GM share a name"
        );
        assert_eq!(bad[1].1, Unresolved::NoMatch);
        assert_eq!(
            bad[2].1,
            Unresolved::OutOfScope("Depositary Receipt".into()),
            "found but not common stock"
        );
        assert_eq!(
            bad[3].1,
            Unresolved::OutOfScope("SPAC shell (name, D19)".into()),
            "a SPAC is out of scope even when its ISIN resolves"
        );
        let now = Utc::now();
        let m = master_batch(
            &ok,
            &BTreeMap::new(),
            &BTreeMap::new(),
            &BTreeMap::new(),
            &|_, _| true,
            now,
        )
        .unwrap();
        assert_eq!(m.num_rows(), 2);
        let names = parse_cik_lookup(
            "MONSANTO CO:0001110783:\nMONSANTO CO /NEW/:0001110783:\n\
             LEHMAN BROTHERS HOLDINGS INC:0000806085:\nLEHMAN BROTHERS HOLDINGS:0000999999:\n:0001003197:\n",
        );
        assert_eq!(
            names.get("MONSANTO"),
            Some(&Some("0001110783".into())),
            "a former name of the same CIK"
        );
        assert_eq!(
            names.get("LEHMANBROTHERSHOLDINGS"),
            Some(&None),
            "two CIKs: ambiguous"
        );
        let col = |m: &RecordBatch, c: &str| {
            let a = m
                .column_by_name(c)
                .unwrap()
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap()
                .clone();
            (0..a.len())
                .map(|i| a.is_valid(i).then(|| a.value(i).to_owned()))
                .collect::<Vec<_>>()
        };
        let m = master_batch(
            &ok,
            &BTreeMap::new(),
            &names,
            &BTreeMap::new(),
            &|_, _| true,
            now,
        )
        .unwrap();
        assert_eq!(
            col(&m, "cik"),
            [Some("0001110783".into()), None],
            "MON by name; LEH ambiguous"
        );
        assert!(
            col(&m, "resolution_note")[0]
                .as_deref()
                .unwrap()
                .ends_with("; cik:name")
        );
        let mut active = ok[0].clone();
        active.code.delisted = false;
        let tickers = BTreeMap::from([("MON_old".to_owned(), "0000000001".to_owned())]);
        let m = master_batch(
            &[active],
            &tickers,
            &names,
            &BTreeMap::new(),
            &|_, _| true,
            now,
        )
        .unwrap();
        assert_eq!(
            col(&m, "cik"),
            [Some("0000000001".into())],
            "the current ticker's CIK wins"
        );
        let asof = NaiveDate::from_ymd_opt(2026, 10, 11);
        let sic = BTreeMap::from([(
            "0000000001".to_owned(),
            (Some("2800".to_owned()), Some("Chemicals".to_owned()), asof),
        )]);
        let with = with_sic(&m, &sic).unwrap();
        assert_eq!(col(&with, "sic"), [Some("2800".into())]);
        assert_eq!(sic_by_cik(&with), sic, "SIC survives a rebuild by CIK");
        let blank = BTreeMap::from([("0000000001".to_owned(), (None, None, asof))]);
        assert_eq!(
            sic_by_cik(&with_sic(&m, &blank).unwrap()),
            blank,
            "a blank SIC keeps its sic_asof"
        );
        assert_eq!(col(&with_sic(&m, &BTreeMap::new()).unwrap(), "sic"), [None]);
        let m = master_batch(
            &ok,
            &BTreeMap::new(),
            &names,
            &BTreeMap::new(),
            &|_, _| false,
            now,
        )
        .unwrap();
        assert_eq!(
            col(&m, "cik"),
            [None, None],
            "an unconfirmed name match stays null"
        );
        let d = |s: &str| NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap();
        let forms = vec![
            ("8-K".to_owned(), d("1996-01-02")),
            ("10-Q".to_owned(), d("2009-05-04")),
            ("20-F".to_owned(), d("2018-03-01")),
        ];
        assert_eq!(
            report_range(&forms),
            Some((d("2009-05-04"), d("2018-03-01"))),
            "an 8-K confirms nothing; a 20-F does"
        );
        assert_eq!(report_range(&forms[..1].to_vec()), None);
        let filed = Some((d("2019-01-01"), d("2021-12-31")));
        assert!(
            cik_confirmed(Some((d("2005-01-03"), d("2018-06-01"))), filed),
            "within the slack year"
        );
        assert!(
            !cik_confirmed(Some((d("2005-01-03"), d("2017-06-01"))), filed),
            "another era"
        );
        assert!(
            !cik_confirmed(None, filed)
                && !cik_confirmed(Some((d("2020-01-02"), d("2020-02-03"))), None)
        );
        assert!(
            !col(&m, "resolution_note")[0]
                .as_deref()
                .unwrap()
                .contains("cik:name")
        );
        let spans = BTreeMap::from([(
            "524908100".to_owned(),
            (
                NaiveDate::from_ymd_opt(2004, 10, 1).unwrap(),
                NaiveDate::from_ymd_opt(2008, 9, 30).unwrap(),
            ),
        )]);
        let preds = BTreeMap::from([(
            "BBG000BKRK35".to_owned(),
            vec![("0000000009".to_owned(), d("2005-06-30"))],
        )]);
        let s = spells_batch(
            &ok,
            &spans,
            &preds,
            &[],
            &QualityLog::new("test", d("2026-10-16")),
        )
        .unwrap();
        assert_eq!(
            s.num_rows(),
            8,
            "MON_old: code, ticker, isin, cusip; LEH: code, ticker, cusip, a predecessor's CIK"
        );
        assert_eq!(
            col(&s, "value")
                .iter()
                .zip(col(&s, "source"))
                .filter(|(_, src)| src.as_deref() == Some("edgar_succession"))
                .map(|(v, _)| v.clone())
                .collect::<Vec<_>>(),
            [Some("0000000009".to_owned())]
        );
    }

    type SpellRow = (
        String,
        String,
        String,
        Option<NaiveDate>,
        Option<NaiveDate>,
        String,
    );

    /// `(figi, id_type, value, valid_from, valid_to, source)` of each spell of `b`.
    fn spell_rows(b: &RecordBatch) -> Vec<SpellRow> {
        use arrow::array::AsArray;
        use arrow::datatypes::Date32Type;
        let s = |c: usize| b.column(c).as_string::<i32>().clone();
        let d = |c: usize| b.column(c).as_primitive::<Date32Type>().clone();
        let (f, t, v, from, to, src) = (s(0), s(1), s(2), d(3), d(4), s(5));
        let date = |a: &arrow::array::Date32Array, i| a.is_valid(i).then(|| a.value_as_date(i));
        (0..b.num_rows())
            .map(|i| {
                (
                    f.value(i).to_owned(),
                    t.value(i).to_owned(),
                    v.value(i).to_owned(),
                    date(&from, i).flatten(),
                    date(&to, i).flatten(),
                    src.value(i).to_owned(),
                )
            })
            .collect()
    }

    /// An overrides file with the header and `rows`.
    fn overrides_file(rows: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("identifier_overrides.csv");
        std::fs::write(&p, format!("figi,cik,from_date,to_date,note\n{rows}")).unwrap();
        (dir, p)
    }

    const GOOGL: &str = "BBG009S39JX6";

    #[test]
    fn overrides_reject_an_unknown_figi() {
        let (_dir, p) = overrides_file("BBG000NOPE00,1288776,,2015-10-01,not a security\n");
        let e = overrides(&p, &HashSet::from([GOOGL.to_owned()])).unwrap_err();
        assert!(e.contains("BBG000NOPE00"), "{e}");
    }

    #[test]
    fn overrides_need_a_to_date() {
        let (_dir, p) = overrides_file("BBG009S39JX6,1288776,2004-08-19,,Google Inc\n");
        let e = overrides(&p, &HashSet::from([GOOGL.to_owned()])).unwrap_err();
        assert!(e.contains("to_date"), "{e}");
    }

    #[test]
    fn overrides_become_cik_spells() {
        let (_dir, p) = overrides_file(
            "BBG009S39JX6,1288776,2004-08-19,2015-10-01,\"Google Inc, 8-K12B 2015-10-02\"\n",
        );
        let o = overrides(&p, &HashSet::from([GOOGL.to_owned()])).unwrap();
        assert_eq!(
            o,
            [(
                GOOGL.to_owned(),
                "0001288776".to_owned(),
                Some(day(2004, 8, 19)),
                day(2015, 10, 1)
            )]
        );
        let log = QualityLog::new("test", day(2026, 10, 16));
        let s = spells_batch(&[], &BTreeMap::new(), &BTreeMap::new(), &o, &log).unwrap();
        assert_eq!(
            spell_rows(&s),
            [(
                GOOGL.into(),
                "cik".into(),
                "0001288776".into(),
                Some(day(2004, 8, 19)),
                Some(day(2015, 10, 1)),
                "override".into()
            )]
        );
        assert!(log.rows().is_empty());
    }

    #[test]
    fn overrides_skip_the_taken_rule() {
        // PSKY: Paramount Global (813828) is VIAC's filer, so the automatic rule never links it.
        let (viac, psky) = ("BBG000C496P7", "BBG01VS5NK99");
        let s = |v: &[&str]| Arc::new(StringArray::from(v.to_vec())) as ArrayRef;
        let master = RecordBatch::try_new(
            nullable(&[
                ("figi", DataType::Utf8),
                ("cik", DataType::Utf8),
                ("name", DataType::Utf8),
                ("figi_name", DataType::Utf8),
            ]),
            vec![
                s(&[viac, psky]),
                s(&["0000813828", "0002041610"]),
                s(&["Paramount Global", "Paramount Skydance Corp"]),
                s(&["PARAMOUNT GLOBAL", "PARAMOUNT GLOBAL"]),
            ],
        )
        .unwrap();
        let all = HashMap::from([
            (
                "0000813828".to_owned(),
                vec![
                    ("10-Q".to_owned(), day(2025, 5, 8)),
                    ("25-NSE".to_owned(), day(2025, 8, 7)),
                ],
            ),
            (
                "0002041610".to_owned(),
                vec![("8-K12B".to_owned(), day(2025, 8, 7))],
            ),
        ]);
        let p0 = BTreeMap::from([
            (viac.to_owned(), day(2005, 1, 3)),
            (psky.to_owned(), day(2005, 1, 3)),
        ]);
        let auto = master_predecessors(
            &master,
            &p0,
            &cik_candidates("PARAMOUNT GLOBAL:0000813828:\n"),
            &mut |c| all.get(c).cloned(),
        );
        assert!(auto.is_empty(), "taken by VIAC");
        let o = [(
            psky.to_owned(),
            "0000813828".to_owned(),
            None,
            day(2025, 8, 6),
        )];
        let current = HashMap::from([
            (viac.to_owned(), "0000813828".to_owned()),
            (psky.to_owned(), "0002041610".to_owned()),
        ]);
        assert_eq!(check_overrides(&o, &current, &auto, &all), Ok(()));
    }

    #[test]
    fn overrides_reject_the_securitys_own_filer() {
        let current = HashMap::from([(GOOGL.to_owned(), "0001652044".to_owned())]);
        let o = [(
            GOOGL.to_owned(),
            "0001652044".to_owned(),
            None,
            day(2015, 10, 1),
        )];
        let e = check_overrides(&o, &current, &BTreeMap::new(), &HashMap::new()).unwrap_err();
        assert!(e.contains(GOOGL) && e.contains("own filer"), "{e}");
    }

    #[test]
    fn overrides_must_end_before_the_notice() {
        let current = HashMap::from([(GOOGL.to_owned(), "0001652044".to_owned())]);
        let pool = HashMap::from([
            (
                "0001652044".to_owned(),
                // The latest notice ends a row; an earlier one (a chain's) does not.
                vec![
                    ("8-K12B".to_owned(), day(2012, 1, 3)),
                    ("8-K12B".to_owned(), day(2015, 10, 2)),
                ],
            ),
            (
                "0001288776".to_owned(),
                vec![("10-Q".to_owned(), day(2015, 7, 23))],
            ),
        ]);
        let check = |cik: &str, to| {
            let o = [(GOOGL.to_owned(), cik.to_owned(), None, to)];
            check_overrides(&o, &current, &BTreeMap::new(), &pool)
        };
        assert_eq!(check("0001288776", day(2015, 10, 1)), Ok(()));
        assert!(check("0001288776", day(2015, 10, 2)).is_err());
        let e = check("0001288776", day(2016, 2, 11)).unwrap_err();
        assert!(
            e.contains("not before its filer's notice 2015-10-02"),
            "{e}"
        );
        // No filer, a report only after to_date, or one more than 400 days before it.
        for (cik, to) in [
            ("0000000000", day(2015, 10, 1)),
            ("0001288776", day(2015, 7, 22)),
            ("0001288776", day(2016, 9, 1)),
        ] {
            let e = check(cik, to).unwrap_err();
            assert!(e.contains("no 10-K/10-Q/20-F/40-F"), "{e}");
        }
    }

    #[test]
    fn overrides_allow_one_predecessor_per_notice() {
        let (shld, dis) = ("BBG000PQ6YJ3", "BBG000BH4R78");
        let current = HashMap::from([
            (shld.to_owned(), "0001310067".to_owned()),
            (dis.to_owned(), "0001744489".to_owned()),
        ]);
        let row = |f: &str, c: &str, to| (f.to_owned(), c.to_owned(), None, to);
        // Sears Roebuck and Kmart Holding, for Sears Holdings' one notice.
        let two = [
            row(shld, "0000319256", day(2005, 3, 23)),
            row(shld, "0001229206", day(2005, 3, 23)),
        ];
        let e = check_overrides(&two, &current, &BTreeMap::new(), &HashMap::new()).unwrap_err();
        assert!(e.contains("one predecessor per notice"), "{e}");
        let auto = BTreeMap::from([(
            dis.to_owned(),
            vec![("0001001039".to_owned(), day(2019, 3, 19))],
        )]);
        let o = [row(dis, "0000029082", day(2019, 3, 19))];
        let e = check_overrides(&o, &current, &auto, &HashMap::new()).unwrap_err();
        assert!(e.contains("one predecessor per notice"), "{e}");
    }

    #[test]
    fn eligible_days_count_the_days_a_predecessor_could_fill() {
        let days = [
            day(2011, 6, 30),
            day(2011, 7, 1),
            day(2012, 1, 3),
            day(2013, 1, 2),
            day(2015, 10, 1),
            day(2015, 10, 2),
        ];
        // From 2011-07-01, before both the notice and the first fundamentals row.
        assert_eq!(gap_days(&days, day(2015, 10, 2), Some(day(2013, 1, 2))), 2);
        assert_eq!(gap_days(&days, day(2015, 10, 2), None), 4);
        assert_eq!(gap_days(&days, day(2015, 10, 2), Some(day(2009, 8, 6))), 0);
    }

    #[test]
    fn overrides_repeating_an_automatic_spell_are_dropped_with_a_warn() {
        let dis = "BBG000BH4R78";
        let auto = BTreeMap::from([(
            dis.to_owned(),
            vec![("0001001039".to_owned(), day(2019, 3, 19))],
        )]);
        let o = [(
            dis.to_owned(),
            "0001001039".to_owned(),
            None,
            day(2019, 3, 20),
        )];
        let log = QualityLog::new("test", day(2026, 10, 16));
        let b = spells_batch(&[], &BTreeMap::new(), &auto, &o, &log).unwrap();
        assert_eq!(
            spell_rows(&b),
            [(
                dis.into(),
                "cik".into(),
                "0001001039".into(),
                None,
                Some(day(2019, 3, 19)),
                "edgar_succession".into()
            )]
        );
        let r = log.rows();
        assert_eq!(r.len(), 1);
        assert_eq!((r[0].level, r[0].entity.as_str()), (Level::Warn, dis));
    }

    #[test]
    fn candidates_rank_same_sic_and_address_first() {
        let f = |v: &[(&str, NaiveDate)]| -> Forms {
            v.iter().map(|(x, d)| ((*x).to_owned(), *d)).collect()
        };
        // Reported, then deregistered at Alphabet's notice.
        let gone = f(&[("10-Q", day(2015, 7, 23)), ("25-NSE", day(2015, 10, 2))]);
        let forms = HashMap::from([
            (
                "0001652044".to_owned(),
                f(&[("8-K12B", day(2015, 10, 2)), ("10-Q", day(2015, 10, 29))]),
            ),
            ("0001288776".to_owned(), gone.clone()),
            ("0000000002".to_owned(), gone.clone()),
            ("0000000003".to_owned(), gone.clone()),
            ("0000000004".to_owned(), gone.clone()),
            ("0000000007".to_owned(), gone),
            // Never deregistered (and a successor with no notice).
            ("0000000005".to_owned(), f(&[("10-Q", day(2015, 7, 23))])),
            // Deregistered, but no report in the 400 days before.
            (
                "0000000006".to_owned(),
                f(&[("10-K", day(2010, 3, 1)), ("15-12B", day(2015, 10, 5))]),
            ),
        ]);
        let m = |name: &str, sic: &str, street: &str, zip: &str, phone: &str| {
            filer_meta(&json!({
                "name": name, "sic": sic, "phone": phone,
                "addresses": {"business": {"street1": street, "zipCode": zip}}
            }))
        };
        let (here, there) = ("1600 Amphitheatre Parkway", "1 Elm St");
        let meta = HashMap::from([
            (
                "0001652044".to_owned(),
                m("Alphabet Inc.", "7370", here, "94043", "650-253-0000"),
            ),
            (
                "0001288776".to_owned(),
                m(
                    "GOOGLE INC.",
                    "7370",
                    "1600 AMPHITHEATRE PARKWAY",
                    "94043-1351",
                    "650 253-0000",
                ),
            ),
            (
                "0000000002".to_owned(),
                m("SIC", "7370", there, "10001", "212-555-0100"),
            ),
            (
                "0000000003".to_owned(),
                m("ADDRESS AND PHONE", "6798", here, "94043", "(650) 253-0000"),
            ),
            (
                "0000000004".to_owned(),
                m("ADDRESS", "6798", here, "94043", "212-555-0100"),
            ),
            (
                "0000000007".to_owned(),
                m("PHONE", "6798", there, "10001", "+1 650 253 0000"),
            ),
        ]);
        let got = succession_candidates(
            &[
                (GOOGL.to_owned(), "0001652044".to_owned()),
                ("BBG000NONE00".to_owned(), "0000000005".to_owned()),
            ],
            &forms,
            &meta,
        );
        assert_eq!(
            got.iter()
                .map(|c| (c.cik.as_str(), c.score))
                .collect::<Vec<_>>(),
            [
                ("0001288776", 7),
                ("0000000002", 4),
                ("0000000003", 3),
                ("0000000004", 2),
                ("0000000007", 1)
            ]
        );
        assert_eq!(
            got[0],
            Candidate {
                figi: GOOGL.into(),
                successor_cik: "0001652044".into(),
                notice: day(2015, 10, 2),
                cik: "0001288776".into(),
                name: "GOOGLE INC.".into(),
                score: 7
            }
        );
    }
}

/// The orchestration of a J4a run.
pub mod run {
    use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
    use std::path::Path;

    use arrow::array::AsArray;

    use chrono::{Datelike, NaiveDate, Utc};

    use super::{Figi, Unresolved};
    use crate::eodhd::Code;
    use crate::infra::fetch::{Fatal, Fetcher, Outcome, Request};
    use crate::infra::landing::{self, sha256_hex};
    use crate::infra::manifest::Manifest;
    use crate::infra::quality::{Level, QualityLog, Row};

    /// A run failure.
    #[derive(Debug, thiserror::Error)]
    pub enum RunError {
        /// The source must stop.
        #[error(transparent)]
        Fatal(#[from] Fatal),
        /// The EODHD symbol lists.
        #[error(transparent)]
        Symbols(#[from] crate::eodhd::run::RunError),
        /// Manifest error.
        #[error("manifest: {0}")]
        Manifest(#[from] rusqlite::Error),
        /// Reading a landed body.
        #[error("{0}")]
        Io(#[from] std::io::Error),
        /// Writing the lake.
        #[error("lake: {0}")]
        Lake(#[from] lake::LakeError),
        /// Building rows (a bug).
        #[error("arrow: {0}")]
        Arrow(#[from] arrow::error::ArrowError),
        /// A PDF that cannot be read, or a worker thread that died.
        #[error("{0}")]
        Other(String),
    }

    /// Everything a run needs.
    pub struct Job {
        /// EODHD context (symbol lists).
        pub eodhd: crate::eodhd::run::Ctx,
        /// SEC files (13(f) lists, ticker files).
        pub sec: Fetcher,
        /// OpenFIGI.
        pub figi: Fetcher,
        /// Jobs per OpenFIGI request (100 with a key, 10 without).
        pub batch: usize,
        /// The manifest.
        pub manifest: std::sync::Arc<Manifest>,
        /// The run's quality log.
        pub quality: QualityLog,
        /// First 13(f) quarter (`BACKFILL_START`'s quarter, less one).
        pub first_quarter: (i32, u32),
        /// Last 13(f) quarter; `None` = the current one.
        pub last_quarter: Option<(i32, u32)>,
        /// Without an OpenFIGI key, refuse a mapping larger than this many lookups.
        pub keyless_limit: Option<usize>,
        /// The landed EDGAR submissions zip (the filers of the training-only keys, D17); `None`
        /// gives no such key.
        pub submissions: Option<std::path::PathBuf>,
        /// `config/identifier_overrides.csv`: the owner's predecessor filers ([`super::overrides`]).
        pub overrides: std::path::PathBuf,
        /// Where the predecessor candidates go (`reports/predecessor_candidates.csv`).
        pub candidates_csv: std::path::PathBuf,
    }

    /// What a run produced.
    #[derive(Debug, Clone, Default)]
    pub struct Summary {
        /// Codes in scope.
        pub codes: usize,
        /// Resolved through the ISIN.
        pub by_isin: usize,
        /// Resolved through a 13(f) CUSIP.
        pub by_cusip: usize,
        /// Resolved as a rename or vendor twin of a resolved code.
        pub by_rename: usize,
        /// Given a training-only key `EOD:<code>` (no FIGI, D17).
        pub by_eod_code: usize,
        /// Unresolved: no match.
        pub no_match: usize,
        /// Unresolved: ambiguous.
        pub ambiguous: usize,
        /// Found, but not a common stock (outside D12).
        pub out_of_scope: usize,
        /// Distinct FIGIs written.
        pub securities: usize,
        /// 13(f) quarters read.
        pub quarters: usize,
        /// Distinct 13(f) CUSIPs.
        pub cusips: usize,
    }

    /// Name key -> CIKs ([`super::cik_candidates`]).
    type Names = BTreeMap<String, BTreeSet<String>>;

    fn body(m: &Manifest, key: (&str, &str, &str)) -> Result<Option<Vec<u8>>, RunError> {
        match m.landed(key)? {
            Some((p, _, _)) => Ok(Some(landing::read(Path::new(&p))?)),
            None => Ok(None),
        }
    }

    /// Every 13(f) CUSIP with the first and last day of the quarters it was listed in.
    async fn thirteen_f(
        job: &Job,
        today: NaiveDate,
    ) -> Result<(BTreeMap<String, (NaiveDate, NaiveDate)>, usize), RunError> {
        let now = job
            .last_quarter
            .unwrap_or((today.year(), (today.month() - 1) / 3 + 1));
        let mut span: BTreeMap<String, (NaiveDate, NaiveDate)> = BTreeMap::new();
        let mut read = 0;
        for (y, q) in super::quarters(job.first_quarter, now) {
            let start = NaiveDate::from_ymd_opt(y, (q - 1) * 3 + 1, 1).unwrap_or_default();
            let end = start
                .checked_add_months(chrono::Months::new(3))
                .and_then(|d| d.pred_opt())
                .unwrap_or(start);
            let urls = super::list_urls(y, q);
            for (i, (ext, url)) in urls.iter().enumerate() {
                let (ext, url) = (*ext, url.as_str());
                let chunk = format!("{y}q{q}-{i}.{ext}");
                let r = Request {
                    entity: "13flist",
                    chunk: &chunk,
                    url,
                    ext,
                    cost: 1,
                    dataset: "security_master",
                    empty_is_gone: false,
                };
                if matches!(
                    job.sec.fetch(&r).await?,
                    Outcome::Failed(_) | Outcome::Gone(_)
                ) {
                    continue;
                }
                let Some(bytes) = body(&job.manifest, (job.sec.spec.id, "13flist", &chunk))? else {
                    continue;
                };
                // The SEC posts a quarter's list at one URL: the candidates tried before it are
                // not there, so they stop being retried (gate G1).
                for (j, (e, _)) in urls.iter().enumerate().take(i) {
                    job.manifest.supersede(
                        (job.sec.spec.id, "13flist", &format!("{y}q{q}-{j}.{e}")),
                        &format!("the list is at {chunk}"),
                    )?;
                }
                let text = if ext == "pdf" {
                    tokio::task::spawn_blocking(move || super::pdf_text(&bytes))
                        .await
                        .map_err(|e| RunError::Other(e.to_string()))?
                        .map_err(RunError::Other)?
                } else {
                    String::from_utf8_lossy(&bytes).into_owned()
                };
                for c in super::parse_13f(&text) {
                    let e = span.entry(c).or_insert((start, end));
                    e.0 = e.0.min(start);
                    e.1 = e.1.max(end);
                }
                read += 1;
                break;
            }
        }
        Ok((span, read))
    }

    /// Map `values` through OpenFIGI in batches; every answered batch is landed (chunk = the
    /// batch's hash, so a re-run skips it).
    async fn map(
        job: &Job,
        id_type: &str,
        values: &[String],
    ) -> Result<BTreeMap<String, Figi>, RunError> {
        if let Some(limit) = job.keyless_limit.filter(|l| values.len() > *l) {
            return Err(RunError::Other(format!(
                "{} {id_type} lookups without OPENFIGI_API_KEY would take about {} minutes (limit {limit}); set the free key",
                values.len(),
                values.len() / 250
            )));
        }
        let mut out = BTreeMap::new();
        for chunk_values in values.chunks(job.batch.max(1)) {
            let request = super::jobs_json(id_type, chunk_values);
            let chunk = sha256_hex(request.as_bytes())
                .get(..16)
                .unwrap_or_default()
                .to_owned();
            let entity = id_type.to_ascii_lowercase();
            let r = Request {
                entity: &entity,
                chunk: &chunk,
                url: "https://api.openfigi.com/v3/mapping",
                ext: "json",
                cost: 1,
                dataset: "security_master",
                empty_is_gone: false,
            };
            if matches!(
                job.figi.post(&r, &request).await?,
                Outcome::Failed(_) | Outcome::Gone(_)
            ) {
                // Read as empty, a batch never answered would drop its securities from the master.
                return Err(RunError::Other(format!(
                    "OpenFIGI {id_type} batch {chunk} is not landed (see data_quality)"
                )));
            }
            if let Some(b) = body(&job.manifest, (job.figi.spec.id, &entity, &chunk))? {
                for (v, f) in chunk_values.iter().zip(super::parse_mapping(&b)) {
                    if let Some(f) = f {
                        out.insert(v.clone(), f);
                    }
                }
            }
        }
        Ok(out)
    }

    /// Current ticker -> 10-digit CIK from the SEC's `company_tickers_exchange.json`.
    async fn ciks(job: &Job, today: NaiveDate) -> Result<BTreeMap<String, String>, RunError> {
        let chunk = format!("company_tickers_exchange-{today}");
        let url = "https://www.sec.gov/files/company_tickers_exchange.json";
        let r = Request {
            entity: "company_tickers",
            chunk: &chunk,
            url,
            ext: "json",
            cost: 1,
            dataset: "security_master",
            empty_is_gone: false,
        };
        job.sec.fetch(&r).await?;
        let mut out = BTreeMap::new();
        if let Some(b) = body(&job.manifest, (job.sec.spec.id, "company_tickers", &chunk))? {
            let v: serde_json::Value = serde_json::from_slice(&b).unwrap_or_default();
            for row in v
                .get("data")
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
            {
                let (Some(cik), Some(t)) = (
                    row.get(0).and_then(serde_json::Value::as_u64),
                    row.get(2).and_then(serde_json::Value::as_str),
                ) else {
                    continue;
                };
                if let Some(t) = crate::eodhd::code_ticker(t) {
                    out.entry(t).or_insert_with(|| format!("{cik:010}"));
                }
            }
        } else {
            return Err(RunError::Other(format!(
                "SEC {chunk} is not landed (see data_quality)"
            )));
        }
        Ok(out)
    }

    /// EDGAR name -> its CIKs from `cik-lookup-data.txt`, landed once a month (it changes slowly):
    /// with and without jurisdiction tags, and as filed ([`super::exact_candidates`]).
    async fn cik_names(job: &Job, today: NaiveDate) -> Result<(Names, Names), RunError> {
        let chunk = format!("cik-lookup-data-{}", today.format("%Y-%m"));
        let r = Request {
            entity: "cik_lookup",
            chunk: &chunk,
            url: "https://www.sec.gov/Archives/edgar/cik-lookup-data.txt",
            ext: "txt",
            cost: 1,
            dataset: "security_master",
            empty_is_gone: false,
        };
        job.sec.fetch(&r).await?;
        let text = body(&job.manifest, (job.sec.spec.id, "cik_lookup", &chunk))?
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .ok_or_else(|| {
                RunError::Other(format!("SEC {chunk} is not landed (see data_quality)"))
            })?;
        Ok((super::cik_candidates(&text), super::exact_candidates(&text)))
    }

    /// Run J4a: resolve `codes` (all in-scope codes when `None`) and write #31 and #36.
    ///
    /// # Errors
    ///
    /// [`RunError`]; the quality rows gathered so far are kept by the caller.
    pub async fn run(
        job: &Job,
        lake: &lake::Lake,
        today: NaiveDate,
        codes: Option<Vec<Code>>,
    ) -> Result<Summary, RunError> {
        let mut codes = match codes {
            Some(c) => c,
            None => crate::eodhd::run::symbols(&job.eodhd, today).await?,
        };
        for (code, isin) in crate::eodhd::run::REFERENCE {
            if !codes.iter().any(|c| c.code == *code) {
                codes.push(Code {
                    code: (*code).into(),
                    ticker: (*code).into(),
                    name: (*code).into(),
                    isin: Some((*isin).into()),
                    delisted: false,
                    exchange: String::new(),
                });
            }
        }
        let mut s = Summary {
            codes: codes.len(),
            ..Summary::default()
        };
        let (span, quarters) = thirteen_f(job, today).await?;
        s.quarters = quarters;
        s.cusips = span.len();
        println!(
            "identity: {} codes, {quarters} 13(f) quarters, {} distinct CUSIPs",
            s.codes, s.cusips
        );
        let isins: Vec<String> = codes
            .iter()
            .filter_map(|c| c.isin.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let by_isin = map(job, "ID_ISIN", &isins).await?;
        // The name pool needs only CUSIPs no code reaches through its own ISIN.
        let covered: BTreeSet<&str> = by_isin
            .keys()
            .filter_map(|i| super::isin_cusip(i))
            .collect();
        let pool: Vec<String> = span
            .keys()
            .filter(|c| !covered.contains(c.as_str()))
            .cloned()
            .collect();
        let by_cusip = map(job, "ID_CUSIP", &pool).await?;
        let (mut ok, mut bad) = super::resolve(&codes, &by_isin, &by_cusip);
        // Renames and vendor twins, from the prices already in the landing zone (no requests).
        let unresolved: Vec<Code> = bad
            .iter()
            .filter(|(_, w)| !matches!(w, Unresolved::OutOfScope(_)))
            .map(|(c, _)| c.clone())
            .collect();
        let manifest = job.manifest.clone();
        let mut bars = |code: &str| {
            let entity = format!("{code}.US");
            let path = manifest
                .raw_path(("eodhd", &entity, "eod-full"))
                .ok()
                .flatten()?;
            landing::read(Path::new(&path))
                .ok()
                .map(|b| super::closes(&b))
        };
        let links = super::rename_links(&unresolved, &ok, &mut bars);
        let linked: BTreeSet<String> = links.iter().map(|r| r.code.code.clone()).collect();
        bad.retain(|(c, _)| !linked.contains(&c.code));
        ok.extend(links);
        let cik = ciks(job, today).await?;
        let (candidates, exact) = cik_names(job, today).await?;
        let names = super::unique_ciks(&candidates);
        // Every filer is read from the landed submissions zip (no requests): the reports that
        // confirm a CIK found by name, names several filers share, the D17 training-only keys
        // and the predecessor filers.
        let mut subs = match &job.submissions {
            Some(p) => Some(crate::edgar::open(p).map_err(|e| RunError::Other(e.to_string()))?),
            None => None,
        };
        if subs.is_none() {
            println!(
                "identity: no submissions zip landed, no CIKs by name, training-only keys or predecessor filers"
            );
        }
        let mut zip_error = None;
        let mut cache: BTreeMap<String, Option<super::Forms>> = BTreeMap::new();
        let mut forms = |c: &str| {
            cache
                .entry(c.to_owned())
                .or_insert_with(
                    || match subs.as_mut().map(|z| crate::edgar::filer_filings(z, c)) {
                        Some(Ok(f)) => {
                            f.map(|f| f.into_iter().map(|x| (x.form, x.filing_date)).collect())
                        }
                        Some(Err(e)) => {
                            zip_error.get_or_insert(e.to_string());
                            None
                        }
                        None => None,
                    },
                )
                .clone()
        };
        let mut spans =
            |code: &str| bars(code).and_then(|b| Some((*b.keys().next()?, *b.keys().next_back()?)));
        // Each CIK found by name must have filed a report while the security traded
        // (`cik_confirmed`).
        let (mut priced, mut filed) = (BTreeMap::new(), BTreeMap::new());
        for r in &ok {
            if !r.code.delisted && cik.contains_key(&r.code.ticker) {
                continue;
            }
            let Some(Some(c)) = names.get(&super::name_key(&r.code.name)) else {
                continue;
            };
            if !filed.contains_key(c) {
                filed.insert(c.clone(), forms(c).as_ref().and_then(super::report_range));
            }
            priced.insert(r.code.code.clone(), spans(&r.code.code));
        }
        let shared = super::shared_name_ciks(&ok, &candidates, &exact, &mut spans, &mut forms);
        let mut chosen: BTreeMap<String, String> = BTreeMap::new();
        for (code, (c, _, p)) in shared {
            priced.insert(code.clone(), Some(p));
            chosen.insert(code, c);
        }
        println!(
            "identity: {} CIKs of names several filers share",
            chosen.len()
        );
        let taken: BTreeSet<String> = {
            let confirm = |r: &super::Resolved, c: &str| {
                super::cik_confirmed(
                    priced.get(&r.code.code).copied().flatten(),
                    filed.get(c).copied().flatten(),
                )
            };
            let m = super::master_batch(&ok, &cik, &names, &chosen, &confirm, Utc::now())?;
            let col = m.column_by_name("cik").map(|c| {
                c.as_string::<i32>()
                    .iter()
                    .flatten()
                    .map(str::to_owned)
                    .collect()
            });
            col.unwrap_or_default()
        };
        let unresolved_now: Vec<Code> = bad
            .iter()
            .filter(|(_, w)| matches!(w, Unresolved::NoMatch))
            .map(|(c, _)| c.clone())
            .collect();
        let keyed = super::eod_keys(
            &unresolved_now,
            &candidates,
            &exact,
            &taken,
            &mut spans,
            &mut forms,
        );
        for k in &keyed {
            priced.insert(k.resolved.code.code.clone(), Some(k.priced));
        }
        let keyed_codes: BTreeSet<&str> = keyed
            .iter()
            .map(|k| k.resolved.code.code.as_str())
            .collect();
        bad.retain(|(c, _)| !keyed_codes.contains(c.code.as_str()));
        ok.extend(keyed.into_iter().map(|k| k.resolved));
        let count = |f: fn(&super::Resolution) -> bool| ok.iter().filter(|r| f(&r.how)).count();
        s.by_isin = count(|h| matches!(h, super::Resolution::Isin(_)));
        s.by_cusip = count(|h| {
            matches!(
                h,
                super::Resolution::Cusip13f(_) | super::Resolution::Cusip13fCut(_)
            )
        });
        s.by_rename = count(|h| matches!(h, super::Resolution::Rename(_)));
        s.by_eod_code = count(|h| matches!(h, super::Resolution::EodCode(..)));
        for (c, why) in &bad {
            let note = match why {
                Unresolved::NoMatch => {
                    s.no_match += 1;
                    format!(
                        "identity_unresolved: no FIGI (isin {:?}, name {:?})",
                        c.isin,
                        super::normalize_name(&c.name)
                    )
                }
                Unresolved::Ambiguous(f) => {
                    s.ambiguous += 1;
                    format!(
                        "identity_unresolved: ambiguous name {:?}: {}",
                        super::normalize_name(&c.name),
                        f.join(" ")
                    )
                }
                Unresolved::OutOfScope(t) => {
                    s.out_of_scope += 1;
                    format!("out_of_scope: {t}")
                }
            };
            let level = if matches!(why, Unresolved::OutOfScope(_)) {
                Level::Ok
            } else {
                Level::Warn
            };
            job.quality.push(Row {
                source: "OpenFIGI",
                dataset: "security_master".into(),
                entity: format!("{}.US", c.code),
                chunk: "identity".into(),
                level,
                attempts: 1,
                notes: Some(note),
            });
        }
        let confirm = |r: &super::Resolved, c: &str| {
            super::cik_confirmed(
                priced.get(&r.code.code).copied().flatten(),
                filed.get(c).copied().flatten(),
            )
        };
        let rejected = ok
            .iter()
            .filter(|r| priced.contains_key(&r.code.code))
            .filter(|r| {
                names
                    .get(&super::name_key(&r.code.name))
                    .cloned()
                    .flatten()
                    .is_some_and(|c| !confirm(r, &c))
            })
            .count();
        println!(
            "identity: {} name-matched codes, {rejected} CIKs rejected (no report while priced)",
            priced.len()
        );
        let master = super::master_batch(&ok, &cik, &names, &chosen, &confirm, Utc::now())?;
        let mut first_bar: BTreeMap<String, NaiveDate> = BTreeMap::new();
        for r in &ok {
            if let Some((p0, _)) = spans(&r.code.code) {
                let e = first_bar.entry(r.figi.figi.clone()).or_insert(p0);
                *e = (*e).min(p0);
            }
        }
        let preds = super::master_predecessors(&master, &first_bar, &candidates, &mut forms);
        if let Some(e) = zip_error {
            return Err(RunError::Other(format!("submissions zip: {e}")));
        }
        println!(
            "identity: {} predecessor filers of {} securities (8-K12B/8-K12G3 successions)",
            preds.values().map(Vec::len).sum::<usize>(),
            preds.len()
        );
        let secs = securities(&master)?;
        let figis: HashSet<String> = secs.iter().map(|s| s.0.clone()).collect();
        let ovr = super::overrides(&job.overrides, &figis).map_err(RunError::Other)?;
        let current: HashMap<String, String> = secs
            .iter()
            .filter_map(|s| Some((s.0.clone(), s.1.clone()?)))
            .collect();
        let pool = index_forms(job, today)?;
        super::check_overrides(&ovr, &current, &preds, &pool)
            .map_err(|e| RunError::Other(format!("{}: {e}", job.overrides.display())))?;
        // For the owner (O6): the securities with no `cik` spell, and every filer that passes
        // `succession` for theirs, whatever its name.
        let spelled: BTreeSet<&str> = preds
            .keys()
            .map(String::as_str)
            .chain(ovr.iter().map(|o| o.0.as_str()))
            .collect();
        let successors: Vec<(String, String)> = secs
            .iter()
            .filter(|s| !spelled.contains(s.0.as_str()))
            .filter_map(|s| Some((s.0.clone(), s.1.clone()?)))
            .collect();
        // The first pass names the filers whose submissions JSON the second pass scores.
        let mut meta = HashMap::new();
        if let Some(z) = subs.as_mut() {
            for c in super::succession_candidates(&successors, &pool, &meta)
                .iter()
                .flat_map(|c| [&c.successor_cik, &c.cik])
            {
                let Some(b) = crate::edgar::entry(z, &format!("CIK{c}.json"))
                    .map_err(|e| RunError::Other(e.to_string()))?
                else {
                    continue;
                };
                let v: serde_json::Value = serde_json::from_slice(&b)
                    .map_err(|e| RunError::Other(format!("submissions CIK{c}.json: {e}")))?;
                meta.insert(c.clone(), super::filer_meta(&v));
            }
        }
        let found = super::succession_candidates(&successors, &pool, &meta);
        let noticed = successors
            .iter()
            .filter(|s| {
                pool.get(&s.1).is_some_and(|f| {
                    f.iter()
                        .any(|x| super::SUCCESSION_FORMS.contains(&x.0.as_str()))
                })
            })
            .count();
        println!(
            "identity: {} reviewed predecessor filers (overrides); {noticed} securities without a cik spell whose filer filed an 8-K12B or 8-K12G3 (indexes from 2005), {} candidates for {} of them",
            ovr.len(),
            found.len(),
            found.iter().map(|c| &c.figi).collect::<BTreeSet<_>>().len()
        );
        // J4 owns the SIC columns (`quant-ingest edgar sic`): keep them across a rebuild.
        let old = lake.read_dataset("security_master", None, &[], None)?;
        let master = super::with_sic(&master, &super::sic_by_cik(&old))?;
        s.securities = master.num_rows();
        // Everything that can fail runs before the two writes.
        let spells = super::spells_batch(&ok, &span, &preds, &ovr, &job.quality)?;
        write_candidates(&job.candidates_csv, &found, &secs, lake)?;
        lake.write_dataset("security_master", &master, lake::Mode::Replace)?;
        lake.write_dataset("security_spells", &spells, lake::Mode::Replace)?;
        Ok(s)
    }

    /// `(figi, cik, ticker)` of each row of a `security_master` batch.
    ///
    /// # Errors
    ///
    /// [`RunError::Other`] for a batch without the `figi`, `cik` or `ticker` column.
    fn securities(
        master: &arrow::array::RecordBatch,
    ) -> Result<Vec<(String, Option<String>, String)>, RunError> {
        use arrow::array::Array;
        let col = |n: &str| {
            master
                .column_by_name(n)
                .map(|c| c.as_string::<i32>().clone())
                .ok_or_else(|| RunError::Other(format!("security_master has no {n}")))
        };
        let (f, c, t) = (col("figi")?, col("cik")?, col("ticker")?);
        Ok((0..master.num_rows())
            .map(|i| {
                (
                    f.value(i).to_owned(),
                    c.is_valid(i).then(|| c.value(i).to_owned()),
                    t.value(i).to_owned(),
                )
            })
            .collect())
    }

    /// CIK -> its 8-K12B/8-K12G3, Form 25/15 and report filings (all that [`super::succession`]
    /// reads), from the landed quarterly form indexes (`quant-ingest edgar fetch`): a filer of
    /// any name, without reading every submissions JSON.
    ///
    /// # Errors
    ///
    /// A manifest error, or a landed index that cannot be read.
    // shortcut: the indexes start in 2005q1, so a notice before 2006 can miss a predecessor whose last report predates them; read those filers' submissions if one matters.
    fn index_forms(job: &Job, today: NaiveDate) -> Result<HashMap<String, super::Forms>, RunError> {
        let wanted: Vec<&str> = super::SUCCESSION_FORMS
            .iter()
            .chain(super::DEREGISTRATION_FORMS)
            .chain(super::REPORT_FORMS)
            .copied()
            .collect();
        let mut out: HashMap<String, super::Forms> = HashMap::new();
        for (y, q) in crate::edgar::quarters((2005, 1), today) {
            if let Some(b) = body(&job.manifest, ("sec_bulk", "form_idx", &format!("{y}q{q}")))? {
                for l in crate::edgar::index_lines(&b, &wanted) {
                    out.entry(l.cik).or_default().push((l.form, l.date));
                }
            }
        }
        Ok(out)
    }

    /// Writes `found` to `path` (`predecessor_candidates.csv`; a temp file, then a rename) with
    /// each security's ticker and its `eligible_days`: the eligible days of the last `universe`
    /// from 2011-07-01 ([`crate::gates::xbrl_start`]) before both the notice and the security's
    /// first `fundamentals` row, the days a predecessor could fill ([`super::gap_days`]).
    ///
    /// # Errors
    ///
    /// A lake read error (`universe`, `fundamentals`), or an I/O or CSV error on `path`.
    fn write_candidates(
        path: &Path,
        found: &[super::Candidate],
        secs: &[(String, Option<String>, String)],
        lake: &lake::Lake,
    ) -> Result<(), RunError> {
        use arrow::array::Array;
        use arrow::datatypes::Date32Type;
        let u = lake.read_dataset("universe", Some(&["figi", "date", "eligible"]), &[], None)?;
        let (f, d, e) = (
            u.column(0).as_string::<i32>(),
            u.column(1).as_primitive::<Date32Type>(),
            u.column(2).as_boolean(),
        );
        let want: BTreeSet<&str> = found.iter().map(|c| c.figi.as_str()).collect();
        let mut days: HashMap<&str, Vec<NaiveDate>> = HashMap::new();
        for i in (0..u.num_rows()).filter(|&i| e.value(i) && want.contains(f.value(i))) {
            if let Some(x) = d.value_as_date(i) {
                days.entry(f.value(i)).or_default().push(x);
            }
        }
        let fu = lake.read_dataset("fundamentals", Some(&["figi", "filing_date"]), &[], None)?;
        let (ff, fd) = (
            fu.column(0).as_string::<i32>(),
            fu.column(1).as_primitive::<Date32Type>(),
        );
        let mut first: HashMap<&str, NaiveDate> = HashMap::new();
        for i in (0..fu.num_rows()).filter(|&i| fd.is_valid(i) && want.contains(ff.value(i))) {
            if let Some(x) = fd.value_as_date(i) {
                let at = first.entry(ff.value(i)).or_insert(x);
                *at = (*at).min(x);
            }
        }
        let ticker: HashMap<&str, &str> =
            secs.iter().map(|s| (s.0.as_str(), s.2.as_str())).collect();
        let bad = |e: csv::Error| RunError::Other(format!("{}: {e}", path.display()));
        let tmp = path.with_extension("csv.tmp");
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut w = csv::Writer::from_path(&tmp).map_err(bad)?;
        w.write_record([
            "figi",
            "ticker",
            "successor_cik",
            "notice",
            "candidate_cik",
            "candidate_name",
            "score",
            "eligible_days",
        ])
        .map_err(bad)?;
        for c in found {
            let n = days.get(c.figi.as_str()).map_or(0, |v| {
                super::gap_days(v, c.notice, first.get(c.figi.as_str()).copied())
            });
            w.write_record([
                c.figi.as_str(),
                ticker.get(c.figi.as_str()).copied().unwrap_or_default(),
                &c.successor_cik,
                &c.notice.to_string(),
                &c.cik,
                &c.name,
                &c.score.to_string(),
                &n.to_string(),
            ])
            .map_err(bad)?;
        }
        w.flush()?;
        drop(w);
        std::fs::rename(&tmp, path)?;
        println!(
            "identity: {} candidate rows -> {}",
            found.len(),
            path.display()
        );
        Ok(())
    }

    #[cfg(test)]
    #[allow(clippy::unwrap_used, reason = "tests")]
    mod tests {
        use super::*;
        use crate::infra::SourceSpec;

        /// An offline run for a day whose SEC files and OpenFIGI batches were never landed stops
        /// before it writes, never reads them as empty (4.3 q7).
        #[tokio::test]
        async fn lookups_that_were_never_landed_stop_the_run() {
            let dir = tempfile::TempDir::new().unwrap();
            let day = NaiveDate::from_ymd_opt(2026, 10, 12).unwrap();
            let manifest = std::sync::Arc::new(Manifest::open(&dir.path().join("m.db")).unwrap());
            let quality = QualityLog::new("test", day);
            let offline = |spec| {
                let raw = dir.path().join("raw");
                let mut f =
                    Fetcher::new(spec, "test", manifest.clone(), raw, quality.clone()).unwrap();
                f.set_offline();
                f
            };
            let job = Job {
                eodhd: crate::eodhd::run::Ctx {
                    fetcher: offline(SourceSpec::EODHD),
                    manifest: manifest.clone(),
                    stage: dir.path().join("stage"),
                    key: String::new(),
                    from: day,
                    quality: quality.clone(),
                    base: String::new(),
                    figis: BTreeMap::new(),
                    cal: calendar::Calendar::rules_only(),
                },
                sec: offline(SourceSpec::SEC_13F),
                figi: offline(SourceSpec::OPENFIGI),
                batch: 100,
                manifest: manifest.clone(),
                quality: quality.clone(),
                first_quarter: (2026, 4),
                last_quarter: None,
                keyless_limit: None,
                submissions: None,
                overrides: dir.path().join("identifier_overrides.csv"),
                candidates_csv: dir.path().join("predecessor_candidates.csv"),
            };
            assert!(
                map(&job, "ID_ISIN", &["US78462F1030".into()])
                    .await
                    .is_err()
            );
            assert!(ciks(&job, day).await.is_err());
            assert!(cik_names(&job, day).await.is_err());
        }
    }
}
