//! J2 and J7: the EDGAR bulk zips and `fundamentals` (`BACKFILL.md` §5.2, `SOURCES.md` "SEC
//! EDGAR" and "Building `fundamentals` from `companyfacts`"). The zips are landed as
//! downloaded; parsing reads only the CIKs of `security_master` from them, and is a pure
//! function of the two zips plus that CIK list.

use std::collections::BTreeMap;
use std::path::Path;
use std::rc::Rc;

pub mod events;
pub mod facts;

use chrono::{Datelike, NaiveDate};

use crate::infra::fetch::{Fatal, Fetcher, Outcome, Request};

/// The bulk submissions zip (all filers).
pub const SUBMISSIONS_ZIP: &str =
    "https://www.sec.gov/Archives/edgar/daily-index/bulkdata/submissions.zip";
/// The bulk XBRL facts zip (all filers).
pub const FACTS_ZIP: &str = "https://www.sec.gov/Archives/edgar/daily-index/xbrl/companyfacts.zip";

/// `(entity, url)` of the two zips, in the manifest under source `sec_bulk`.
pub const ZIPS: [(&str, &str); 2] = [
    ("submissions_zip", SUBMISSIONS_ZIP),
    ("companyfacts_zip", FACTS_ZIP),
];

/// Quarters `(year, q)` from `first` through the last completed quarter before `today`.
#[must_use]
pub fn quarters(first: (i32, u32), today: NaiveDate) -> Vec<(i32, u32)> {
    let current = (today.year(), (today.month() - 1) / 3 + 1);
    let mut out = Vec::new();
    let (mut y, mut q) = first;
    while (y, q) < current {
        out.push((y, q));
        (y, q) = if q == 4 { (y + 1, 1) } else { (y, q + 1) };
    }
    out
}

/// J2: lands the two zips (chunk = the fetch date; `Last-Modified` is in the sidecar) and the
/// `form.idx` of every completed quarter from `first` (cross-check input for gate G7).
///
/// shortcut: a zip is fetched in one GET held in memory (about 1.5 GB each), not resumed with
/// `Range`; upgrade if the download fails on this link.
///
/// # Errors
///
/// [`Fatal`] from the fetcher (manifest, landing, refused by SEC).
pub async fn fetch(
    sec: &Fetcher,
    today: NaiveDate,
    first: (i32, u32),
) -> Result<BTreeMap<String, Outcome>, Fatal> {
    let mut out = BTreeMap::new();
    let day = today.to_string();
    for (entity, url) in ZIPS {
        let r = Request {
            entity,
            chunk: &day,
            url,
            ext: "zip",
            cost: 1,
            dataset: "fundamentals",
            empty_is_gone: false,
        };
        out.insert(entity.to_owned(), sec.fetch(&r).await?);
    }
    for (y, q) in quarters(first, today) {
        let (chunk, url) = (
            format!("{y}q{q}"),
            format!("https://www.sec.gov/Archives/edgar/full-index/{y}/QTR{q}/form.idx"),
        );
        let r = Request {
            entity: "form_idx",
            chunk: &chunk,
            url: &url,
            ext: "txt",
            cost: 1,
            dataset: "filing_events",
            empty_is_gone: false,
        };
        out.insert(format!("form_idx/{chunk}"), sec.fetch(&r).await?);
    }
    Ok(out)
}

/// Reads one entry of a landed zip, `None` when the zip has no such entry.
///
/// # Errors
///
/// I/O and zip format errors.
pub fn entry(
    zip: &mut zip::ZipArchive<std::fs::File>,
    name: &str,
) -> Result<Option<Vec<u8>>, zip::result::ZipError> {
    use std::io::Read;
    let mut f = match zip.by_name(name) {
        Ok(f) => f,
        Err(zip::result::ZipError::FileNotFound) => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut buf = Vec::with_capacity(usize::try_from(f.size()).unwrap_or_default());
    f.read_to_end(&mut buf)?;
    Ok(Some(buf))
}

/// Opens a landed zip.
///
/// # Errors
///
/// I/O and zip format errors.
pub fn open(path: &Path) -> Result<zip::ZipArchive<std::fs::File>, zip::result::ZipError> {
    zip::ZipArchive::new(std::fs::File::open(path)?)
}

/// One output row before batching: the CIK, the security, the filer row.
type Out<'a> = (&'a str, &'a Security, facts::Row);

/// A listed security of a filer (`security_master`, or a predecessor filer's `cik` spell in
/// `security_spells`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Security {
    /// Composite FIGI.
    pub figi: String,
    /// Canonical ticker.
    pub ticker: String,
    /// The last filing date of the filer that is the security's (a predecessor's spell);
    /// `None` for its current filer.
    pub valid_to: Option<NaiveDate>,
}

impl Security {
    /// Whether a filing of the filer on `filed` is the security's.
    #[must_use]
    pub fn owns(&self, filed: NaiveDate) -> bool {
        self.valid_to.is_none_or(|v| filed <= v)
    }
}

/// What [`build`] produced.
#[derive(Debug)]
pub struct Built {
    /// The `fundamentals` rows, one per (security, accession).
    pub batch: arrow::array::RecordBatch,
    /// CIKs with at least one row.
    pub with_rows: usize,
    /// CIKs absent from the submissions zip.
    pub no_submissions: Vec<String>,
    /// CIKs with periodic filings since 2011-07-01 (XBRL phased in) but no row.
    pub no_rows: Vec<String>,
    /// Periodic filings without a row, summed over filers.
    pub dropped: facts::Dropped,
}

