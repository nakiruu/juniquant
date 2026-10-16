//! J7: `fundamentals` rows of one filer from its `submissions` JSON (with the page files) and
//! its `companyfacts` JSON (`SOURCES.md` "Building `fundamentals` from `companyfacts`").
//! `period_end` arithmetic happens here and only here (`POINT-IN-TIME.md` "period_end
//! exception"): pairing fiscal periods, deriving discrete quarters, TTM and prior-period values.

use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, NaiveDate, Utc};
use serde_json::Value;

/// Bumped when the parser's output changes.
pub const PARSE_VERSION: &str = "5";

/// One filing from `submissions`.
#[derive(Debug, Clone, PartialEq)]
pub struct Filing {
    /// `accessionNumber`.
    pub accession: String,
    /// `filingDate`: the point-in-time stamp.
    pub filing_date: NaiveDate,
    /// `reportDate`: the period end (metadata).
    pub report_date: Option<NaiveDate>,
    /// `form`.
    pub form: String,
    /// `acceptanceDateTime`.
    pub acceptance: Option<DateTime<Utc>>,
    /// `items`: the 8-K item numbers (`2.02`), empty for other forms.
    pub items: Vec<String>,
}

fn date(v: Option<&Value>) -> Option<NaiveDate> {
    v.and_then(Value::as_str)
        .and_then(|s| NaiveDate::parse_from_str(s.get(..10)?, "%Y-%m-%d").ok())
}