/// Errors of [`build`].
#[derive(Debug, thiserror::Error)]
pub enum BuildError {
    /// Zip I/O or format.
    #[error("zip: {0}")]
    Zip(#[from] zip::result::ZipError),
    /// A JSON entry that does not parse.
    #[error("{0}: {1}")]
    Json(String, serde_json::Error),
    /// Arrow (a bug).
    #[error("arrow: {0}")]
    Arrow(#[from] arrow::error::ArrowError),
}

fn json(
    zip: &mut zip::ZipArchive<std::fs::File>,
    name: &str,
) -> Result<Option<serde_json::Value>, BuildError> {
    entry(zip, name)?
        .map(|b| serde_json::from_slice(&b).map_err(|e| BuildError::Json(name.to_owned(), e)))
        .transpose()
}

/// Every filing of a filer: `filings.recent` of its submissions JSON plus the older pages
/// named there, read from the submissions zip.
///
/// # Errors
///
/// [`BuildError`]: a page that cannot be read or is not JSON.
pub fn all_filings(
    subs: &mut zip::ZipArchive<std::fs::File>,
    main: &serde_json::Value,
) -> Result<Vec<facts::Filing>, BuildError> {
    let mut filings = main
        .pointer("/filings/recent")
        .map(facts::filings)
        .unwrap_or_default();
    for page in facts::page_names(main) {
        if let Some(p) = json(subs, &page)? {
            filings.extend(facts::filings(&p));
        }
    }
    Ok(filings)
}

/// Every filing of one filer from the submissions zip, `None` when the zip has no such CIK.
///
/// # Errors
///
/// [`BuildError`]: an entry that cannot be read or is not JSON.
pub fn filer_filings(
    subs: &mut zip::ZipArchive<std::fs::File>,
    cik: &str,
) -> Result<Option<Vec<facts::Filing>>, BuildError> {
    match json(subs, &format!("CIK{cik}.json"))? {
        Some(main) => all_filings(subs, &main).map(Some),
        None => Ok(None),
    }
}

/// `(sic, sicDescription)` of a filer.
pub type FilerSic = (Option<String>, Option<String>);

/// J4: a filer's `(sic, sicDescription)` from the submissions zip, `None` when the zip has no
/// such CIK; a blank code is `(None, None)`.
///
/// # Errors
///
/// [`BuildError`]: an entry that cannot be read or is not JSON.
pub fn filer_sic(
    subs: &mut zip::ZipArchive<std::fs::File>,
    cik: &str,
) -> Result<Option<FilerSic>, BuildError> {
    let text = |v: &serde_json::Value, k: &str| {
        v.get(k)
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
    };
    Ok(json(subs, &format!("CIK{cik}.json"))?.map(|v| {
        let sic = text(&v, "sic");
        let desc = sic.as_ref().and_then(|_| text(&v, "sicDescription"));
        (sic, desc)
    }))
}

/// The facts of one filer from the companyfacts zip, empty when the zip has no such CIK.
///
/// # Errors
///
/// [`BuildError`]: an entry that cannot be read or is not JSON.
pub fn filer_facts(
    facts_zip: &mut zip::ZipArchive<std::fs::File>,
    cik: &str,
) -> Result<facts::Facts, BuildError> {
    Ok(json(facts_zip, &format!("CIK{cik}.json"))?
        .map(|v| facts::parse_facts(&v))
        .unwrap_or_default())
}

/// Figi -> the predecessor filers of the security (its `cik` spells in `by_cik`), as
/// `(10-digit CIK, spell end)`.
#[must_use]
pub fn spells(by_cik: &BTreeMap<String, Vec<Security>>) -> BTreeMap<&str, Vec<(&str, NaiveDate)>> {
    let mut out: BTreeMap<&str, Vec<(&str, NaiveDate)>> = BTreeMap::new();
    for (cik, secs) in by_cik {
        for s in secs {
            if let Some(to) = s.valid_to {
                out.entry(&s.figi).or_default().push((cik, to));
            }
        }
    }
    out
}

/// A security and a filer's rows for it, shared by the securities that read the same facts.
pub type SecRows<'a> = (&'a Security, Rc<Vec<facts::Row>>);

/// Each security of `secs` with the rows of filer `cik` for it (before the [`Security::owns`]
/// cut), in the order of `secs`, and the filer's dropped filings. A row's own values come from
/// `own`, the filer's facts. Its TTMs also read the facts of the security's predecessor filers
/// ([`spells`]) whose spell ends before the filer's own (all of them, for its current filer),
/// each cut at its spell's end: filed later, they describe another entity. The mirror cut keeps
/// out the filer's own facts filed by the latest of those ends: they are the pre-succession
/// registrant's (a shell, a legal acquirer), and its rows for periods ending by then read its
/// own facts alone ([`facts::rows`]). Securities with the same predecessors share one
/// computation; `load` gives a predecessor's facts.
///
/// # Errors
///
/// [`BuildError`] from `load`.
// shortcut: a successor whose statements present another accounting predecessor (AZPN, CLNY, LION) mixes bases in its first year and only negative revenue quarters are refused; upgrade with a curated spell exclusion if such a TTM matters.
pub fn filer_rows<'a>(
    spells: &BTreeMap<&str, Vec<(&str, NaiveDate)>>,
    cik: &str,
    secs: &'a [Security],
    filings: &[facts::Filing],
    own: &facts::Facts,
    today: NaiveDate,
    load: &mut dyn FnMut(&str) -> Result<facts::Facts, BuildError>,
) -> Result<(Vec<SecRows<'a>>, facts::Dropped), BuildError> {
    let mut memo: BTreeMap<Vec<(&str, NaiveDate)>, Rc<Vec<facts::Row>>> = BTreeMap::new();
    let (mut out, mut dropped) = (Vec::with_capacity(secs.len()), None);
    for s in secs {
        let mut preds: Vec<(&str, NaiveDate)> = spells
            .get(s.figi.as_str())
            .into_iter()
            .flatten()
            .filter(|&&(c, to)| c != cik && s.valid_to.is_none_or(|v| to < v))
            .copied()
            .collect();
        preds.sort_by_key(|&(c, to)| (to, c));
        if let Some(rows) = memo.get(&preds) {
            out.push((s, Rc::clone(rows)));
            continue;
        }
        let mut before = facts::Facts::new();
        for &(c, to) in &preds {
            let mut p = load(c)?;
            p.values_mut().for_each(|v| v.retain(|f| f.filed <= to));
            before = facts::union(&before, &p);
        }
        let (rows, d) = match preds.last() {
            None => facts::rows(filings, own, own, None, today),
            Some(&(_, e)) => {
                let mut after = own.clone();
                after.values_mut().for_each(|v| v.retain(|f| f.filed > e));
                facts::rows(filings, own, &facts::union(&before, &after), Some(e), today)
            }
        };
        // The same for every set: a row's existence and values come from `own` alone.
        dropped.get_or_insert(d);
        let rows = Rc::new(rows);
        memo.insert(preds, Rc::clone(&rows));
        out.push((s, rows));
    }
    Ok((out, dropped.unwrap_or_default()))
}

/// The output rows of filer `cik`: each security's rows that it owns ([`Security::owns`]), filed
/// on or after `from`.
fn owned<'a>(cik: &'a str, per_sec: &[SecRows<'a>], from: NaiveDate) -> Vec<Out<'a>> {
    per_sec
        .iter()
        .flat_map(|(s, rows)| {
            rows.iter()
                .filter(|r| r.filing_date >= from && s.owns(r.filing_date))
                .map(|r| (cik, *s, r.clone()))
        })
        .collect()
}

/// J7: the `fundamentals` rows of every CIK in `by_cik` (10-digit CIK -> its securities; a
/// predecessor filer's rows only up to its spell's end, [`Security::owns`]), from the two
/// landed zips ([`filer_rows`]). Pure in the zips, the map and `today`.
///
/// # Errors
///
/// [`BuildError`]: a zip that cannot be read, an entry that is not JSON.
pub fn build(
    subs: &mut zip::ZipArchive<std::fs::File>,
    facts_zip: &mut zip::ZipArchive<std::fs::File>,
    by_cik: &BTreeMap<String, Vec<Security>>,
    today: NaiveDate,
) -> Result<Built, BuildError> {
    let xbrl = NaiveDate::from_ymd_opt(2011, 7, 1).unwrap_or_default();
    let spells = spells(by_cik);
    let mut out: Vec<Out<'_>> = Vec::new();
    let (mut no_submissions, mut no_rows, mut with_rows) = (Vec::new(), Vec::new(), 0);
    let mut dropped = facts::Dropped::default();
    for (cik, secs) in by_cik {
        let Some(main) = json(subs, &format!("CIK{cik}.json"))? else {
            no_submissions.push(cik.clone());
            continue;
        };
        let filings = all_filings(subs, &main)?;
        let parsed = filer_facts(facts_zip, cik)?;
        let (per_sec, d) = filer_rows(&spells, cik, secs, &filings, &parsed, today, &mut |c| {
            filer_facts(facts_zip, c)
        })?;
        dropped.no_period += d.no_period;
        dropped.future += d.future;
        dropped.no_facts += d.no_facts;
        if per_sec.iter().all(|(_, rows)| rows.is_empty()) {
            if filings
                .iter()
                .any(|f| f.filing_date >= xbrl && matches!(f.form.as_str(), "10-K" | "10-Q"))
            {
                no_rows.push(cik.clone());
            }
            continue;
        }
        with_rows += 1;
        out.extend(owned(cik, &per_sec, NaiveDate::MIN));
    }
    Ok(Built {
        batch: batch(&out)?,
        with_rows,
        no_submissions,
        no_rows,
        dropped,
    })
}

/// The 12 value columns, in `SCHEMAS.md` #3 order.
const VALUES: [&str; 12] = [
    "revenues",
    "net_income",
    "total_assets",
    "total_liabilities",
    "operating_cash_flow",
    "gross_profit",
    "assets_current",
    "liabilities_current",
    "long_term_debt",
    "retained_earnings",
    "ebit",
    "shares_outstanding",
];
const TTM: [(&str, &str); 5] = [
    ("revenue_ttm", "revenues"),
    ("net_income_ttm", "net_income"),
    ("operating_cash_flow_ttm", "operating_cash_flow"),
    ("gross_profit_ttm", "gross_profit"),
    ("ebit_ttm", "ebit"),
];
const PRIOR: [&str; 6] = [
    "prior_roa",
    "prior_debt_ratio",
    "prior_current_ratio",
    "prior_gross_margin",
    "prior_asset_turnover",
    "prior_shares_outstanding",
];

fn batch(rows: &[Out<'_>]) -> Result<arrow::array::RecordBatch, arrow::error::ArrowError> {
    use std::sync::Arc;

    use arrow::array::{
        ArrayRef, Date32Array, Float64Array, Int32Array, StringArray, TimestampNanosecondArray,
    };
    use arrow::datatypes::{DataType as T, Field, Schema, TimeUnit};
    let day =
        |d: NaiveDate| i32::try_from((d - NaiveDate::default()).num_days()).unwrap_or_default();
    let s = |f: &dyn Fn(&Out<'_>) -> Option<String>| -> ArrayRef {
        Arc::new(StringArray::from(rows.iter().map(f).collect::<Vec<_>>()))
    };
    let dt = |f: &dyn Fn(&facts::Row) -> Option<NaiveDate>| -> ArrayRef {
        Arc::new(Date32Array::from(
            rows.iter().map(|r| f(&r.2).map(day)).collect::<Vec<_>>(),
        ))
    };
    let num = |f: &dyn Fn(&facts::Row) -> Option<f64>| -> ArrayRef {
        Arc::new(Float64Array::from(
            rows.iter().map(|r| f(&r.2)).collect::<Vec<_>>(),
        ))
    };
    let int = |f: &dyn Fn(&facts::Row) -> Option<i32>| -> ArrayRef {
        Arc::new(Int32Array::from(
            rows.iter().map(|r| f(&r.2)).collect::<Vec<_>>(),
        ))
    };
    let ts = T::Timestamp(TimeUnit::Nanosecond, Some("UTC".into()));
    let mut fields = vec![
        ("ticker", T::Utf8),
        ("filing_date", T::Date32),
        ("period_end", T::Date32),
        ("form_type", T::Utf8),
    ];
    let mut cols: Vec<ArrayRef> = vec![
        s(&|r| Some(r.1.ticker.clone())),
        dt(&|r| Some(r.filing_date)),
        dt(&|r| Some(r.period_end)),
        s(&|r| Some(r.2.form_type.clone())),
    ];
    for v in VALUES {
        fields.push((v, T::Float64));
        cols.push(num(&|r| r.values.get(v).copied()));
    }
    fields.extend([
        ("accession", T::Utf8),
        ("cik", T::Utf8),
        ("fiscal_year", T::Int32),
        ("fiscal_period", T::Utf8),
        ("duration_days", T::Int32),
        ("acceptance_datetime", ts.clone()),
        ("amends_accession", T::Utf8),
        ("tag_used", T::Utf8),
        ("shares_asof_date", T::Date32),
    ]);
    cols.extend([
        s(&|r| Some(r.2.accession.clone())),
        s(&|r| Some(r.0.to_owned())),
        int(&|r| r.fiscal_year),
        s(&|r| r.2.fiscal_period.clone()),
        int(&|r| r.duration_days),
        Arc::new(
            TimestampNanosecondArray::from(
                rows.iter()
                    .map(|r| r.2.acceptance.and_then(|t| t.timestamp_nanos_opt()))
                    .collect::<Vec<_>>(),
            )
            .with_timezone("UTC"),
        ),
        s(&|r| r.2.amends_accession.clone()),
        s(&|r| {
            (!r.2.tag_used.is_empty())
                .then(|| serde_json::to_string(&r.2.tag_used).unwrap_or_default())
        }),
        dt(&|r| r.shares_asof_date),
    ]);
    for (name, field) in TTM {
        fields.push((name, T::Float64));
        cols.push(num(&|r| r.ttm.get(field).copied()));
    }
    for p in PRIOR {
        fields.push((p, T::Float64));
        cols.push(num(&|r| r.prior.get(p).copied()));
    }
    fields.push(("figi", T::Utf8));
    cols.push(s(&|r| Some(r.1.figi.clone())));
    let schema = Schema::new(
        fields
            .into_iter()
            .map(|(n, t)| Field::new(n, t, true))
            .collect::<Vec<_>>(),
    );
    arrow::array::RecordBatch::try_new(Arc::new(schema), cols)
}

/// The `fundamentals` rows of one filer filed on or after `from`, each security's from
/// [`filer_rows`] (a predecessor filer's up to its spell's end, [`Security::owns`]).
///
/// # Errors
///
/// Arrow errors (a bug).
pub fn filer_batch(
    cik: &str,
    per_sec: &[SecRows<'_>],
    from: NaiveDate,
) -> Result<arrow::array::RecordBatch, arrow::error::ArrowError> {
    batch(&owned(cik, per_sec, from))
}

/// The EDGAR daily form index of `d` (every filing disseminated that day).
#[must_use]
pub fn daily_index_url(d: NaiveDate) -> String {
    format!(
        "https://www.sec.gov/Archives/edgar/daily-index/{}/QTR{}/form.{}.idx",
        d.year(),
        (d.month() - 1) / 3 + 1,
        d.format("%Y%m%d")
    )
}

/// The weekdays the daily run reads: from three days before the zips' fetch date (overlap is
/// harmless, rows are deduplicated by key) through the day before `today`, whose index is
/// published that night.
#[must_use]
pub fn daily_days(zip_date: NaiveDate, today: NaiveDate) -> Vec<NaiveDate> {
    zip_date
        .checked_sub_days(chrono::Days::new(3))
        .unwrap_or(zip_date)
        .iter_days()
        .take_while(|d| *d < today)
        .filter(|d| d.weekday().number_from_monday() <= 5)
        .collect()
}

/// The periodic forms `fundamentals` is built from.
pub const PERIODIC: [&str; 6] = ["10-K", "10-Q", "10-K/A", "10-Q/A", "10-KT", "10-KT/A"];

/// One line of a form index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexLine {
    /// Form type.
    pub form: String,
    /// Company name as the index prints it (inner spaces collapsed to one).
    pub company: String,
    /// 10-digit CIK.
    pub cik: String,
    /// Date filed.
    pub date: NaiveDate,
    /// Accession, from the file name.
    pub accession: String,
}

/// The lines of a form index body (daily or quarterly) with one of `forms`.
/// Parsed from the right of each line (file name, date, CIK): the header's column positions
/// do not match the data, and form types and company names can hold spaces. The company is what
/// is left between the form type and the CIK.
#[must_use]
pub fn index_lines(body: &[u8], forms: &[&str]) -> Vec<IndexLine> {
    String::from_utf8_lossy(body)
        .lines()
        .filter_map(|l| {
            // A form type can hold a space (`NT 10-K`): match it against the line start.
            let form = forms
                .iter()
                .find(|f| l.strip_prefix(**f).is_some_and(|r| r.starts_with("  ")))?;
            let mut t = l.strip_prefix(*form)?.split_whitespace().rev();
            let (file, date, cik) = (t.next()?, t.next()?, t.next()?);
            let n: u64 = cik.parse().ok()?;
            Some(IndexLine {
                form: (*form).to_owned(),
                company: t.rev().collect::<Vec<_>>().join(" "),
                cik: format!("{n:010}"),
                date: NaiveDate::parse_from_str(date, "%Y-%m-%d")
                    .or_else(|_| NaiveDate::parse_from_str(date, "%Y%m%d"))
                    .ok()?,
                accession: file.rsplit('/').next()?.trim_end_matches(".txt").to_owned(),
            })
        })
        .collect()
}

/// 10-digit CIKs with one of `forms` in a form index body.
#[must_use]
pub fn form_ciks(body: &[u8], forms: &[&str]) -> std::collections::BTreeSet<String> {
    index_lines(body, forms)
        .into_iter()
        .map(|l| l.cik)
        .collect()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing, reason = "test")]

    use super::*;

    fn day(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    /// A `Revenues` fact over `(start, end)`, in the accession `a-<filed>`.
    fn rev(start: &str, end: &str, val: f64, filed: &str) -> facts::Fact {
        facts::Fact {
            start: Some(day(start)),
            end: day(end),
            val,
            accn: format!("a-{filed}"),
            filed: day(filed),
            fy: None,
            fp: None,
        }
    }

    fn revenues(list: Vec<facts::Fact>) -> facts::Facts {
        facts::Facts::from([("Revenues".to_owned(), list)])
    }

    fn sec(figi: &str, valid_to: Option<&str>) -> Security {
        Security {
            figi: figi.into(),
            ticker: figi.into(),
            valid_to: valid_to.map(day),
        }
    }

    /// A 10-Q filed on `filed` for the period ending `end`, in the accession `a-<filed>`.
    fn ten_q(filed: &str, end: &str) -> facts::Filing {
        facts::Filing {
            accession: format!("a-{filed}"),
            filing_date: day(filed),
            report_date: Some(day(end)),
            form: "10-Q".into(),
            acceptance: None,
            items: Vec::new(),
        }
    }

    /// A successor's first 10-Q: Q3 2015, filed 2015-11-02 in the accession `a-2015-11-02`.
    fn q3_2015() -> Vec<facts::Filing> {
        vec![ten_q("2015-11-02", "2015-09-30")]
    }

    /// The rows of C, the current filer of F, whose predecessor P (facts `pred`) ends on `to`.
    fn successor_rows(
        to: &str,
        filings: &[facts::Filing],
        own: &facts::Facts,
        pred: &facts::Facts,
    ) -> Vec<facts::Row> {
        let by_cik = BTreeMap::from([
            ("C".to_owned(), vec![sec("F", None)]),
            ("P".to_owned(), vec![sec("F", Some(to))]),
        ]);
        let (per_sec, _) = filer_rows(
            &spells(&by_cik),
            "C",
            &by_cik["C"],
            filings,
            own,
            day("2026-01-01"),
            &mut |_| Ok(pred.clone()),
        )
        .unwrap();
        per_sec[0].1.as_ref().clone()
    }

    #[test]
    fn a_successor_fact_filed_by_the_succession_stays_out_of_the_history() {
        // ETN's shape: P reports Q2 and Q3 2015 (and nine months of 30); the shell C files its own
        // Q3 of 0 before P's spell ends on 2015-12-03, or on that day. Then C's year and Q1 2016.
        for shell in ["2015-11-14", "2015-12-03"] {
            let pred = revenues(vec![
                rev("2015-04-01", "2015-06-30", 10.0, "2015-08-01"),
                rev("2015-07-01", "2015-09-30", 10.0, "2015-10-31"),
                rev("2015-01-01", "2015-09-30", 30.0, "2015-10-31"),
            ]);
            let own = revenues(vec![
                rev("2015-07-01", "2015-09-30", 0.0, shell),
                rev("2015-01-01", "2015-12-31", 40.0, "2016-02-28"),
                rev("2016-01-01", "2016-03-31", 12.0, "2016-05-03"),
            ]);
            let r = successor_rows(
                "2015-12-03",
                &[ten_q("2016-05-03", "2016-03-31")],
                &own,
                &pred,
            );
            // 12 + (40 - 30) + 10 + 10: Q3 is P's 10, not the shell's 0 (32).
            assert_eq!(r[0].ttm.get("revenues"), Some(&42.0), "shell filed {shell}");
        }
    }

    #[test]
    fn a_successor_row_for_a_period_before_the_succession_reads_its_own_facts() {
        // MDT's shape: the shell C files its 10-Q for a quarter ending before the spell end, or on
        // it, after it. The union would give its 0 and P's three quarters (30).
        let pred = revenues(vec![
            rev("2014-10-01", "2014-12-31", 10.0, "2015-02-20"),
            rev("2015-01-01", "2015-03-31", 10.0, "2015-05-01"),
            rev("2015-04-01", "2015-06-30", 10.0, "2015-08-01"),
        ]);
        let own = revenues(vec![rev("2015-07-01", "2015-09-30", 0.0, "2015-11-02")]);
        for to in ["2015-10-15", "2015-09-30"] {
            let r = successor_rows(to, &q3_2015(), &own, &pred);
            assert_eq!(r[0].values["revenues"], 0.0);
            assert_eq!(r[0].ttm.get("revenues"), None, "spell end {to}");
        }
    }

    #[test]
    fn a_successor_revenue_ttm_refuses_a_negative_quarter_across_the_succession() {
        // CLNY's shape: C's year of 40 (another basis), filed after the spell end, less P's nine
        // months of 70 would be a Q4 2015 of -30 on the winning tag's path.
        // The same figures as net income: a negative quarter of it is real and stays (R27).
        let both = |list: Vec<facts::Fact>| {
            facts::Facts::from([
                ("Revenues".to_owned(), list.clone()),
                ("NetIncomeLoss".to_owned(), list),
            ])
        };
        let pred = both(vec![
            rev("2015-04-01", "2015-06-30", 25.0, "2015-08-01"),
            rev("2015-07-01", "2015-09-30", 25.0, "2015-11-01"),
            rev("2015-01-01", "2015-09-30", 70.0, "2015-11-01"),
        ]);
        let own = both(vec![
            rev("2015-01-01", "2015-12-31", 40.0, "2016-02-28"),
            rev("2016-01-01", "2016-03-31", 60.0, "2016-05-10"),
            rev("2016-01-01", "2016-06-30", 120.0, "2016-08-10"),
            rev("2016-01-01", "2016-09-30", 180.0, "2016-11-10"),
            rev("2016-01-01", "2016-12-31", 170.0, "2017-02-28"),
            rev("2017-01-01", "2017-03-31", 50.0, "2017-05-10"),
        ]);
        let filings = [
            ten_q("2016-05-10", "2016-03-31"),
            ten_q("2017-05-10", "2017-03-31"),
        ];
        let r = successor_rows("2015-12-20", &filings, &own, &pred);
        assert_eq!(r[0].ttm.get("revenues"), None);
        assert_eq!(r[0].ttm.get("net_income"), Some(&80.0));
        // C's year 2016 starts after the succession: its negative Q4 (170 - 180) stays (R27).
        assert_eq!(r[1].ttm.get("revenues"), Some(&160.0));
    }

    #[test]
    fn a_successor_cost_of_revenue_keeps_a_negative_quarter_across_the_succession() {
        // Only revenue quarters are refused: C's cost year of 40 less P's nine months of 70 stays
        // a Q4 of -30 in the CostOfRevenue gross profit TTM.
        let tags = |list: Vec<(&str, facts::Fact)>| {
            let mut out = facts::Facts::new();
            for (tag, f) in list {
                out.entry(tag.to_owned()).or_default().push(f);
            }
            out
        };
        let (r, c) = ("Revenues", "CostOfRevenue");
        let pred = tags(vec![
            (r, rev("2015-04-01", "2015-06-30", 25.0, "2015-08-01")),
            (c, rev("2015-04-01", "2015-06-30", 25.0, "2015-08-01")),
            (r, rev("2015-07-01", "2015-09-30", 25.0, "2015-11-01")),
            (c, rev("2015-07-01", "2015-09-30", 25.0, "2015-11-01")),
            (r, rev("2015-01-01", "2015-09-30", 70.0, "2015-11-01")),
            (c, rev("2015-01-01", "2015-09-30", 70.0, "2015-11-01")),
        ]);
        let own = tags(vec![
            (r, rev("2015-01-01", "2015-12-31", 100.0, "2016-02-28")),
            (c, rev("2015-01-01", "2015-12-31", 40.0, "2016-02-28")),
            (r, rev("2016-01-01", "2016-03-31", 60.0, "2016-05-10")),
            (c, rev("2016-01-01", "2016-03-31", 50.0, "2016-05-10")),
        ]);
        let row = &successor_rows(
            "2015-12-20",
            &[ten_q("2016-05-10", "2016-03-31")],
            &own,
            &pred,
        )[0];
        // Revenue 60 + 30 + 25 + 25, less cost 50 - 30 + 25 + 25.
        assert_eq!(row.ttm.get("revenues"), Some(&140.0));
        assert_eq!(row.ttm.get("gross_profit"), Some(&70.0));
    }

    #[test]
    fn a_predecessor_fact_filed_after_its_spell_does_not_enter() {
        // The spell ends on the predecessor's last filing, its Q2 10-Q.
        let by_cik = BTreeMap::from([
            ("C".to_owned(), vec![sec("F", None)]),
            ("P".to_owned(), vec![sec("F", Some("2015-08-01"))]),
        ]);
        let pred = revenues(vec![
            rev("2014-10-01", "2014-12-31", 10.0, "2015-02-20"),
            rev("2015-01-01", "2015-03-31", 10.0, "2015-05-01"),
            rev("2015-04-01", "2015-06-30", 10.0, "2015-08-01"),
            // After the spell's end the CIK is another entity: its 99 for Q2 must not enter.
            rev("2015-04-01", "2015-06-30", 99.0, "2015-09-01"),
        ]);
        let own = revenues(vec![rev("2015-07-01", "2015-09-30", 12.0, "2015-11-02")]);
        let (per_sec, _) = filer_rows(
            &spells(&by_cik),
            "C",
            &by_cik["C"],
            &q3_2015(),
            &own,
            day("2026-01-01"),
            &mut |c| {
                assert_eq!(c, "P");
                Ok(pred.clone())
            },
        )
        .unwrap();
        assert_eq!(per_sec[0].1[0].ttm.get("revenues"), Some(&42.0));
    }

    #[test]
    fn a_filer_rows_own_values_never_take_a_predecessor_fact() {
        // A joint filing before the spell's end: the predecessor's companyfacts holds the
        // successor's accession with another balance sheet figure.
        let by_cik = BTreeMap::from([
            ("C".to_owned(), vec![sec("F", None)]),
            ("P".to_owned(), vec![sec("F", Some("2015-12-31"))]),
        ]);
        let assets = |val| {
            facts::Facts::from([(
                "Assets".to_owned(),
                vec![facts::Fact {
                    start: None,
                    ..rev("2015-07-01", "2015-09-30", val, "2015-11-02")
                }],
            )])
        };
        let (per_sec, _) = filer_rows(
            &spells(&by_cik),
            "C",
            &by_cik["C"],
            &q3_2015(),
            &assets(100.0),
            day("2026-01-01"),
            &mut |_| Ok(assets(999.0)),
        )
        .unwrap();
        assert_eq!(per_sec[0].1[0].values["total_assets"], 100.0);
    }

    #[test]
    fn filer_rows_read_the_predecessors_that_end_before_the_filer() {
        // BLK's chain: P1 until 2006, P2 until 2024, C since. F and G read both through C; H, a
        // later security of C, has no spell.
        let by_cik = BTreeMap::from([
            (
                "C".to_owned(),
                vec![sec("F", None), sec("G", None), sec("H", None)],
            ),
            (
                "P1".to_owned(),
                vec![sec("F", Some("2006-10-04")), sec("G", Some("2006-10-04"))],
            ),
            (
                "P2".to_owned(),
                vec![sec("F", Some("2024-09-30")), sec("G", Some("2024-09-30"))],
            ),
        ]);
        let spells = spells(&by_cik);
        let loads = |cik: &str| {
            let mut calls = Vec::new();
            let (per_sec, _) = filer_rows(
                &spells,
                cik,
                &by_cik[cik],
                &q3_2015(),
                &facts::Facts::new(),
                day("2026-01-01"),
                &mut |c| {
                    calls.push(c.to_owned());
                    Ok(facts::Facts::new())
                },
            )
            .unwrap();
            (
                calls,
                per_sec.into_iter().map(|(_, r)| r).collect::<Vec<_>>(),
            )
        };
        let (calls, rows) = loads("C");
        // One computation for F and G (each predecessor loaded once), one for H.
        assert_eq!(calls, ["P1", "P2"]);
        assert!(Rc::ptr_eq(&rows[0], &rows[1]) && !Rc::ptr_eq(&rows[0], &rows[2]));
        assert_eq!(loads("P2").0, ["P1"]);
        assert!(loads("P1").0.is_empty());
    }

    #[test]
    fn review_two_predecessors_both_feed_the_ttm() {
        // P1 reports Q4 2014 and Q1 2015, P2 (its successor, then C's predecessor) Q2 2015.
        let by_cik = BTreeMap::from([
            ("C".to_owned(), vec![sec("F", None)]),
            ("P1".to_owned(), vec![sec("F", Some("2015-05-01"))]),
            ("P2".to_owned(), vec![sec("F", Some("2015-08-01"))]),
        ]);
        let own = revenues(vec![rev("2015-07-01", "2015-09-30", 12.0, "2015-11-02")]);
        let (per_sec, _) = filer_rows(
            &spells(&by_cik),
            "C",
            &by_cik["C"],
            &q3_2015(),
            &own,
            day("2026-01-01"),
            &mut |c| {
                Ok(match c {
                    "P1" => revenues(vec![
                        rev("2014-10-01", "2014-12-31", 10.0, "2015-02-20"),
                        rev("2015-01-01", "2015-03-31", 10.0, "2015-05-01"),
                    ]),
                    _ => revenues(vec![rev("2015-04-01", "2015-06-30", 10.0, "2015-08-01")]),
                })
            },
        )
        .unwrap();
        assert_eq!(per_sec[0].1[0].ttm.get("revenues"), Some(&42.0));
    }

    #[test]
    fn a_successor_history_is_cut_at_its_latest_predecessors_end() {
        // P1 until 2015-05-01, P2 until 2015-08-01. C's own Q1 of 0, filed between the two ends,
        // is the pre-succession registrant's: cut at P1's end, it would replace P1's 10 (32).
        let by_cik = BTreeMap::from([
            ("C".to_owned(), vec![sec("F", None)]),
            ("P1".to_owned(), vec![sec("F", Some("2015-05-01"))]),
            ("P2".to_owned(), vec![sec("F", Some("2015-08-01"))]),
        ]);
        let own = revenues(vec![
            rev("2015-01-01", "2015-03-31", 0.0, "2015-06-01"),
            rev("2015-07-01", "2015-09-30", 12.0, "2015-11-02"),
        ]);
        let (per_sec, _) = filer_rows(
            &spells(&by_cik),
            "C",
            &by_cik["C"],
            &q3_2015(),
            &own,
            day("2026-01-01"),
            &mut |c| {
                Ok(match c {
                    "P1" => revenues(vec![
                        rev("2014-10-01", "2014-12-31", 10.0, "2015-02-20"),
                        rev("2015-01-01", "2015-03-31", 10.0, "2015-05-01"),
                    ]),
                    _ => revenues(vec![rev("2015-04-01", "2015-06-30", 10.0, "2015-08-01")]),
                })
            },
        )
        .unwrap();
        assert_eq!(per_sec[0].1[0].ttm.get("revenues"), Some(&42.0));
    }

    #[test]
    fn a_filer_without_predecessors_rows_are_unchanged() {
        let by_cik = BTreeMap::from([("C".to_owned(), vec![sec("F", None)])]);
        let own = revenues(vec![
            rev("2014-10-01", "2014-12-31", 10.0, "2015-02-20"),
            rev("2015-01-01", "2015-03-31", 10.0, "2015-05-01"),
            rev("2015-04-01", "2015-06-30", 10.0, "2015-08-01"),
            rev("2015-07-01", "2015-09-30", 12.0, "2015-11-02"),
        ]);
        let today = day("2026-01-01");
        let mut calls: Vec<String> = Vec::new();
        let (per_sec, d) = filer_rows(
            &spells(&by_cik),
            "C",
            &by_cik["C"],
            &q3_2015(),
            &own,
            today,
            &mut |c| {
                calls.push(c.to_owned());
                Ok(facts::Facts::new())
            },
        )
        .unwrap();
        assert!(calls.is_empty(), "no predecessor to load: {calls:?}");
        assert_eq!(
            (per_sec[0].1.as_ref(), d),
            (
                &facts::rows(&q3_2015(), &own, &own, None, today).0,
                facts::Dropped::default()
            )
        );
        assert_eq!(per_sec[0].1[0].ttm.get("revenues"), Some(&42.0));
    }

    #[test]
    fn a_predecessor_owns_its_filings_to_the_end_of_its_spell() {
        let d = |s: &str| NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap();
        let old = Security {
            figi: "BBG023CY9MM1".into(),
            ticker: "XOM".into(),
            valid_to: Some(d("2026-06-30")),
        };
        assert!(old.owns(d("2026-06-30")) && !old.owns(d("2026-07-02")));
        assert!(
            Security {
                valid_to: None,
                ..old
            }
            .owns(d("2030-01-02"))
        );
    }

    #[test]
    fn quarters_stop_before_the_current_one() {
        let d = NaiveDate::from_ymd_opt(2026, 10, 11).unwrap();
        let q = quarters((2025, 3), d);
        assert_eq!(
            q,
            vec![(2025, 3), (2025, 4), (2026, 1), (2026, 2), (2026, 3)]
        );
        assert!(quarters((2026, 4), d).is_empty());
    }

    #[test]
    fn daily_days_skip_weekends_and_today() {
        let d = |s: &str| NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap();
        // Zips fetched Sunday 2026-10-11, run Monday: Thursday and Friday.
        assert_eq!(
            daily_days(d("2026-10-11"), d("2026-10-12")),
            vec![d("2026-10-08"), d("2026-10-09")]
        );
        assert_eq!(
            daily_index_url(d("2026-10-09")),
            "https://www.sec.gov/Archives/edgar/daily-index/2026/QTR4/form.20261009.idx"
        );
    }

    #[test]
    fn index_lines_carry_the_company_name() {
        let body = b"25-NSE           Fortune  Brands, Inc.                                         1234567     2010-03-01  edgar/data/1234567/0001-10-000001.txt\n25               ALTIGEN COMMUNICATIONS INC                                    1003607     2010-03-15  edgar/data/1003607/0001144204-10-013326.txt         \n10-K             10 AND 25 INC                                                 42          20100301    edgar/data/42/x.txt\n";
        let l = index_lines(body, &["10-K", "25", "25-NSE"]);
        let got: Vec<_> = l
            .iter()
            .map(|l| (l.form.as_str(), l.company.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                ("25-NSE", "Fortune Brands, Inc."),
                ("25", "ALTIGEN COMMUNICATIONS INC"),
                ("10-K", "10 AND 25 INC"),
            ]
        );
    }

    #[test]
    fn form_ciks_read_from_the_right() {
        let body = b"Form Type   Company Name   CIK   Date Filed  File Name\n-----\n10-Q             10x Genomics, Inc.                                            1770787     2026-08-07  edgar/data/1770787/0001628280-26-054400.txt\n10-K/A           A  B  C                                                       320193      20261009    edgar/data/320193/0000320193-26-000001.txt\nSC 13G           10-K Holdings                                                 111         2026-08-07  edgar/data/111/x.txt\n8-K              Other                                                         222         2026-08-07  edgar/data/222/y.txt\nNT 10-K          Late Co                                                       333         2026-08-07  edgar/data/333/z.txt\n";
        let got: Vec<String> = form_ciks(body, &PERIODIC).into_iter().collect();
        assert_eq!(got, vec!["0000320193".to_owned(), "0001770787".to_owned()]);
        let got: Vec<String> = form_ciks(body, &events::FORMS).into_iter().collect();
        assert_eq!(got, vec!["0000000222".to_owned(), "0000000333".to_owned()]);
        let l = index_lines(body, &PERIODIC);
        assert_eq!(
            (l[1].accession.as_str(), l[1].date),
            (
                "0000320193-26-000001",
                NaiveDate::from_ymd_opt(2026, 10, 9).unwrap()
            )
        );
    }
}