/// The filings of one columnar block (`filings.recent` or a page file).
#[must_use]
pub fn filings(cols: &Value) -> Vec<Filing> {
    let col = |k: &str| cols.get(k).and_then(Value::as_array);
    let (Some(acc), Some(fd), Some(form)) =
        (col("accessionNumber"), col("filingDate"), col("form"))
    else {
        return Vec::new();
    };
    let (rd, at, items) = (col("reportDate"), col("acceptanceDateTime"), col("items"));
    acc.iter()
        .enumerate()
        .filter_map(|(i, a)| {
            Some(Filing {
                accession: a.as_str()?.to_owned(),
                filing_date: date(fd.get(i))?,
                report_date: date(rd.and_then(|r| r.get(i))),
                form: form.get(i)?.as_str()?.to_owned(),
                acceptance: at
                    .and_then(|r| r.get(i))
                    .and_then(Value::as_str)
                    .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                    .map(|t| t.with_timezone(&Utc)),
                items: items
                    .and_then(|r| r.get(i))
                    .and_then(Value::as_str)
                    .map(|s| {
                        s.split(',')
                            .map(str::trim)
                            .filter(|x| !x.is_empty())
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default(),
            })
        })
        .collect()
}

/// Names of the older-filings page files of a submissions JSON (`filings.files[].name`).
#[must_use]
pub fn page_names(main: &Value) -> Vec<String> {
    main.pointer("/filings/files")
        .and_then(Value::as_array)
        .map(|fs| {
            fs.iter()
                .filter_map(|f| f.get("name").and_then(Value::as_str).map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// One XBRL fact.
#[derive(Debug, Clone, PartialEq)]
pub struct Fact {
    /// Period start (flows only).
    pub start: Option<NaiveDate>,
    /// Period end, or the instant.
    pub end: NaiveDate,
    /// Value.
    pub val: f64,
    /// Accession that reported it.
    pub accn: String,
    /// Filing date of that accession.
    pub filed: NaiveDate,
    /// `fy` of the filing (not of the fact).
    pub fy: Option<i32>,
    /// `fp` of the filing.
    pub fp: Option<String>,
}

/// Flow fields and their candidate tags, first non-null wins, but for revenues the first nonzero
/// (`SOURCES.md` tag table).
const FLOWS: &[(&str, &[&str])] = &[
    (
        "revenues",
        &[
            "Revenues",
            "RevenueFromContractWithCustomerExcludingAssessedTax",
            "SalesRevenueNet",
            "RevenueFromContractWithCustomerIncludingAssessedTax",
            "SalesRevenueGoodsNet",
            "SalesRevenueServicesNet",
        ],
    ),
    ("net_income", &["NetIncomeLoss", "ProfitLoss"]),
    (
        "operating_cash_flow",
        &["NetCashProvidedByUsedInOperatingActivities"],
    ),
    ("gross_profit", &["GrossProfit"]),
    ("ebit", &["OperatingIncomeLoss"]),
];

/// Instant fields and their candidate tags.
const INSTANTS: &[(&str, &[&str])] = &[
    ("total_assets", &["Assets"]),
    ("total_liabilities", &["Liabilities"]),
    ("assets_current", &["AssetsCurrent"]),
    ("liabilities_current", &["LiabilitiesCurrent"]),
    (
        "long_term_debt",
        &["LongTermDebtNoncurrent", "LongTermDebt"],
    ),
    ("retained_earnings", &["RetainedEarningsAccumulatedDeficit"]),
];

const COVER_SHARES: &str = "dei:EntityCommonStockSharesOutstanding";
const BALANCE_SHARES: &str = "CommonStockSharesOutstanding";
/// All classes together, the fallback for a multi-class filer (D4).
const WEIGHTED_SHARES: &str = "WeightedAverageNumberOfSharesOutstandingBasic";
/// Inputs of the two recorded fallbacks.
const EXTRA: &[&str] = &[
    "CostOfRevenue",
    "LiabilitiesAndStockholdersEquity",
    "StockholdersEquity",
];

/// The facts of one filer for the tags above, keyed `us-gaap` tag name or `dei:<tag>`.
pub type Facts = HashMap<String, Vec<Fact>>;

/// Parses a `companyfacts` JSON, keeping only the tags this builder reads.
#[must_use]
pub fn parse_facts(body: &Value) -> Facts {
    let wanted = |tag: &str| {
        FLOWS
            .iter()
            .chain(INSTANTS)
            .any(|(_, ts)| ts.contains(&tag))
            || tag == BALANCE_SHARES
            || tag == WEIGHTED_SHARES
            || EXTRA.contains(&tag)
    };
    let mut out = Facts::new();
    for (tax, prefix) in [("us-gaap", ""), ("dei", "dei:")] {
        let Some(tags) = body
            .pointer(&format!("/facts/{tax}"))
            .and_then(Value::as_object)
        else {
            continue;
        };
        for (tag, t) in tags {
            let key = format!("{prefix}{tag}");
            if !((wanted(tag) && prefix.is_empty()) || key == COVER_SHARES) {
                continue;
            }
            let unit = if key == COVER_SHARES || tag == BALANCE_SHARES || tag == WEIGHTED_SHARES {
                "shares"
            } else {
                "USD"
            };
            let Some(list) = t
                .pointer(&format!("/units/{unit}"))
                .and_then(Value::as_array)
            else {
                continue;
            };
            let mut v: Vec<(Fact, bool)> = list
                .iter()
                .filter_map(|f| {
                    let form = f.get("form").and_then(Value::as_str).unwrap_or_default();
                    // A proxy's pay-versus-performance table restates a year, often in thousands
                    // (MDT's DEF 14A of 2026-08-17: 4,801 for 4,801M).
                    if form.contains("14A") || form.contains("14C") {
                        return None;
                    }
                    let fact = Fact {
                        start: date(f.get("start")),
                        end: date(f.get("end"))?,
                        val: f.get("val")?.as_f64()?,
                        accn: f.get("accn")?.as_str()?.to_owned(),
                        filed: date(f.get("filed"))?,
                        fy: f
                            .get("fy")
                            .and_then(Value::as_i64)
                            .and_then(|y| i32::try_from(y).ok()),
                        fp: f.get("fp").and_then(Value::as_str).map(str::to_owned),
                    };
                    Some((fact, form_type(form).is_some()))
                })
                .collect();
            // On one filing day a periodic report's figure comes last, so a view takes it over
            // an 8-K's or a 6-K's filed that day (PNFP 2026-03-02).
            // shortcut: a de-SPAC files the shell's last 10-Q and the operating company's Super
            // 8-K/A on one day; the shell's figure then wins (own OCF wrong on SOUN 2022-08-15,
            // IMXI 2018-11-13, STEM 2021-08-11, 0 eligible days); upgrade with a shell exception
            // if such rows matter.
            v.sort_by_key(|(f, periodic)| (f.filed, *periodic));
            out.insert(key, v.into_iter().map(|(f, _)| f).collect());
        }
    }
    out
}

/// For each tag, the facts of `a` and `b` merged and sorted by `filed`; on one day `b`'s come
/// last, so a view as of that day takes `b`'s figure.
#[must_use]
pub fn union(a: &Facts, b: &Facts) -> Facts {
    let mut out = a.clone();
    for (tag, v) in b {
        out.entry(tag.clone())
            .or_default()
            .extend(v.iter().cloned());
    }
    out.values_mut().for_each(|v| v.sort_by_key(|f| f.filed));
    out
}

/// One `fundamentals` row of a filer, before the security columns are attached.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Row {
    /// Accession.
    pub accession: String,
    /// Point-in-time stamp.
    pub filing_date: NaiveDate,
    /// Period end (metadata).
    pub period_end: NaiveDate,
    /// `10-K`, `10-Q`, `10-K/A`, `10-Q/A`.
    pub form_type: String,
    /// Field name -> value (the 12 value columns).
    pub values: BTreeMap<&'static str, f64>,
    /// Field name -> trailing-twelve-month value (the 5 flow fields).
    pub ttm: BTreeMap<&'static str, f64>,
    /// `fy`, checked against the period.
    pub fiscal_year: Option<i32>,
    /// `fp`, checked against the form.
    pub fiscal_period: Option<String>,
    /// Length of the primary flow period.
    pub duration_days: Option<i32>,
    /// Acceptance timestamp.
    pub acceptance: Option<DateTime<Utc>>,
    /// The original filing an `/A` amends.
    pub amends_accession: Option<String>,
    /// Field -> winning tag.
    pub tag_used: BTreeMap<&'static str, String>,
    /// The date the share count is stated for.
    pub shares_asof_date: Option<NaiveDate>,
    /// The prior-period columns, by name.
    pub prior: BTreeMap<&'static str, f64>,
}

/// Why a periodic filing produced no row.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Dropped {
    /// No `reportDate`.
    pub no_period: usize,
    /// Filed after the run date.
    pub future: usize,
    /// No fact of any field for the accession (pre-XBRL, or an untagged filing).
    pub no_facts: usize,
}

/// `10-KT` is treated as `10-K` (`SCHEMAS.md` #3).
fn form_type(form: &str) -> Option<&'static str> {
    match form {
        "10-K" | "10-KT" => Some("10-K"),
        "10-Q" => Some("10-Q"),
        "10-K/A" | "10-KT/A" => Some("10-K/A"),
        "10-Q/A" => Some("10-Q/A"),
        _ => None,
    }
}

fn days(a: NaiveDate, b: NaiveDate) -> i64 {
    (a - b).num_days()
}

/// Cumulative values of one tag as known at `asof`: `(start, end) -> val` from the latest
/// fact with `filed <= asof` (facts are sorted by `filed`).
fn view(facts: &[Fact], asof: NaiveDate) -> BTreeMap<(NaiveDate, NaiveDate), f64> {
    facts
        .iter()
        .take_while(|f| f.filed <= asof)
        .filter_map(|f| Some(((f.start?, f.end), f.val)))
        .collect()
}

/// The discrete quarter ending at `e`: reported directly (80-100 days), or a cumulative value
/// minus the previous cumulative with the same start (YTD2 - Q1, YTD3 - YTD2, FY - YTD3), else
/// reported directly over 101-120 days. A 16-week quarter (12-12-12-16-week calendars: KR, COST)
/// comes last, so a 113-day acquisition stub never beats a derived Q4 (SPWH's FY2019).
fn quarter(v: &BTreeMap<(NaiveDate, NaiveDate), f64>, e: NaiveDate) -> Option<(f64, i64)> {
    let ending = || v.iter().filter(move |((_, en), _)| *en == e);
    let direct = |d: std::ops::RangeInclusive<i64>| {
        ending()
            .find(|((s, _), _)| d.contains(&days(e, *s)))
            .map(|((s, _), x)| (*x, days(e, *s)))
    };
    direct(80..=100)
        .or_else(|| {
            ending()
                .filter(|((s, _), _)| days(e, *s) > 100)
                .find_map(|((s, _), x)| shorter(v, *s, e).map(|(e2, y)| (x - y, days(e, e2))))
        })
        .or_else(|| direct(101..=120))
}

/// The cumulative value [`quarter`] subtracts from the one over `(s, e)`: the first with the same
/// start that ends 70-110 days earlier, else 111-120 days earlier (a 16-week quarter), as
/// `(end, value)`.
fn shorter(
    v: &BTreeMap<(NaiveDate, NaiveDate), f64>,
    s: NaiveDate,
    e: NaiveDate,
) -> Option<(NaiveDate, f64)> {
    let find = |d: std::ops::RangeInclusive<i64>| {
        v.iter()
            .find(|((s2, e2), _)| *s2 == s && d.contains(&days(e, *e2)))
            .map(|((_, e2), y)| (*e2, *y))
    };
    find(70..=110).or_else(|| find(111..=120))
}

/// Drops each cumulative revenue value that starts on or before `through` and is below the
/// shorter one [`quarter`] would subtract from it: that quarter would be negative, which revenue
/// is not (a component's year less the total's nine months, a shell's zero year less its
/// successor's, a recast year less the original nine months, a successor's year less its
/// predecessor's nine months in another basis). The quarter, the next one derived from the
/// dropped value, and a TTM through either, are then missing.
fn drop_negative_quarters(v: &mut BTreeMap<(NaiveDate, NaiveDate), f64>, through: NaiveDate) {
    let bad: Vec<_> = v
        .iter()
        .filter(|&(&(s, e), x)| {
            s <= through && days(e, s) > 100 && shorter(v, s, e).is_some_and(|(_, y)| *x < y)
        })
        .map(|(k, _)| *k)
        .collect();
    for k in bad {
        v.remove(&k);
    }
}

/// The periods of one field as known at `asof`, each from the first of `tags` that has a nonzero
/// value for it, else a zero (a stray 0 under a higher tag must not hide another tag's figure:
/// ALK's FY2017 10-K has `Revenues` 0 next to `SalesRevenueNet` 7,933M). A filer that switched
/// tags (ASC 606) holds its quarters under both; the tags are never added.
///
/// shortcut: a derived quarter can take its two cumulative values from two tags, which can differ
/// in basis, concept or entity; for revenue a negative quarter's cumulative value is dropped
/// ([`drop_negative_quarters`]), and with it the next quarter derived from it; any other positive
/// one is kept and carries the difference (a recast year less the original nine months). Upgrade
/// by deriving each quarter inside one tag if stitched TTMs must be exact; a 10-K tagged
/// `Revenues` over 10-Qs tagged otherwise then loses its Q4.
fn merged_view(
    facts: &Facts,
    tags: &[&str],
    asof: NaiveDate,
) -> BTreeMap<(NaiveDate, NaiveDate), f64> {
    let mut out = BTreeMap::new();
    for (period, x) in tags
        .iter()
        .filter_map(|t| facts.get(*t))
        .flat_map(|v| view(v, asof))
    {
        let slot = out.entry(period).or_insert(x);
        if *slot == 0.0 {
            *slot = x;
        }
    }
    out
}

/// Sum of the four consecutive discrete quarters ending at `pe` (ends 71-121 days apart, the
/// nearest to 91: three months give or take 20 days, or a 16-week quarter), from the values in
/// `v`.
fn ttm_of(v: &BTreeMap<(NaiveDate, NaiveDate), f64>, pe: NaiveDate) -> Option<f64> {
    let mut ends: Vec<NaiveDate> = v.keys().map(|(_, e)| *e).collect();
    ends.dedup();
    let (mut e, mut sum) = (pe, 0.0);
    for i in 0..4 {
        if i > 0 {
            e = *ends
                .iter()
                .filter(|x| (71..=121).contains(&days(e, **x)))
                .min_by_key(|x| (days(e, **x) - 91).abs())?;
        }
        sum += quarter(v, e)?.0;
    }
    Some(sum)
}

/// The primary flow value of a filing: the fiscal year for a 10-K (350-380 days), the discrete
/// quarter for a 10-Q, from the accession's own facts (a derived quarter subtracts the prior
/// cumulative value known at the filing date), in [`quarter`]'s order. Returns
/// `(value, duration_days)`.
fn primary_flow(facts: &[Fact], f: &Filing, pe: NaiveDate, annual: bool) -> Option<(f64, i64)> {
    let own: BTreeMap<(NaiveDate, NaiveDate), f64> = facts
        .iter()
        .filter(|x| x.accn == f.accession && x.end == pe)
        .filter_map(|x| Some(((x.start?, x.end), x.val)))
        .collect();
    let direct = |d: std::ops::RangeInclusive<i64>| {
        own.iter()
            .find(|((s, _), _)| d.contains(&days(pe, *s)))
            .map(|((s, _), x)| (*x, days(pe, *s)))
    };
    if annual {
        return direct(350..=380);
    }
    direct(80..=100)
        .or_else(|| {
            let known = view(facts, f.filing_date);
            own.iter()
                .filter(|((s, _), _)| days(pe, *s) > 100)
                .find_map(|((s, _), x)| {
                    shorter(&known, *s, pe).map(|(e2, y)| (x - y, days(pe, e2)))
                })
        })
        .or_else(|| direct(101..=120))
}

fn instant(facts: &Facts, tag: &str, f: &Filing, pe: NaiveDate) -> Option<f64> {
    facts
        .get(tag)?
        .iter()
        .find(|x| x.accn == f.accession && x.end == pe && x.start.is_none())
        .map(|x| x.val)
}

fn ratio(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    match (a, b) {
        (Some(a), Some(b)) if b != 0.0 => Some(a / b),
        _ => None,
    }
}

/// The `fundamentals` rows of one filer, one per periodic filing with at least one fact,
/// filed on or before `today`, ordered by filing date. A row's own values come from `facts`, the
/// filer's own; its TTMs read `history` (`facts`, or their [`union`] with a predecessor filer's).
/// `succession` is the latest spell end of the filer's predecessors. A row whose period ends by
/// then is the pre-succession registrant's (a shell, a legal acquirer): its TTMs read `facts`.
/// A later row's revenue TTM refuses a negative quarter derived from a cumulative value that
/// starts by then: its two figures can come from two filers in two bases (CLNY's FY2016).
#[must_use]
pub fn rows(
    filings: &[Filing],
    facts: &Facts,
    history: &Facts,
    succession: Option<NaiveDate>,
    today: NaiveDate,
) -> (Vec<Row>, Dropped) {
    let mut dropped = Dropped::default();
    let mut fs: Vec<&Filing> = filings
        .iter()
        .filter(|f| form_type(&f.form).is_some())
        .collect();
    fs.sort_by(|a, b| (a.filing_date, &a.accession).cmp(&(b.filing_date, &b.accession)));
    let mut out: Vec<Row> = Vec::new();
    for f in fs {
        let Some(form) = form_type(&f.form) else {
            continue;
        };
        if f.filing_date > today {
            dropped.future += 1;
            continue;
        }
        let Some(pe) = f.report_date else {
            dropped.no_period += 1;
            continue;
        };
        let annual = form.starts_with("10-K");
        let (history, through) = match succession {
            Some(e) if pe <= e => (facts, None),
            s => (history, s),
        };
        let mut r = Row {
            accession: f.accession.clone(),
            filing_date: f.filing_date,
            period_end: pe,
            form_type: form.to_owned(),
            acceptance: f.acceptance,
            ..Row::default()
        };
        for (field, tags) in INSTANTS {
            if let Some((t, v)) = tags
                .iter()
                .find_map(|t| instant(facts, t, f, pe).map(|v| (*t, v)))
            {
                r.values.insert(field, v);
                r.tag_used.insert(field, t.to_owned());
            }
        }
        if !r.values.contains_key("total_liabilities")
            && let (Some(a), Some(b)) = (
                instant(facts, "LiabilitiesAndStockholdersEquity", f, pe),
                instant(facts, "StockholdersEquity", f, pe),
            )
        {
            r.values.insert("total_liabilities", a - b);
            r.tag_used.insert(
                "total_liabilities",
                "LiabilitiesAndStockholdersEquity-StockholdersEquity".into(),
            );
        }
        let flow = |tag: &str, revenue: bool| {
            let v = facts.get(tag)?;
            let (x, d) = primary_flow(v, f, pe, annual)?;
            let t = if annual {
                Some(x)
            } else {
                history.get(tag).and_then(|h| {
                    let mut v = view(h, f.filing_date);
                    if let Some(e) = through.filter(|_| revenue) {
                        drop_negative_quarters(&mut v, e);
                    }
                    ttm_of(&v, pe)
                })
            };
            Some((x, d, t))
        };
        for (field, tags) in FLOWS {
            let revenue = *field == "revenues";
            let first = |nonzero: bool| {
                tags.iter().find_map(|t| {
                    flow(t, revenue)
                        .filter(|v| !nonzero || v.0 != 0.0)
                        .map(|v| (*t, v))
                })
            };
            // A stray revenue 0 under a higher tag must not win the row (FLS, ALK); a net income
            // of 0 is real, so the other fields keep the first tag with a value.
            let winner = if revenue {
                first(true).or_else(|| first(false))
            } else {
                first(false)
            };
            if let Some((t, (x, d, tt))) = winner {
                // The winning tag alone may lack four quarters (a tag switch): then take them from
                // the field's tags, one tag per period, and no revenue quarter below zero.
                let tt = tt.or_else(|| {
                    let mut v = merged_view(history, tags, f.filing_date);
                    if revenue {
                        drop_negative_quarters(&mut v, NaiveDate::MAX);
                    }
                    ttm_of(&v, pe)
                });
                r.values.insert(field, x);
                r.tag_used.insert(field, t.to_owned());
                if let Some(tt) = tt {
                    r.ttm.insert(field, tt);
                }
                // The net income period, else the first flow found.
                if *field == "net_income" || r.duration_days.is_none() {
                    r.duration_days = i32::try_from(d).ok();
                }
            }
        }
        if !r.values.contains_key("gross_profit")
            && let (Some(rev), Some((c, _, ct))) = (
                r.values.get("revenues").copied(),
                flow("CostOfRevenue", false),
            )
        {
            r.values.insert("gross_profit", rev - c);
            r.tag_used.insert(
                "gross_profit",
                format!(
                    "{}-CostOfRevenue",
                    r.tag_used.get("revenues").map_or("", String::as_str)
                ),
            );
            if let (Some(rt), Some(ct)) = (r.ttm.get("revenues").copied(), ct) {
                r.ttm.insert("gross_profit", rt - ct);
            }
        }
        shares(facts, f, pe, &mut r);
        if r.values.is_empty() {
            dropped.no_facts += 1;
            continue;
        }
        // fy/fp describe the filing; any fact of this accession carries them.
        let tagged = facts.values().flatten().find(|x| x.accn == f.accession);
        r.fiscal_year = tagged
            .and_then(|x| x.fy)
            .filter(|y| (i64::from(*y) - i64::from(chrono::Datelike::year(&pe))).abs() <= 1);
        r.fiscal_period = tagged.and_then(|x| x.fp.clone()).filter(|p| {
            if annual {
                p == "FY"
            } else {
                matches!(p.as_str(), "Q1" | "Q2" | "Q3")
            }
        });
        if form.ends_with("/A") {
            let base = form.trim_end_matches("/A");
            r.amends_accession = out
                .iter()
                .rev()
                .find(|o| o.form_type == base && o.period_end == pe)
                .map(|o| o.accession.clone());
        }
        prior(&out, &mut r);
        out.push(r);
    }
    (out, dropped)
}

/// The filing's share count (`SOURCES.md` step 7): the cover-page shares of this accession
/// (several values on the latest cover date are summed: one per class), else the balance-sheet
/// count at the period end, else the basic weighted-average shares of the filing's shortest
/// period ending at the period end. A count of zero or less is no count. A cover or balance
/// count under half the weighted average is one class of several (`companyfacts` leaves out the
/// classes a filer tags by class: DDOG, SPG, META), so the weighted average replaces it. The
/// cover count is stated as of its cover date; the other two as of the filing date, because
/// statements give a split before their issue retroactive effect.
fn shares(facts: &Facts, f: &Filing, pe: NaiveDate, r: &mut Row) {
    let cover: Vec<&Fact> = facts
        .get(COVER_SHARES)
        .map(|v| {
            v.iter()
                .filter(|x| x.accn == f.accession && x.end <= f.filing_date && x.val > 0.0)
                .collect()
        })
        .unwrap_or_default();
    let cover = cover.iter().map(|x| x.end).max().map(|asof| {
        let sum: f64 = cover.iter().filter(|x| x.end == asof).map(|x| x.val).sum();
        (sum, asof, COVER_SHARES)
    });
    let balance = instant(facts, BALANCE_SHARES, f, pe)
        .filter(|v| *v > 0.0)
        .map(|v| (v, f.filing_date, BALANCE_SHARES));
    let weighted = facts
        .get(WEIGHTED_SHARES)
        .into_iter()
        .flatten()
        .filter(|x| x.accn == f.accession && x.end == pe && x.val > 0.0)
        .filter_map(|x| Some((days(pe, x.start?), x.val)))
        .filter(|(d, _)| *d >= 80)
        .min_by_key(|(d, _)| *d)
        .map(|(_, v)| (v, f.filing_date, WEIGHTED_SHARES));
    let best = match (cover.or(balance), weighted) {
        (Some(p), Some(w)) if p.0 < 0.5 * w.0 => Some(w),
        (p, w) => p.or(w),
    };
    if let Some((v, asof, tag)) = best {
        r.values.insert("shares_outstanding", v);
        r.tag_used.insert("shares_outstanding", tag.into());
        r.shares_asof_date = Some(asof);
    }
}

/// The prior-period columns from the same fiscal period one year earlier: the latest earlier
/// row (by filing date) of the same annual/quarterly kind whose period ends 345-385 days
/// before this one, with the same `fiscal_period` when both are known.
fn prior(earlier: &[Row], r: &mut Row) {
    let annual = r.form_type.starts_with("10-K");
    let Some(p) = earlier.iter().rev().find(|o| {
        o.form_type.starts_with("10-K") == annual
            && (345..=385).contains(&days(r.period_end, o.period_end))
            && (o.fiscal_period.is_none()
                || r.fiscal_period.is_none()
                || o.fiscal_period == r.fiscal_period)
    }) else {
        return;
    };
    let v = |k: &str| p.values.get(k).copied();
    let t = |k: &str| p.ttm.get(k).copied();
    for (name, x) in [
        ("prior_roa", ratio(t("net_income"), v("total_assets"))),
        (
            "prior_debt_ratio",
            ratio(v("long_term_debt"), v("total_assets")),
        ),
        (
            "prior_current_ratio",
            ratio(v("assets_current"), v("liabilities_current")),
        ),
        (
            "prior_gross_margin",
            ratio(t("gross_profit"), t("revenues")),
        ),
        (
            "prior_asset_turnover",
            ratio(t("revenues"), v("total_assets")),
        ),
        ("prior_shares_outstanding", v("shares_outstanding")),
    ] {
        if let Some(x) = x {
            r.prior.insert(name, x);
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing, reason = "test")]

    use super::*;
    use serde_json::json;

    fn d(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    /// A calendar-year filer: 10-K FY2023, then 10-Qs for 2024 Q1-Q3 with revenue tagged only
    /// as YTD in Q2/Q3, a 10-K FY2024, and a 10-K/A for FY2024.
    fn sample() -> (Vec<Filing>, Facts) {
        let subs = json!({
            "accessionNumber": ["a-23k", "a-24q1", "a-24q2", "a-24q3", "a-24k", "a-24ka", "a-8k"],
            "filingDate": ["2024-02-20", "2024-05-01", "2024-08-01", "2024-11-01", "2025-02-20", "2025-03-10", "2025-03-11"],
            "reportDate": ["2023-12-31", "2024-03-31", "2024-06-30", "2024-09-30", "2024-12-31", "2024-12-31", ""],
            "acceptanceDateTime": ["2024-02-20T16:05:00.000Z", "", "", "", "", "", ""],
            "form": ["10-K", "10-Q", "10-Q", "10-Q", "10-K", "10-K/A", "8-K"],
        });
        let fact = |s: Option<&str>, e: &str, v: f64, a: &str, filed: &str, fy: i32, fp: &str| {
            json!({
                "start": s, "end": e, "val": v, "accn": a, "filed": filed, "fy": fy, "fp": fp,
            })
        };
        let mut rev = vec![
            fact(
                Some("2023-01-01"),
                "2023-12-31",
                400.0,
                "a-23k",
                "2024-02-20",
                2023,
                "FY",
            ),
            fact(
                Some("2023-01-01"),
                "2023-09-30",
                290.0,
                "a-23k",
                "2024-02-20",
                2023,
                "FY",
            ),
            fact(
                Some("2024-01-01"),
                "2024-03-31",
                110.0,
                "a-24q1",
                "2024-05-01",
                2024,
                "Q1",
            ),
            fact(
                Some("2024-01-01"),
                "2024-06-30",
                230.0,
                "a-24q2",
                "2024-08-01",
                2024,
                "Q2",
            ),
            fact(
                Some("2024-01-01"),
                "2024-09-30",
                360.0,
                "a-24q3",
                "2024-11-01",
                2024,
                "Q3",
            ),
            fact(
                Some("2024-01-01"),
                "2024-12-31",
                500.0,
                "a-24k",
                "2025-02-20",
                2024,
                "FY",
            ),
            fact(
                Some("2024-01-01"),
                "2024-12-31",
                510.0,
                "a-24ka",
                "2025-03-10",
                2024,
                "FY",
            ),
        ];
        // Q2 and Q3 2023 comparatives (YTD), as reported in the 2024 10-Qs.
        rev.push(fact(
            Some("2023-01-01"),
            "2023-06-30",
            190.0,
            "a-24q2",
            "2024-08-01",
            2024,
            "Q2",
        ));
        rev.push(fact(
            Some("2023-01-01"),
            "2023-03-31",
            95.0,
            "a-24q1",
            "2024-05-01",
            2024,
            "Q1",
        ));
        let body = json!({"facts": {
            "us-gaap": {
                "Revenues": {"units": {"USD": rev}},
                "Assets": {"units": {"USD": [
                    fact(None, "2023-12-31", 1000.0, "a-23k", "2024-02-20", 2023, "FY"),
                    fact(None, "2024-09-30", 1200.0, "a-24q3", "2024-11-01", 2024, "Q3"),
                    fact(None, "2024-12-31", 1250.0, "a-24k", "2025-02-20", 2024, "FY"),
                ]}},
                "NetIncomeLoss": {"units": {"USD": [
                    fact(Some("2023-01-01"), "2023-12-31", 40.0, "a-23k", "2024-02-20", 2023, "FY"),
                    fact(Some("2024-01-01"), "2024-12-31", 60.0, "a-24k", "2025-02-20", 2024, "FY"),
                ]}},
            },
            "dei": {"EntityCommonStockSharesOutstanding": {"units": {"shares": [
                fact(None, "2025-02-10", 7.0, "a-24k", "2025-02-20", 2024, "FY"),
            ]}}},
        }});
        (filings(&subs), parse_facts(&body))
    }

    #[test]
    fn filings_skip_non_periodic_and_parse_dates() {
        let (fs, _) = sample();
        assert_eq!(fs.len(), 7);
        assert_eq!(fs[6].report_date, None);
        assert!(fs[0].acceptance.is_some() && fs[1].acceptance.is_none());
    }

    #[test]
    fn quarters_ttm_prior_and_amendments() {
        let (fs, facts) = sample();
        let (rows, dropped) = rows(&fs, &facts, &facts, None, d("2026-01-01"));
        let by = |a: &str| rows.iter().find(|r| r.accession == a).unwrap();
        assert_eq!(rows.len(), 6, "the 8-K is not periodic");
        assert_eq!(dropped, Dropped::default());
        // Q2 = YTD2 - Q1 (known at the Q2 filing), Q3 = YTD3 - YTD2.
        assert_eq!(by("a-24q2").values["revenues"], 120.0);
        assert_eq!(by("a-24q2").duration_days, Some(91));
        assert_eq!(by("a-24q3").values["revenues"], 130.0);
        // TTM at Q3 2024: Q4 2023 (400 - 290) + 110 + 120 + 130.
        assert_eq!(by("a-24q3").ttm["revenues"], 470.0);
        // Q1 2024 TTM needs Q2 2023, which no filing known on 2024-05-01 reports.
        assert!(!by("a-24q1").ttm.contains_key("revenues"));
        let k = by("a-24k");
        assert_eq!((k.values["revenues"], k.ttm["revenues"]), (500.0, 500.0));
        assert_eq!(k.fiscal_period.as_deref(), Some("FY"));
        assert_eq!(k.fiscal_year, Some(2024));
        assert_eq!(k.values["shares_outstanding"], 7.0);
        assert_eq!(k.shares_asof_date, Some(d("2025-02-10")));
        // Prior year: 40 / 1000.
        assert_eq!(k.prior["prior_roa"], 0.04);
        let a = by("a-24ka");
        assert_eq!(a.form_type, "10-K/A");
        assert_eq!(a.amends_accession.as_deref(), Some("a-24k"));
        assert_eq!(
            a.values["revenues"], 510.0,
            "the amendment row holds its own figure"
        );
        assert!(!a.values.contains_key("total_assets"));
        assert!(k.tag_used["revenues"] == "Revenues");
    }

    #[test]
    fn multi_class_filers_fall_back_to_the_weighted_average() {
        let subs = json!({
            "accessionNumber": ["zero", "one-class", "plain"],
            "filingDate": ["2020-02-20", "2020-05-07", "2020-08-06"],
            "reportDate": ["2019-12-31", "2020-03-31", "2020-06-30"],
            "acceptanceDateTime": ["", "", ""],
            "form": ["10-K", "10-Q", "10-Q"],
        });
        let fact = |s: Option<&str>, e: &str, v: f64, a: &str, filed: &str| json!({"start": s, "end": e, "val": v, "accn": a, "filed": filed});
        let body = json!({"facts": {
            "us-gaap": {
                "Assets": {"units": {"USD": [
                    fact(None, "2019-12-31", 1.0, "zero", "2020-02-20"),
                    fact(None, "2020-03-31", 1.0, "one-class", "2020-05-07"),
                    fact(None, "2020-06-30", 1.0, "plain", "2020-08-06"),
                ]}},
                "WeightedAverageNumberOfSharesOutstandingBasic": {"units": {"shares": [
                    fact(Some("2019-01-01"), "2019-12-31", 300e6, "zero", "2020-02-20"),
                    fact(Some("2020-01-01"), "2020-03-31", 324e6, "one-class", "2020-05-07"),
                    fact(Some("2019-01-01"), "2020-03-31", 999e6, "one-class", "2020-05-07"),
                ]}},
            },
            "dei": {"EntityCommonStockSharesOutstanding": {"units": {"shares": [
                fact(None, "2020-02-14", 0.0, "zero", "2020-02-20"),
                fact(None, "2020-05-01", 8000.0, "one-class", "2020-05-07"),
                fact(None, "2020-08-01", 7.0, "plain", "2020-08-06"),
            ]}}},
        }});
        let facts = parse_facts(&body);
        let (rows, _) = rows(&filings(&subs), &facts, &facts, None, d("2026-01-01"));
        let got: Vec<(f64, &str, Option<NaiveDate>)> = rows
            .iter()
            .map(|r| {
                (
                    r.values["shares_outstanding"],
                    r.tag_used["shares_outstanding"].as_str(),
                    r.shares_asof_date,
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                (300e6, WEIGHTED_SHARES, Some(d("2020-02-20"))),
                (324e6, WEIGHTED_SHARES, Some(d("2020-05-07"))),
                (7.0, COVER_SHARES, Some(d("2020-08-01"))),
            ],
            "a zero cover is no count; one class of 8,000 shares gives way to the quarter's \
             weighted average; a plain cover count stays"
        );
    }

    #[test]
    fn future_and_untagged_filings_are_dropped() {
        let (fs, facts) = sample();
        let (rows, dropped) = rows(&fs, &facts, &facts, None, d("2024-12-01"));
        assert_eq!(rows.len(), 4);
        assert_eq!(dropped.future, 2);
        let mut fs = fs;
        fs[0].accession = "untagged".into();
        let (_, dropped) = super::rows(&fs, &facts, &facts, None, d("2026-01-01"));
        assert_eq!(dropped.no_facts, 1);
    }

    const OLD: &str = "SalesRevenueNet";
    const NEW: &str = "RevenueFromContractWithCustomerExcludingAssessedTax";

    /// A flow fact `(tag, start, end, val, filed)`, in the accession named after `filed`.
    type Rev = (&'static str, &'static str, &'static str, f64, &'static str);

    /// 2017 under `tag` as that year's filings report it, cumulatively: Q1 100, six months 210,
    /// nine months 330, the year 430 (the quarters are 100, 110, 120, 100).
    fn y2017(tag: &'static str) -> Vec<Rev> {
        vec![
            (tag, "2017-01-01", "2017-03-31", 100.0, "2017-05-01"),
            (tag, "2017-01-01", "2017-06-30", 210.0, "2017-08-01"),
            (tag, "2017-01-01", "2017-09-30", 330.0, "2017-11-01"),
            (tag, "2017-01-01", "2017-12-31", 430.0, "2018-02-20"),
        ]
    }

    /// A filer's facts, parsed from a `companyfacts` body that holds them.
    fn facts_of(facts: &[Rev]) -> Facts {
        let mut by_tag: BTreeMap<&str, Vec<Value>> = BTreeMap::new();
        for (tag, start, end, val, filed) in facts {
            by_tag.entry(*tag).or_default().push(json!({
                "start": start, "end": end, "val": val, "accn": format!("a-{filed}"), "filed": filed,
            }));
        }
        let us_gaap: BTreeMap<&str, Value> = by_tag
            .into_iter()
            .map(|(tag, list)| (tag, json!({"units": {"USD": list}})))
            .collect();
        parse_facts(&json!({"facts": {"us-gaap": us_gaap}}))
    }

    /// The submissions of a filer with one 10-Q, filed on `filed` for the period ending `end`, in
    /// the accession `a-<filed>`.
    fn one_10q(filed: &str, end: &str) -> Vec<Filing> {
        filings(&json!({
            "accessionNumber": [format!("a-{filed}")],
            "filingDate": [filed],
            "reportDate": [end],
            "acceptanceDateTime": [""],
            "form": ["10-Q"],
        }))
    }

    /// The row of the Q1 2018 10-Q, filed 2018-05-01, of a filer with these facts.
    fn q1_2018(facts: &[Rev]) -> Row {
        let facts = facts_of(facts);
        let (rows, _) = rows(
            &one_10q("2018-05-01", "2018-03-31"),
            &facts,
            &facts,
            None,
            d("2026-01-01"),
        );
        assert_eq!(rows.len(), 1);
        rows.into_iter().next().unwrap()
    }

    /// The predecessor's discrete quarters Q4 2014, Q1 2015 and Q2 2015, at 10 each.
    fn predecessor_2015() -> Vec<Rev> {
        vec![
            ("Revenues", "2014-10-01", "2014-12-31", 10.0, "2015-02-20"),
            ("Revenues", "2015-01-01", "2015-03-31", 10.0, "2015-05-01"),
            ("Revenues", "2015-04-01", "2015-06-30", 10.0, "2015-08-01"),
        ]
    }

    /// The row of the successor's first 10-Q (Q3 2015, filed 2015-11-02) from its own facts and
    /// the history its TTMs read.
    fn successor_q3_2015(own: &Facts, history: &Facts) -> Row {
        let (rows, _) = rows(
            &one_10q("2015-11-02", "2015-09-30"),
            own,
            history,
            None,
            d("2026-01-01"),
        );
        assert_eq!(rows.len(), 1);
        rows.into_iter().next().unwrap()
    }

    #[test]
    fn successor_ttm_uses_predecessor_quarters() {
        let own = facts_of(&[("Revenues", "2015-07-01", "2015-09-30", 12.0, "2015-11-02")]);
        let pred = facts_of(&predecessor_2015());
        let r = successor_q3_2015(&own, &union(&pred, &own));
        assert_eq!(r.values["revenues"], 12.0);
        // 12 + 10 + 10 + 10: the successor's own quarter and the predecessor's three before it.
        assert_eq!(r.ttm.get("revenues"), Some(&42.0));
        // Its own facts alone have one quarter.
        assert_eq!(successor_q3_2015(&own, &own).ttm.get("revenues"), None);
    }

    #[test]
    fn a_successor_ttm_keeps_its_winning_tag_across_the_predecessor() {
        // The winning tag's chain runs through the predecessor's facts (12 + 10 + 10 + 10). A
        // stitched view would take the predecessor's 20s under a higher tag instead (72).
        let own = facts_of(&[(OLD, "2015-07-01", "2015-09-30", 12.0, "2015-11-02")]);
        let mut pred: Vec<Rev> = predecessor_2015()
            .into_iter()
            .map(|(_, s, e, v, filed)| (OLD, s, e, v, filed))
            .collect();
        pred.extend(
            predecessor_2015()
                .into_iter()
                .map(|(t, s, e, _, f)| (t, s, e, 20.0, f)),
        );
        let r = successor_q3_2015(&own, &union(&facts_of(&pred), &own));
        assert_eq!(r.tag_used["revenues"], OLD);
        assert_eq!(r.ttm.get("revenues"), Some(&42.0));
    }

    #[test]
    fn a_successor_ttm_stitches_the_predecessors_other_tag() {
        // DIS's shape: the successor tags `Revenues`, the predecessor's quarters are under the old
        // tag, so only the stitched view of the union has four quarters.
        let own = facts_of(&[("Revenues", "2015-07-01", "2015-09-30", 12.0, "2015-11-02")]);
        let pred: Vec<Rev> = predecessor_2015()
            .into_iter()
            .map(|(_, s, e, v, filed)| (OLD, s, e, v, filed))
            .collect();
        let r = successor_q3_2015(&own, &union(&facts_of(&pred), &own));
        assert_eq!(r.tag_used["revenues"], "Revenues");
        assert_eq!(r.ttm.get("revenues"), Some(&42.0));
    }

    #[test]
    fn union_merges_each_tags_facts_by_filing_date() {
        let a = facts_of(&[
            ("Revenues", "2015-01-01", "2015-03-31", 1.0, "2015-05-01"),
            ("Revenues", "2015-07-01", "2015-09-30", 3.0, "2015-11-02"),
            (
                "NetIncomeLoss",
                "2015-01-01",
                "2015-03-31",
                7.0,
                "2015-05-01",
            ),
        ]);
        let b = facts_of(&[
            ("Revenues", "2015-04-01", "2015-06-30", 2.0, "2015-08-01"),
            // Filed the same day as one of `a`'s: it comes after it, so a view takes it.
            ("Revenues", "2015-07-01", "2015-09-30", 4.0, "2015-11-02"),
            ("GrossProfit", "2015-01-01", "2015-03-31", 5.0, "2015-05-01"),
        ]);
        let u = union(&a, &b);
        let vals = |tag: &str| u[tag].iter().map(|f| f.val).collect::<Vec<_>>();
        assert_eq!(vals("Revenues"), [1.0, 2.0, 3.0, 4.0]);
        assert_eq!(
            (vals("NetIncomeLoss"), vals("GrossProfit")),
            (vec![7.0], vec![5.0])
        );
        assert_eq!(u.len(), 3);
        assert!(u["Revenues"].windows(2).all(|w| w[0].filed <= w[1].filed));
    }

    #[test]
    fn a_periodic_reports_figure_wins_a_same_day_tie() {
        // PNFP's shape: on the day of its 10-K the filer also files an 8-K with another figure
        // for the year, second in the JSON.
        let fact = |val: f64, form: &str| {
            json!({
                "start": "2025-01-01", "end": "2025-12-31", "val": val, "accn": form,
                "filed": "2026-03-02", "form": form,
            })
        };
        let facts = parse_facts(&json!({"facts": {"us-gaap": {"NetIncomeLoss": {"units": {
            "USD": [fact(641.0, "10-K"), fact(791.0, "8-K")],
        }}}}}));
        let v = view(&facts["NetIncomeLoss"], d("2026-03-02"));
        assert_eq!(v.values().collect::<Vec<_>>(), [&641.0]);
    }

    #[test]
    fn a_successor_rows_own_values_never_come_from_a_predecessor_fact() {
        // The successor's 10-Q reports revenue as nine months only (32) and its balance sheet. The
        // predecessor has the six months (20), and, under the successor's own accession (a joint
        // filing), another balance sheet figure (999).
        let own = facts_of(&[
            ("Revenues", "2015-01-01", "2015-09-30", 32.0, "2015-11-02"),
            ("Assets", "", "2015-09-30", 100.0, "2015-11-02"),
        ]);
        let pred = facts_of(&[
            ("Revenues", "2015-01-01", "2015-06-30", 20.0, "2015-08-01"),
            ("Assets", "", "2015-09-30", 999.0, "2015-11-02"),
        ]);
        let r = successor_q3_2015(&own, &union(&pred, &own));
        // Q3 = 32 - 20 would take the predecessor's six months: the row has no revenue of its own.
        assert!(!r.values.contains_key("revenues"), "{:?}", r.values);
        assert_eq!(r.values["total_assets"], 100.0);
    }

    #[test]
    fn stitched_ttm_bridges_the_asc606_switch() {
        let mut facts = y2017(OLD);
        facts.push((NEW, "2018-01-01", "2018-03-31", 130.0, "2018-05-01"));
        let r = q1_2018(&facts);
        assert_eq!(r.tag_used["revenues"], NEW);
        assert_eq!(r.values["revenues"], 130.0);
        // Q1 2018 + Q4 2017 (430 - 330) + Q3 (330 - 210) + Q2 (210 - 100), the last three from
        // the old tag: the new tag alone has one quarter.
        assert_eq!(r.ttm.get("revenues"), Some(&460.0));
    }

    #[test]
    fn stitched_ttm_takes_one_tag_per_period() {
        let mut facts = y2017(OLD);
        facts.extend([
            (NEW, "2018-01-01", "2018-03-31", 130.0, "2018-05-01"),
            (NEW, "2017-07-01", "2017-09-30", 125.0, "2017-11-01"),
        ]);
        // The new tag reports Q3 2017 as a quarter of its own: 125, not 330 - 210.
        assert_eq!(q1_2018(&facts).ttm.get("revenues"), Some(&465.0));
        // Both tags report Q1 2018: the first in the list wins (130, not 128), and the two are
        // never added.
        facts.push((OLD, "2018-01-01", "2018-03-31", 128.0, "2018-05-01"));
        assert_eq!(q1_2018(&facts).ttm.get("revenues"), Some(&465.0));
    }

    #[test]
    fn ttm_unchanged_when_the_winning_tag_has_one() {
        // The new tag has all of 2017 itself and wins; the old tag holds a Q3 2017 quarter of
        // 125, which a stitched view would prefer to the new tag's 330 - 210.
        let mut facts = y2017(NEW);
        facts.extend([
            (NEW, "2018-01-01", "2018-03-31", 130.0, "2018-05-01"),
            (OLD, "2017-07-01", "2017-09-30", 125.0, "2017-11-01"),
        ]);
        assert_eq!(q1_2018(&facts).ttm.get("revenues"), Some(&460.0));
    }

    #[test]
    fn stitched_ttm_covers_net_income_too() {
        // NetIncomeLoss outranks ProfitLoss.
        let (old, new) = ("ProfitLoss", "NetIncomeLoss");
        let mut facts = y2017(old);
        facts.push((new, "2018-01-01", "2018-03-31", 130.0, "2018-05-01"));
        assert_eq!(q1_2018(&facts).ttm.get("net_income"), Some(&460.0));
    }

    #[test]
    fn stitched_ttm_ignores_figures_filed_after_the_10q() {
        let mut facts = y2017(OLD);
        facts.extend([
            (NEW, "2018-01-01", "2018-03-31", 130.0, "2018-05-01"),
            // Q3 2017 restated in the 2018 10-K, filed after this 10-Q.
            (NEW, "2017-07-01", "2017-09-30", 999.0, "2019-02-20"),
        ]);
        assert_eq!(q1_2018(&facts).ttm.get("revenues"), Some(&460.0));
    }

    #[test]
    fn stitched_ttm_skips_a_zero_under_a_higher_tag() {
        // ALK's shape: the new tag has a stray 0 for the whole of 2017 (its 10-K), the old tag the
        // real 430. The zero must not hide it: Q4 2017 is 430 - 330, not 0 - 330.
        let mut facts = y2017(OLD);
        facts.extend([
            (NEW, "2018-01-01", "2018-03-31", 130.0, "2018-05-01"),
            (NEW, "2017-01-01", "2017-12-31", 0.0, "2018-02-20"),
        ]);
        assert_eq!(q1_2018(&facts).ttm.get("revenues"), Some(&460.0));
    }

    #[test]
    fn stitched_ttm_skips_a_zero_for_a_loss_too() {
        // Nonzero, not positive: NetIncomeLoss has 0 for 2017, ProfitLoss the loss of 430.
        let (old, new) = ("ProfitLoss", "NetIncomeLoss");
        let mut facts: Vec<Rev> = y2017(old)
            .into_iter()
            .map(|(tag, start, end, val, filed)| (tag, start, end, -val, filed))
            .collect();
        facts.extend([
            (new, "2018-01-01", "2018-03-31", -130.0, "2018-05-01"),
            (new, "2017-01-01", "2017-12-31", 0.0, "2018-02-20"),
        ]);
        assert_eq!(q1_2018(&facts).ttm.get("net_income"), Some(&-460.0));
    }

    #[test]
    fn stitched_ttm_keeps_a_zero_every_tag_reports() {
        // Q3 2017 is 0 under both tags: it stays a reported quarter of 0, not 330 - 210.
        let mut facts = y2017(OLD);
        facts.extend([
            (NEW, "2018-01-01", "2018-03-31", 130.0, "2018-05-01"),
            (NEW, "2017-07-01", "2017-09-30", 0.0, "2017-11-01"),
            (OLD, "2017-07-01", "2017-09-30", 0.0, "2017-11-01"),
        ]);
        assert_eq!(q1_2018(&facts).ttm.get("revenues"), Some(&340.0));
    }

    #[test]
    fn stitched_revenue_ttm_refuses_a_negative_derived_quarter() {
        let q1 = (NEW, "2018-01-01", "2018-03-31", 130.0, "2018-05-01");
        // VRT's shape: a shell's `Revenues` is a real 0 for every 2017 period; the successor's new
        // tag has the 2017 comparatives but no year. Q4 2017 would be 0 - 330.
        let mut shell = y2017("Revenues");
        shell.iter_mut().for_each(|f| f.3 = 0.0);
        shell.extend([
            (NEW, "2017-01-01", "2017-03-31", 100.0, "2018-05-01"),
            (NEW, "2017-01-01", "2017-06-30", 210.0, "2018-05-01"),
            (NEW, "2017-01-01", "2017-09-30", 330.0, "2018-05-01"),
        ]);
        // AIT's shape: `Revenues` holds a component (20) for the year; Q4 would be 20 - 330.
        let mut component = y2017(OLD);
        component.push(("Revenues", "2017-01-01", "2017-12-31", 20.0, "2018-02-20"));
        // AWI's shape, inside one tag: the year is recast (430) below the original nine months
        // (450), and Q3 is a reported quarter; Q4 would be 430 - 450.
        let mut recast = y2017(OLD);
        recast[2].3 = 450.0;
        recast.push((OLD, "2017-07-01", "2017-09-30", 120.0, "2017-11-01"));
        let ttm = |mut facts: Vec<Rev>| {
            facts.push(q1);
            q1_2018(&facts).ttm.get("revenues").copied()
        };
        assert_eq!([shell, component, recast].map(ttm), [None, None, None]);
        // A derived quarter of 0 is not negative: a year without revenue stays (130 + 0 + 0 + 0).
        let mut idle = y2017(OLD);
        idle.iter_mut().for_each(|f| f.3 = 0.0);
        assert_eq!(ttm(idle), Some(130.0));
    }

    #[test]
    fn stitched_ttm_keeps_a_positive_quarter_mixed_from_two_tags() {
        // The limit of the rule: the new tag's recast year (460) less the old tag's nine months
        // (330) is a positive quarter, so the TTM is 130 + 130 + 120 + 110, not the old tag's 460.
        let mut facts = y2017(OLD);
        facts.extend([
            (NEW, "2017-01-01", "2017-12-31", 460.0, "2018-02-20"),
            (NEW, "2018-01-01", "2018-03-31", 130.0, "2018-05-01"),
        ]);
        assert_eq!(q1_2018(&facts).ttm.get("revenues"), Some(&490.0));
    }

    #[test]
    fn negative_quarters_stay_for_net_income_and_the_winning_tag() {
        let q4_loss = |tag| {
            let mut facts = y2017(tag);
            facts[3].3 = 300.0;
            facts
        };
        // A net loss in Q4 is real: 130 + (300 - 330) + 120 + 110.
        let (old, new) = ("ProfitLoss", "NetIncomeLoss");
        let mut stitched = q4_loss(old);
        stitched.push((new, "2018-01-01", "2018-03-31", 130.0, "2018-05-01"));
        assert_eq!(q1_2018(&stitched).ttm.get("net_income"), Some(&330.0));
        // The winning tag's own TTM is never filtered.
        let mut own = q4_loss(NEW);
        own.push((NEW, "2018-01-01", "2018-03-31", 130.0, "2018-05-01"));
        assert_eq!(q1_2018(&own).ttm.get("revenues"), Some(&330.0));
    }

    #[test]
    fn a_zero_revenue_tag_never_wins_the_row() {
        // ALK's 10-K: `Revenues` 0 next to `SalesRevenueNet` 7,933 for the year.
        let facts = facts_of(&[
            ("Revenues", "2017-01-01", "2017-12-31", 0.0, "2018-02-15"),
            (OLD, "2017-01-01", "2017-12-31", 7933.0, "2018-02-15"),
        ]);
        let k = filings(&json!({
            "accessionNumber": ["a-2018-02-15"],
            "filingDate": ["2018-02-15"],
            "reportDate": ["2017-12-31"],
            "acceptanceDateTime": [""],
            "form": ["10-K"],
        }));
        let (r, _) = rows(&k, &facts, &facts, None, d("2026-01-01"));
        assert_eq!(
            (r[0].values["revenues"], r[0].ttm["revenues"]),
            (7933.0, 7933.0)
        );
        assert_eq!(r[0].tag_used["revenues"], OLD);
        // FLS's 10-Qs: `Revenues` is 0 for every period, the ASC 606 tag holds the figures.
        let mut facts: Vec<Rev> = y2017("Revenues")
            .into_iter()
            .map(|(t, s, e, _, f)| (t, s, e, 0.0, f))
            .collect();
        facts.push(("Revenues", "2018-01-01", "2018-03-31", 0.0, "2018-05-01"));
        facts.extend(y2017(NEW));
        facts.push((NEW, "2018-01-01", "2018-03-31", 130.0, "2018-05-01"));
        let r = q1_2018(&facts);
        assert_eq!(
            (r.values["revenues"], r.ttm.get("revenues")),
            (130.0, Some(&460.0))
        );
    }

    #[test]
    fn proxy_figures_never_enter_a_ttm() {
        // MDT's shape: the DEF 14A of 2026-08-17 restates the year in thousands (4,801), and the
        // next 10-Q would derive Q4 as 4,801 less nine months of 3,557M.
        let fact = |start: &str, end: &str, val: f64, filed: &str, form: &str| {
            json!({
                "start": start, "end": end, "val": val, "accn": format!("a-{filed}"),
                "filed": filed, "form": form,
            })
        };
        let facts = parse_facts(&json!({"facts": {"us-gaap": {"NetIncomeLoss": {"units": {
            "USD": [
                fact("2025-07-26", "2025-10-24", 1_374e6, "2025-11-25", "10-Q"),
                fact("2025-10-25", "2026-01-23", 1_143e6, "2026-02-17", "10-Q"),
                fact("2025-04-26", "2026-01-23", 3_557e6, "2026-02-17", "10-Q"),
                fact("2025-04-26", "2026-04-24", 4_801e6, "2026-06-18", "10-K"),
                fact("2025-04-26", "2026-04-24", 4801.0, "2026-08-17", "DEF 14A"),
                fact("2026-04-25", "2026-07-24", 1_470e6, "2026-09-03", "10-Q"),
            ],
        }}}}}));
        let (r, _) = rows(
            &one_10q("2026-09-03", "2026-07-24"),
            &facts,
            &facts,
            None,
            d("2027-01-01"),
        );
        // 1,470M + (4,801M - 3,557M) + 1,143M + 1,374M.
        assert_eq!(r[0].ttm["net_income"], 5_231_000_000.0);
        assert!(
            facts["NetIncomeLoss"]
                .iter()
                .all(|f| f.accn != "a-2026-08-17"),
            "the DEF 14A fact is dropped"
        );
    }

    #[test]
    fn sixteen_week_quarters_are_a_last_resort() {
        let q1 = |facts: &[Rev], filed: &str, end: &str| {
            let facts = facts_of(facts);
            let (r, _) = rows(&one_10q(filed, end), &facts, &facts, None, d("2026-01-01"));
            r.into_iter().next().unwrap()
        };
        // COST's shape: three 12-week quarters, so Q4 is the year less 36 weeks, 112 days.
        let cost = [
            ("Revenues", "2023-09-04", "2023-11-26", 100.0, "2023-12-14"),
            ("Revenues", "2023-11-27", "2024-02-18", 110.0, "2024-03-13"),
            ("Revenues", "2023-09-04", "2024-02-18", 210.0, "2024-03-13"),
            ("Revenues", "2024-02-19", "2024-05-12", 120.0, "2024-06-05"),
            ("Revenues", "2023-09-04", "2024-05-12", 330.0, "2024-06-05"),
            ("Revenues", "2023-09-04", "2024-09-01", 480.0, "2024-10-09"),
            ("Revenues", "2024-09-02", "2024-11-24", 130.0, "2024-12-18"),
        ];
        let r = q1(&cost, "2024-12-18", "2024-11-24");
        assert_eq!(
            r.ttm.get("revenues"),
            Some(&(130.0 + 150.0 + 120.0 + 110.0))
        );
        // KR's shape: a 16-week first quarter, reported only as such.
        let kr = [(
            "Revenues",
            "2024-02-03",
            "2024-05-25",
            45_269.0,
            "2024-06-28",
        )];
        let r = q1(&kr, "2024-06-28", "2024-05-25");
        assert_eq!(
            (r.values["revenues"], r.duration_days),
            (45_269.0, Some(112))
        );
        // SPWH's shape: a 113-day acquisition stub ends with the year; Q4 is still the year less
        // nine months (258.2), not the stub (24.3).
        let spwh = [
            ("Revenues", "2019-05-05", "2019-08-03", 210.0, "2019-09-01"),
            ("Revenues", "2019-08-04", "2019-11-02", 230.0, "2019-12-05"),
            ("Revenues", "2019-02-03", "2019-11-02", 628.2, "2019-12-05"),
            ("Revenues", "2019-02-03", "2020-02-01", 886.4, "2020-04-01"),
            ("Revenues", "2019-10-11", "2020-02-01", 24.3, "2020-04-01"),
            ("Revenues", "2020-02-02", "2020-05-02", 250.0, "2020-06-05"),
        ];
        let r = q1(&spwh, "2020-06-05", "2020-05-02");
        assert_eq!(
            r.ttm.get("revenues"),
            Some(&(250.0 + (886.4 - 628.2) + 230.0 + 210.0))
        );
    }
}
