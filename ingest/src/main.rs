//! `quant-ingest`: data ingestion and the 15+ year backfill.
//!
//! Specification: `.claude/skills/01-data-ingestion/` (SKILL.md, BACKFILL.md, SOURCES.md).
//!
//! ```text
//! quant-ingest probe <p1..p6|y1..y4|s1>                   BACKFILL.md §2
//! quant-ingest eodhd backfill [--codes A,B] [--limit N] [--offline DATE]   W5, BACKFILL.md §5.1
//! quant-ingest identity [--codes A,B] [--quarters 2008q1-2008q4] [--offline DATE]   J4a, ADR 0001
//! quant-ingest ishares snapshot                            W8, today's IWF/IWP holdings
//! quant-ingest listings archive                            W9, today's Nasdaq Trader symbol directories, raw
//! quant-ingest edgar fetch                              J2, BACKFILL.md §5.2
//! quant-ingest edgar fundamentals                       J7, from the landed zips
//! quant-ingest edgar events                             J6, filing_events + delistings from the zip
//! quant-ingest edgar sic                               J4, security_master SIC from the zip
//! quant-ingest edgar delistings                        J6, delistings alone from filing_events and prices (D0)
//! quant-ingest edgar daily                              J7 + J6 daily: filers in the day's form index
//! quant-ingest macro backfill|daily                      J8, BACKFILL.md §5.3 (same run; daily refetches what changed)
//! quant-ingest gates [g0] [g1] [g2] [g3] [g5] [g6] [g7] [g8] [g9]   QUALITY-GATES.md (G4 is Julia preflight)
//! ```
//!
//! Paths from `QUANT_ROOT` / `QUANT_STATE`, the registry from `QUANT_REGISTRY_PATH`, the key
//! from `EODHD_API_KEY`, the start from `BACKFILL_START` (default 2005-01-01, BACKFILL.md §1).

mod probe;

use std::process::ExitCode;
use std::sync::Arc;

use chrono::{Datelike, NaiveDate, Utc};
use ingest::eodhd::{self, Code, run};
use ingest::infra::fetch::Fetcher;
use ingest::infra::manifest::Manifest;
use ingest::infra::quality::QualityLog;
use ingest::infra::{Paths, SourceSpec};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["probe", name] => probe::run(name)
            .map(|p| println!("{name}: evidence in {}", p.display()))
            .map_err(|e| e.to_string()),
        ["eodhd", "backfill", rest @ ..] => backfill(rest),
        ["identity", rest @ ..] => identity(rest),
        ["ishares", "snapshot"] => ishares_snapshot(),
        ["listings", "archive"] => listings_archive(),
        ["edgar", "fetch"] => edgar_fetch(),
        ["edgar", "fundamentals"] => edgar_fundamentals(),
        ["edgar", "events"] => edgar_events(),
        ["edgar", "sic"] => edgar_sic(),
        ["edgar", "delistings"] => edgar_delistings(),
        ["edgar", "daily"] => edgar_daily(),
        ["macro", "backfill" | "daily"] => macro_backfill(),
        ["gates", rest @ ..] => gates(rest),
        _ => {
            eprintln!(
                "usage: quant-ingest probe <p1..p6|y1..y4|s1>\n       quant-ingest eodhd backfill [--codes A,B] [--limit N] [--offline DATE]\n       quant-ingest identity [--codes A,B] [--quarters 2008q1-2008q4] [--offline DATE]\n       quant-ingest ishares snapshot\n       quant-ingest listings archive\n       quant-ingest macro backfill|daily\n       quant-ingest edgar fetch|fundamentals|events|sic|delistings|daily\n       {GATES_USAGE}"
            );
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("quant-ingest: {e}");
            ExitCode::FAILURE
        }
    }
}

fn backfill(rest: &[&str]) -> Result<(), String> {
    let (mut codes, mut limit, mut offline) = (None, None, None);
    let mut it = rest.iter();
    while let Some(a) = it.next() {
        match (*a, it.next()) {
            ("--codes", Some(v)) => {
                codes = Some(v.split(',').map(str::to_owned).collect::<Vec<_>>())
            }
            ("--limit", Some(v)) => {
                limit = Some(v.parse::<usize>().map_err(|e| format!("--limit: {e}"))?)
            }
            ("--offline", Some(v)) => offline = Some(lists_date(v)?),
            (other, _) => return Err(format!("unknown argument {other}")),
        }
    }
    let Setup {
        lake,
        today,
        quality,
        mut ctx,
        ..
    } = setup("backfill")?;
    if offline.is_some() {
        ctx.fetcher.set_offline();
    }
    ctx.figis = load_figis(&lake)?;
    if ctx.figis.is_empty() {
        return Err(
            "security_spells is empty: run `quant-ingest identity` first (J4a, ADR 0001)".into(),
        );
    }
    let ctx = Arc::new(ctx);
    let from = ctx.from;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let outcome = rt.block_on(async {
        let mut list: Vec<Code> = match codes {
            Some(cs) => cs
                .iter()
                .filter_map(|c| {
                    eodhd::code_ticker(c).map(|t| Code {
                        code: c.clone(),
                        ticker: t,
                        delisted: false,
                        ..Code::default()
                    })
                })
                .collect(),
            None => run::symbols(&ctx, offline.unwrap_or(today))
                .await
                .map_err(|e| e.to_string())?,
        };
        for (r, _) in run::REFERENCE {
            if !list.iter().any(|c| c.code == *r) {
                list.push(Code {
                    code: (*r).into(),
                    ticker: (*r).into(),
                    delisted: false,
                    ..Code::default()
                });
            }
        }
        if let Some(n) = limit {
            list.truncate(n);
        }
        println!("eodhd: {} codes from {from}", list.len());
        let mut set = tokio::task::JoinSet::new();
        let mut spans = Vec::new();
        let mut unresolved_with_prices = 0usize;
        let mut spac_with_prices = 0usize;
        let (mut done, mut fatal) = (0usize, None);
        let mut todo = list.into_iter();
        loop {
            // Up to 16 codes in flight; the bucket paces the requests themselves.
            while fatal.is_none() && set.len() < 16 {
                let Some(c) = todo.next() else { break };
                let ctx = ctx.clone();
                set.spawn(async move {
                    let r = run::code(&ctx, &c).await;
                    (c, r)
                });
            }
            let Some(joined) = set.join_next().await else {
                break;
            };
            let (c, r) = joined.map_err(|e| e.to_string())?;
            match r {
                Ok(res) => {
                    if !res.resolved && res.bars > 0 {
                        // A SPAC shell is out of scope, not an identity gap (D19).
                        let spac = ingest::identity::is_spac_name(&c.name);
                        if spac {
                            spac_with_prices += 1;
                        } else {
                            unresolved_with_prices += 1;
                        }
                        let (level, what) = if spac {
                            (ingest::infra::quality::Level::Ok, "out_of_scope_with_prices: SPAC shell (name, D19)")
                        } else {
                            (ingest::infra::quality::Level::Warn, "identity_unresolved_with_prices")
                        };
                        ctx.quality.push(ingest::infra::quality::Row {
                            source: "EODHD",
                            dataset: "prices".into(),
                            entity: format!("{}.US", c.code),
                            chunk: "eod-full/identity".into(),
                            level,
                            attempts: 1,
                            notes: Some(format!("{what}: {} bars, {:?}; landed, not compacted", res.bars, res.span)),
                        });
                    }
                    if let Some(s) = res.span {
                        spans.push((c, s));
                    }
                }
                Err(e) => fatal = Some(e.to_string()),
            }
            done += 1;
            if done % 500 == 0 {
                println!("eodhd: {done} codes done");
            }
        }
        for c in run::collisions(&spans, &ctx.figis) {
            run::exclude(&ctx, &c).map_err(|e| e.to_string())?;
        }
        println!("eodhd: {unresolved_with_prices} unresolved codes have prices since {from}, plus {spac_with_prices} SPAC shells (out of scope); landed, not compacted");
        Ok::<_, String>(fatal)
    });
    // Whatever happened, keep what was staged and the quality rows.
    let compacted = run::compact(&ctx, &lake).map_err(|e| e.to_string());
    println!("eodhd: compaction {compacted:?}");
    // Reported after compaction, so one failure never hides the other.
    let written = quality
        .write(&lake)
        .map_err(|e| format!("data_quality: {e}"));
    let rows = quality.rows();
    let count = |l| rows.iter().filter(|r| r.level == l).count();
    use ingest::infra::quality::Level;
    println!(
        "eodhd: quality OK {} WARN {} FAIL {}",
        count(Level::Ok),
        count(Level::Warn),
        count(Level::Fail)
    );
    written?;
    match outcome? {
        Some(fatal) => Err(format!("stopped early: {fatal} (re-run resumes)")),
        None => compacted.map(|_| ()),
    }
}

/// What every run needs, from the environment.
struct Setup {
    paths: Paths,
    lake: lake::Lake,
    manifest: Arc<Manifest>,
    today: NaiveDate,
    quality: QualityLog,
    ctx: run::Ctx,
}

fn setup(mode: &str) -> Result<Setup, String> {
    let paths = Paths::from_env().map_err(|v| format!("{v} is not set"))?;
    let key = std::env::var("EODHD_API_KEY")
        .ok()
        .filter(|k| !k.is_empty())
        .ok_or("EODHD_API_KEY is not set")?;
    let from = match std::env::var("BACKFILL_START") {
        Ok(v) => {
            NaiveDate::parse_from_str(&v, "%Y-%m-%d").map_err(|e| format!("BACKFILL_START: {e}"))?
        }
        Err(_) => NaiveDate::from_ymd_opt(2005, 1, 1).ok_or("bad default start")?,
    };
    let lake = lake::Lake::from_env().map_err(|e| e.to_string())?;
    let manifest = Arc::new(Manifest::open(&paths.manifest).map_err(|e| e.to_string())?);
    manifest
        .reset_stale(chrono::Duration::minutes(15))
        .map_err(|e| e.to_string())?;
    let today = eodhd::eastern(Utc::now()).date();
    let quality = QualityLog::new(mode, today);
    let fetcher = Fetcher::new(
        SourceSpec::EODHD,
        "juniquant quant-ingest",
        manifest.clone(),
        paths.raw.clone(),
        quality.clone(),
    )
    .map_err(|e| e.to_string())?;
    let ctx = run::Ctx {
        fetcher,
        manifest: manifest.clone(),
        stage: paths.stage.clone(),
        key,
        from,
        quality: quality.clone(),
        base: run::BASE.into(),
        figis: std::collections::BTreeMap::new(),
        cal: calendar::Calendar::from_env().map_err(|e| e.to_string())?,
    };
    Ok(Setup {
        paths,
        lake,
        manifest,
        today,
        quality,
        ctx,
    })
}

/// The `--offline DATE` value: the date of the landed EODHD symbol lists to re-parse from. DATE
/// must be a day an identity run fetched (2026-10-11 today): a ticker map, name list or OpenFIGI
/// batch not landed for it stops the run before it writes.
fn lists_date(v: &str) -> Result<NaiveDate, String> {
    NaiveDate::parse_from_str(v, "%Y-%m-%d").map_err(|e| format!("--offline {v:?}: {e}"))
}

fn parse_quarter(s: &str) -> Result<(i32, u32), String> {
    let (y, q) = s
        .split_once('q')
        .ok_or_else(|| format!("quarter {s:?}: expected YYYYqN"))?;
    let (y, q) = (
        y.parse::<i32>().map_err(|e| e.to_string())?,
        q.parse::<u32>().map_err(|e| e.to_string())?,
    );
    if (1..=4).contains(&q) {
        Ok((y, q))
    } else {
        Err(format!("quarter {s:?}: N must be 1-4"))
    }
}

fn identity(rest: &[&str]) -> Result<(), String> {
    use ingest::identity::run::{Job, run as run_identity};
    let (mut codes, mut quarters, mut offline) = (None::<Vec<String>>, None, None);
    let mut it = rest.iter();
    while let Some(a) = it.next() {
        match (*a, it.next()) {
            ("--codes", Some(v)) => codes = Some(v.split(',').map(str::to_owned).collect()),
            ("--quarters", Some(v)) => {
                let (a, b) = v
                    .split_once('-')
                    .ok_or("--quarters FROM-TO, e.g. 2008q1-2008q4")?;
                quarters = Some((parse_quarter(a)?, parse_quarter(b)?));
            }
            ("--offline", Some(v)) => offline = Some(lists_date(v)?),
            (other, _) => return Err(format!("unknown argument {other}")),
        }
    }
    let set = setup("identity")?;
    let submissions = latest_zip(&set, "submissions_zip").ok().map(|(_, p)| p);
    let Setup {
        paths,
        lake,
        manifest,
        today,
        quality,
        mut ctx,
    } = set;
    let email = std::env::var("SEC_EDGAR_EMAIL")
        .ok()
        .filter(|e| !e.is_empty())
        .ok_or("SEC_EDGAR_EMAIL is not set")?;
    let mut sec = Fetcher::new(
        SourceSpec::SEC_13F,
        &format!("juniquant research {email}"),
        manifest.clone(),
        paths.raw.clone(),
        quality.clone(),
    )
    .map_err(|e| e.to_string())?;
    let figi_key = std::env::var("OPENFIGI_API_KEY")
        .ok()
        .filter(|k| !k.is_empty());
    let spec = if figi_key.is_some() {
        SourceSpec::OPENFIGI
    } else {
        SourceSpec::OPENFIGI_KEYLESS
    };
    let mut figi = Fetcher::new(
        spec,
        "juniquant quant-ingest",
        manifest.clone(),
        paths.raw.clone(),
        quality.clone(),
    )
    .map_err(|e| e.to_string())?;
    if let Some(k) = &figi_key {
        figi = figi
            .with_header("X-OPENFIGI-APIKEY", k)
            .map_err(|e| e.to_string())?;
    }
    // An offline run sends no request: EODHD, OpenFIGI and the SEC answer from the landing zone,
    // the SEC's dated files (ticker map, name list) as landed for DATE.
    if offline.is_some() {
        ctx.fetcher.set_offline();
        sec.set_offline();
        figi.set_offline();
    }
    let config =
        std::env::var(calendar::ENV_QUANT_CONFIG).map_err(|_| "QUANT_CONFIG is not set")?;
    let start = ctx.from;
    // The quarter before BACKFILL_START: a CUSIP listed then is still trading at the start.
    let first = if start.month() <= 3 {
        (start.year() - 1, 4)
    } else {
        (start.year(), (start.month() - 1) / 3)
    };
    let (first_quarter, last_quarter) = match quarters {
        Some((a, b)) => (a, Some(b)),
        None => (first, None),
    };
    let job = Job {
        eodhd: ctx,
        sec,
        figi,
        batch: if figi_key.is_some() { 100 } else { 10 },
        manifest,
        quality: quality.clone(),
        first_quarter,
        last_quarter,
        keyless_limit: if figi_key.is_some() {
            None
        } else {
            Some(2_000)
        },
        submissions,
        overrides: std::path::Path::new(&config).join("identifier_overrides.csv"),
        // `$QUANT_ROOT/reports`.
        candidates_csv: paths
            .raw
            .with_file_name("reports")
            .join("predecessor_candidates.csv"),
    };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let result = rt.block_on(async {
        let all = run::symbols(&job.eodhd, offline.unwrap_or(today))
            .await
            .map_err(|e| e.to_string())?;
        let list = match &codes {
            Some(want) => all.into_iter().filter(|c| want.contains(&c.code)).collect(),
            None => all,
        };
        run_identity(&job, &lake, offline.unwrap_or(today), Some(list))
            .await
            .map_err(|e| e.to_string())
    });
    quality.write(&lake).map_err(|e| e.to_string())?;
    let s = result?;
    println!(
        "identity: {} codes -> {} securities (ISIN {}, 13(f) CUSIP {}, rename {}, training-only key {}); out of scope {}; unresolved {} (no match {}, ambiguous {})",
        s.codes,
        s.securities,
        s.by_isin,
        s.by_cusip,
        s.by_rename,
        s.by_eod_code,
        s.out_of_scope,
        s.no_match + s.ambiguous,
        s.no_match,
        s.ambiguous
    );
    Ok(())
}

/// EODHD code -> FIGI from `security_spells` (written by J4a).
fn load_figis(lake: &lake::Lake) -> Result<std::collections::BTreeMap<String, String>, String> {
    use arrow::array::AsArray;
    let b = lake
        .read_dataset(
            "security_spells",
            Some(&["figi", "id_type", "value"]),
            &[],
            None,
        )
        .map_err(|e| e.to_string())?;
    let (f, t, v) = (
        b.column(0).as_string::<i32>(),
        b.column(1).as_string::<i32>(),
        b.column(2).as_string::<i32>(),
    );
    Ok((0..b.num_rows())
        .filter(|&i| t.value(i) == "eodhd_code")
        .map(|i| (v.value(i).to_owned(), f.value(i).to_owned()))
        .collect())
}

/// The evening a `latest-<day>` chunk archives: a run before 20:00 ET (a boot catch-up, a retry
/// after midnight) belongs to the previous evening, so that day's 21:00 run still fetches its file.
fn archive_day(t: chrono::DateTime<Utc>) -> NaiveDate {
    (eodhd::eastern(t) - chrono::Duration::hours(20)).date()
}

/// W8: land today's IWF and IWP holdings files, stage them, compact `etf_holdings`.
///
/// Both funds are tried. A fund that is not fetched or does not parse (a 200 HTML page) is
/// reported at the end as an error, after the other fund is compacted; a good file closes that
/// fund's earlier failed days (`Manifest::supersede_failed`). A fatal fetch error (a refusal, a
/// disk error) stops the source, so the funds after it are not tried, but what is staged is still
/// compacted and `data_quality` still written.
fn ishares_snapshot() -> Result<(), String> {
    use ingest::ishares;
    let Setup {
        paths,
        lake,
        manifest,
        quality,
        ..
    } = setup("ishares")?;
    let cal = calendar::Calendar::from_env().map_err(|e| e.to_string())?;
    // Ticker -> FIGI of the security that holds it today (not delisted).
    let figis: std::collections::BTreeMap<String, String> = {
        use arrow::array::AsArray;
        let b = lake
            .read_dataset(
                "security_master",
                Some(&["figi", "ticker", "delisted"]),
                &[],
                None,
            )
            .map_err(|e| e.to_string())?;
        let (f, t, d) = (
            b.column(0).as_string::<i32>(),
            b.column(1).as_string::<i32>(),
            b.column(2).as_boolean(),
        );
        (0..b.num_rows())
            .filter(|&i| !d.value(i))
            .map(|i| (t.value(i).to_owned(), f.value(i).to_owned()))
            .collect()
    };
    let fetcher = Fetcher::new(SourceSpec::ISHARES, "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0 Safari/537.36", manifest.clone(), paths.raw.clone(), quality.clone())
        .map_err(|e| e.to_string())?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let chunk = format!("latest-{}", archive_day(Utc::now()));
    // Both funds are tried; the run fails at the end if either is missing.
    let mut failed: Vec<String> = Vec::new();
    for (etf, id, slug) in ishares::FUNDS {
        let url = ishares::url(*id, slug);
        let r = ingest::infra::fetch::Request {
            entity: etf,
            chunk: &chunk,
            url: &url,
            ext: "csv",
            cost: 1,
            dataset: "etf_holdings",
            empty_is_gone: false,
        };
        if let Err(e) = rt.block_on(fetcher.fetch(&r)) {
            // Fatal (a refusal, a disk error): the source stops, so IWP is not tried after IWF.
            // What is staged is still compacted and the quality rows, the refusal's FAIL row
            // included, still written below.
            failed.push(format!("{etf}: {e}"));
            break;
        }
        let key = ("ishares", *etf, chunk.as_str());
        let Some((path, sha, at)) = manifest.landed(key).map_err(|e| e.to_string())? else {
            failed.push(format!("{etf}: not fetched (see data_quality)"));
            continue;
        };
        let body =
            ingest::infra::landing::read(std::path::Path::new(&path)).map_err(|e| e.to_string())?;
        let snap = match ishares::parse(&body) {
            Ok(snap) => snap,
            Err(why) => {
                let (label, dataset) = (SourceSpec::ISHARES.label, "etf_holdings");
                reject_body(&manifest, &quality, label, dataset, key, &why)
                    .map_err(|e| e.to_string())?;
                failed.push(format!("{etf}: {why}"));
                continue;
            }
        };
        let available_date = cal
            .next_trading_day(snap.snapshot_date)
            .map_err(|e| e.to_string())?;
        let cx = ishares::Context {
            etf,
            available_date,
            fetched_at: at,
            raw_sha256: &sha,
            figis: &figis,
        };
        let batch = ishares::batch(&snap, &cx).map_err(|e| e.to_string())?;
        let unresolved = batch.column(16).null_count();
        ingest::infra::stage::write_stage(
            &paths.stage,
            &manifest,
            "etf_holdings",
            key,
            ishares::PARSE_VERSION,
            &batch,
        )
        .map_err(|e| e.to_string())?;
        // Today's good file closes the earlier days that failed or were interrupted: they are never
        // retried, and G1 would fail on them from now on.
        manifest
            .supersede_failed("ishares", etf, &chunk)
            .map_err(|e| e.to_string())?;
        println!(
            "ishares: {etf} as of {} (usable {available_date}): {} holdings, {unresolved} without FIGI, dropped {:?}",
            snap.snapshot_date,
            batch.num_rows(),
            snap.dropped
        );
    }
    // An archived snapshot keeps the FIGIs it was staged with: re-stage one whose missing tickers
    // security_master now knows, so that G5 and the universe heal after an identity refresh.
    // shortcut: a ticker another issuer has taken since the snapshot resolves to that issuer;
    // check the ticker's dates once security_master keeps ticker history.
    // (ETF, as-of date) -> (ticker -> FIGI held, tickers without a FIGI).
    let mut gaps = std::collections::BTreeMap::<
        _,
        (std::collections::BTreeMap<String, String>, Vec<String>),
    >::new();
    {
        use arrow::array::{Array, AsArray};
        let h = lake
            .read_dataset(
                "etf_holdings",
                Some(&["etf", "snapshot_date", "ticker", "figi"]),
                &[],
                None,
            )
            .map_err(|e| e.to_string())?;
        let (e, d) = (
            h.column(0).as_string::<i32>(),
            h.column(1).as_primitive::<arrow::datatypes::Date32Type>(),
        );
        let (t, f) = (
            h.column(2).as_string::<i32>(),
            h.column(3).as_string::<i32>(),
        );
        for i in 0..h.num_rows() {
            let g = gaps
                .entry((e.value(i).to_owned(), from_days(d.value(i))))
                .or_default();
            if f.is_valid(i) {
                g.0.insert(t.value(i).to_owned(), f.value(i).to_owned());
            } else {
                g.1.push(t.value(i).to_owned());
            }
        }
    }
    for c in manifest.chunks().map_err(|e| e.to_string())? {
        if c.source != "ishares" || c.status != ingest::infra::manifest::Status::Compacted {
            continue;
        }
        let key = ("ishares", c.entity.as_str(), c.chunk.as_str());
        let Some((path, sha, at)) = manifest.landed(key).map_err(|e| e.to_string())? else {
            continue;
        };
        let body =
            ingest::infra::landing::read(std::path::Path::new(&path)).map_err(|e| e.to_string())?;
        let Ok(snap) = ishares::parse(&body) else {
            continue;
        };
        let Some(m) = gaps
            .get(&(c.entity.clone(), snap.snapshot_date))
            .and_then(|(held, missing)| ishares::refill(held, missing, &figis))
        else {
            continue;
        };
        let cx = ishares::Context {
            etf: &c.entity,
            available_date: cal
                .next_trading_day(snap.snapshot_date)
                .map_err(|e| e.to_string())?,
            fetched_at: at,
            raw_sha256: &sha,
            figis: &m,
        };
        let batch = ishares::batch(&snap, &cx).map_err(|e| e.to_string())?;
        ingest::infra::stage::write_stage(
            &paths.stage,
            &manifest,
            "etf_holdings",
            key,
            ishares::PARSE_VERSION,
            &batch,
        )
        .map_err(|e| e.to_string())?;
        println!(
            "ishares: {} {} re-staged with FIGIs found since",
            c.entity, snap.snapshot_date
        );
    }
    let c =
        ingest::infra::stage::compact(&lake, &manifest, &paths.stage, "ishares", "etf_holdings")
            .map_err(|e| e.to_string())?;
    manifest.compacted("ishares").map_err(|e| e.to_string())?;
    quality.write(&lake).map_err(|e| e.to_string())?;
    println!("ishares: compaction {c:?}");
    if failed.is_empty() {
        Ok(())
    } else {
        Err(format!("ishares: not snapshotted: {}", failed.join("; ")))
    }
}

/// W9: land today's Nasdaq Trader symbol directories raw, once a day (`listings::FILES`).
///
/// Nothing is parsed, staged or compacted: the parse into `listings` runs later from the raw
/// files, and G1 counts a `fetched` chunk of this source as kept raw on purpose. Both files are
/// tried. A file that is not fetched or fails `listings::check` (an HTML page, a download cut
/// short) is reported at the end as an error, after the other file is landed; a good file closes
/// that file's earlier failed days (`Manifest::supersede_failed`). A fatal fetch error (a
/// refusal, a disk error) stops the source, so the file after it is not tried, but `data_quality`
/// is still written.
///
/// # Errors
///
/// A setup, manifest, disk or lake error, or a file not archived (one message per file).
fn listings_archive() -> Result<(), String> {
    let Setup {
        paths,
        lake,
        manifest,
        quality,
        ..
    } = setup("listings")?;
    let fetcher = Fetcher::new(
        SourceSpec::NASDAQTRADER,
        "juniquant quant-ingest",
        manifest.clone(),
        paths.raw.clone(),
        quality.clone(),
    )
    .map_err(|e| e.to_string())?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let chunk = format!("latest-{}", archive_day(Utc::now()));
    let failed = rt.block_on(archive_listings(
        &fetcher,
        &manifest,
        &quality,
        &chunk,
        &ingest::listings::FILES,
    ))?;
    quality.write(&lake).map_err(|e| e.to_string())?;
    if failed.is_empty() {
        Ok(())
    } else {
        Err(format!("listings: not archived: {}", failed.join("; ")))
    }
}

/// The loop of [`listings_archive`] over `files` (`(kind, url)`), so that a test can serve them:
/// one message per file that is not archived.
///
/// # Errors
///
/// A manifest or disk error only.
async fn archive_listings(
    fetcher: &Fetcher,
    manifest: &Manifest,
    quality: &QualityLog,
    chunk: &str,
    files: &[(&str, &str)],
) -> Result<Vec<String>, String> {
    const DATASET: &str = "listings";
    let mut failed = Vec::new();
    for &(kind, url) in files {
        let r = ingest::infra::fetch::Request {
            entity: kind,
            chunk,
            url,
            ext: "txt",
            cost: 1,
            dataset: DATASET,
            empty_is_gone: false,
        };
        if let Err(e) = fetcher.fetch(&r).await {
            // Fatal (a refusal, a disk error): the source stops, so otherlisted is not tried
            // after nasdaqlisted. The FAIL row is in the log for the caller to write.
            failed.push(format!("{kind}: {e}"));
            break;
        }
        let key = (fetcher.spec.id, kind, chunk);
        let Some((path, ..)) = manifest.landed(key).map_err(|e| e.to_string())? else {
            failed.push(format!("{kind}: not fetched (see data_quality)"));
            continue;
        };
        let body =
            ingest::infra::landing::read(std::path::Path::new(&path)).map_err(|e| e.to_string())?;
        match ingest::listings::check(kind, &body) {
            Ok(created) => {
                // Today's good file closes the earlier days that failed or were interrupted: they
                // are never retried, and G1 would fail on them from now on.
                manifest
                    .supersede_failed(fetcher.spec.id, kind, chunk)
                    .map_err(|e| e.to_string())?;
                println!(
                    "listings: {kind} created {}, {} bytes",
                    created.format("%Y-%m-%d %H:%M"),
                    body.len()
                );
            }
            Err(why) => {
                reject_body(manifest, quality, fetcher.spec.label, DATASET, key, &why)
                    .map_err(|e| e.to_string())?;
                failed.push(format!("{kind}: {why}"));
            }
        }
    }
    Ok(failed)
}

/// A parser (`ishares::parse`, `listings::check`) rejected a body the fetcher landed as data (any
/// non-empty 200 is), an HTML page say. The chunk goes back to `failed`, so a re-run fetches it
/// again and the gates that read bodies skip it (G5 reads `compacted` chunks only, G1 fails on it
/// until a later good day supersedes it), and `data_quality` gets a FAIL row in place of the
/// fetcher's OK row.
///
/// # Errors
///
/// SQLite errors.
fn reject_body(
    manifest: &Manifest,
    quality: &QualityLog,
    label: &'static str,
    dataset: &str,
    key: ingest::infra::manifest::Key<'_>,
    why: &str,
) -> Result<(), rusqlite::Error> {
    use ingest::infra::quality::{Level, Row};
    manifest.failed(key, Some(200), why)?;
    quality.replace(Row {
        source: label,
        dataset: dataset.to_owned(),
        entity: key.1.to_owned(),
        chunk: key.2.to_owned(),
        level: Level::Fail,
        attempts: 1,
        notes: Some(why.to_owned()),
    });
    Ok(())
}

/// The SEC fetcher: `User-Agent` with the contact email (`SOURCES.md` SEC EDGAR).
fn sec_fetcher(s: &Setup, spec: SourceSpec) -> Result<Fetcher, String> {
    let email = std::env::var("SEC_EDGAR_EMAIL")
        .ok()
        .filter(|e| !e.is_empty())
        .ok_or("SEC_EDGAR_EMAIL is not set")?;
    Fetcher::new(
        spec,
        &format!("juniquant research {email}"),
        s.manifest.clone(),
        s.paths.raw.clone(),
        s.quality.clone(),
    )
    .map_err(|e| e.to_string())
}

/// J2: land `submissions.zip`, `companyfacts.zip` and the quarterly `form.idx` files.
fn edgar_fetch() -> Result<(), String> {
    let s = setup("edgar")?;
    let sec = sec_fetcher(&s, SourceSpec::SEC_BULK)?;
    let first = (s.ctx.from.year(), (s.ctx.from.month() - 1) / 3 + 1);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let result = rt.block_on(ingest::edgar::fetch(&sec, s.today, first));
    s.quality.write(&s.lake).map_err(|e| e.to_string())?;
    let out = result.map_err(|e| e.to_string())?;
    let failed: Vec<_> = out
        .iter()
        .filter(|(_, o)| matches!(o, ingest::infra::fetch::Outcome::Failed(_)))
        .collect();
    println!(
        "edgar: {} chunks ({} skipped as already landed), {} failed {failed:?}",
        out.len(),
        out.values()
            .filter(|o| matches!(o, ingest::infra::fetch::Outcome::Skipped))
            .count(),
        failed.len()
    );
    if failed.is_empty() {
        Ok(())
    } else {
        Err("some chunks failed (re-run resumes)".into())
    }
}

/// J7: `fundamentals` from the latest landed zips, for the CIKs of `security_master`.
fn edgar_fundamentals() -> Result<(), String> {
    use ingest::edgar;
    use ingest::infra::quality::{Level, Row};
    let s = setup("fundamentals")?;
    let by_cik = filer_securities(&s.lake)?;
    let latest = |entity: &str| latest_zip(&s, entity);
    let (chunk, facts_path) = latest("companyfacts_zip")?;
    let (subs_chunk, subs_path) = latest("submissions_zip")?;
    println!(
        "fundamentals: {} CIKs, companyfacts {chunk}, submissions {subs_chunk}",
        by_cik.len()
    );
    let open = |p: &std::path::Path| edgar::open(p).map_err(|e| format!("{}: {e}", p.display()));
    let built = edgar::build(
        &mut open(&subs_path)?,
        &mut open(&facts_path)?,
        &by_cik,
        s.today,
    )
    .map_err(|e| e.to_string())?;
    let key = ("sec_bulk", "companyfacts_zip", chunk.as_str());
    ingest::infra::stage::write_stage(
        &s.paths.stage,
        &s.manifest,
        "fundamentals",
        key,
        edgar::facts::PARSE_VERSION,
        &built.batch,
    )
    .map_err(|e| e.to_string())?;
    let compacted = ingest::infra::stage::compact_sources(
        &s.lake,
        &s.manifest,
        &s.paths.stage,
        EDGAR_SOURCES,
        "fundamentals",
    )
    .map_err(|e| e.to_string())?;
    s.manifest
        .compacted("sec_bulk")
        .map_err(|e| e.to_string())?;
    let notes = format!(
        "{} rows; {} of {} CIKs with rows; dropped: {:?}",
        built.batch.num_rows(),
        built.with_rows,
        by_cik.len(),
        built.dropped
    );
    let row = |entity: String, level, notes: String| Row {
        source: "SEC",
        dataset: "fundamentals".into(),
        entity,
        chunk: chunk.clone(),
        level,
        attempts: 1,
        notes: Some(notes),
    };
    s.quality
        .push(row("companyfacts_zip".into(), Level::Ok, notes.clone()));
    for cik in &built.no_submissions {
        s.quality.push(row(
            cik.clone(),
            Level::Warn,
            "CIK not in submissions.zip".into(),
        ));
    }
    for cik in &built.no_rows {
        s.quality.push(row(
            cik.clone(),
            Level::Warn,
            "10-K/10-Q filed since 2011-07-01 but no fundamentals row (no XBRL facts)".into(),
        ));
    }
    s.quality.write(&s.lake).map_err(|e| e.to_string())?;
    println!(
        "fundamentals: {notes}; {} CIKs not in submissions, {} without rows since 2011-07; compaction {compacted:?}",
        built.no_submissions.len(),
        built.no_rows.len()
    );
    Ok(())
}

/// J4: `security_master.sic` from the latest submissions zip, `sic_asof` its landing date. A
/// changed code is logged (`data_quality` WARN), never back-dated (`UNIVERSE.md` §6).
fn edgar_sic() -> Result<(), String> {
    use ingest::identity::{sic_by_cik, with_sic};
    use ingest::infra::quality::{Level, Row};
    let s = setup("security-master")?;
    let (chunk, subs_path) = latest_zip(&s, "submissions_zip")?;
    let asof =
        NaiveDate::parse_from_str(&chunk, "%Y-%m-%d").map_err(|e| format!("{chunk}: {e}"))?;
    let mut subs =
        ingest::edgar::open(&subs_path).map_err(|e| format!("{}: {e}", subs_path.display()))?;
    let master = s
        .lake
        .read_dataset("security_master", None, &[], None)
        .map_err(|e| e.to_string())?;
    let old = sic_by_cik(&master);
    let (mut sic, mut missing) = (std::collections::BTreeMap::new(), 0usize);
    for cik in filer_securities(&s.lake)?.keys() {
        match ingest::edgar::filer_sic(&mut subs, cik).map_err(|e| e.to_string())? {
            Some((code, desc)) => {
                if let Some((was, _, _)) = old.get(cik).filter(|o| o.0 != code) {
                    s.quality.push(Row {
                        source: "SEC",
                        dataset: "security_master".into(),
                        entity: cik.clone(),
                        chunk: chunk.clone(),
                        level: Level::Warn,
                        attempts: 1,
                        notes: Some(format!("sic changed {was:?} -> {code:?}")),
                    });
                }
                sic.insert(cik.clone(), (code, desc, Some(asof)));
            }
            None => missing += 1,
        }
    }
    let out = with_sic(&master, &sic).map_err(|e| e.to_string())?;
    let with = sic.values().filter(|v| v.0.is_some()).count();
    let notes = format!(
        "{with} of {} CIKs with a SIC; {missing} not in the zip",
        sic.len() + missing
    );
    s.quality.push(Row {
        source: "SEC",
        dataset: "security_master".into(),
        entity: "submissions_zip".into(),
        chunk,
        level: Level::Ok,
        attempts: 1,
        notes: Some(notes.clone()),
    });
    s.lake
        .write_dataset("security_master", &out, lake::Mode::Replace)
        .map_err(|e| e.to_string())?;
    s.quality.write(&s.lake).map_err(|e| e.to_string())?;
    println!("security_master: {notes}");
    Ok(())
}

/// J6: `delistings` alone, rebuilt from `filing_events` and `prices` (after a price change).
fn edgar_delistings() -> Result<(), String> {
    let s = setup("delistings")?;
    let notes = write_delistings(&s)?;
    s.quality.write(&s.lake).map_err(|e| e.to_string())?;
    println!("delistings: {notes}");
    Ok(())
}

/// J6: `filing_events` from the latest submissions zip for the CIKs of `security_master`,
/// then `delistings` rebuilt from them.
fn edgar_events() -> Result<(), String> {
    use ingest::edgar::{self, events};
    use ingest::infra::quality::{Level, Row};
    let s = setup("filing-events")?;
    let by_cik = filer_securities(&s.lake)?;
    let (chunk, subs_path) = latest_zip(&s, "submissions_zip")?;
    let mut subs = edgar::open(&subs_path).map_err(|e| format!("{}: {e}", subs_path.display()))?;
    let (mut per_cik, mut missing, mut future) = (Vec::new(), 0usize, 0usize);
    for cik in by_cik.keys() {
        let Some(filings) = edgar::filer_filings(&mut subs, cik).map_err(|e| e.to_string())? else {
            missing += 1;
            continue;
        };
        let (ev, f) = events::events(&filings, s.today);
        future += f;
        per_cik.push((cik.as_str(), ev));
    }
    let rows: Vec<_> = per_cik
        .iter()
        .flat_map(|(cik, ev)| {
            let secs = by_cik.get(*cik).map(Vec::as_slice).unwrap_or_default();
            secs.iter().flat_map(move |sec| {
                ev.iter()
                    .filter(move |e| sec.owns(e.filing_date))
                    .map(move |e| (*cik, sec, e))
            })
        })
        .collect();
    let batch = events::batch(&rows).map_err(|e| e.to_string())?;
    ingest::infra::stage::write_stage(
        &s.paths.stage,
        &s.manifest,
        "filing_events",
        ("sec_bulk", "submissions_zip", &chunk),
        events::PARSE_VERSION,
        &batch,
    )
    .map_err(|e| e.to_string())?;
    let compacted = ingest::infra::stage::compact_sources(
        &s.lake,
        &s.manifest,
        &s.paths.stage,
        EDGAR_SOURCES,
        "filing_events",
    )
    .map_err(|e| e.to_string())?;
    s.manifest
        .compacted("sec_bulk")
        .map_err(|e| e.to_string())?;
    // Gate G8: an 8-K since the start with no items.
    let (eight_ks, no_items) = per_cik
        .iter()
        .flat_map(|(_, ev)| ev)
        .filter(|e| e.form.starts_with("8-K") && e.filing_date >= s.ctx.from)
        .fold(
            (Default::default(), 0usize),
            |(mut acc, n): (std::collections::BTreeSet<&str>, usize), e| {
                let new = acc.insert(e.accession.as_str());
                (acc, n + usize::from(new && e.item == "-"))
            },
        );
    let share = no_items as f64 / eight_ks.len().max(1) as f64;
    let notes = format!(
        "{} rows; {} of {} CIKs in the zip; {no_items} of {} 8-Ks since {} without items ({:.2}%); {future} future filings dropped",
        batch.num_rows(),
        per_cik.len(),
        by_cik.len(),
        eight_ks.len(),
        s.ctx.from,
        share * 100.0
    );
    s.quality.push(Row {
        source: "SEC",
        dataset: "filing_events".into(),
        entity: "submissions_zip".into(),
        chunk: chunk.clone(),
        level: if share > 0.01 { Level::Warn } else { Level::Ok },
        attempts: 1,
        notes: Some(notes.clone()),
    });
    let delisted = write_delistings(&s);
    s.quality.write(&s.lake).map_err(|e| e.to_string())?;
    println!("filing_events: {notes}; {missing} CIKs not in the zip; compaction {compacted:?}");
    println!("delistings: {}", delisted?);
    Ok(())
}

fn from_days(v: i32) -> NaiveDate {
    NaiveDate::default() + chrono::Duration::days(i64::from(v))
}

/// Last price date per FIGI, one year of `prices` at a time.
fn last_prices(s: &Setup) -> Result<std::collections::HashMap<String, NaiveDate>, String> {
    use arrow::array::AsArray;
    use arrow::datatypes::Date32Type;
    let mut last: std::collections::HashMap<String, NaiveDate> = Default::default();
    for y in s.ctx.from.year()..=s.today.year() {
        let (Some(a), Some(z)) = (
            NaiveDate::from_ymd_opt(y, 1, 1),
            NaiveDate::from_ymd_opt(y, 12, 31),
        ) else {
            continue;
        };
        let p = s
            .lake
            .read_dataset("prices", Some(&["figi", "date"]), &[], Some((a, z)))
            .map_err(|e| e.to_string())?;
        let (f, d) = (
            p.column(0).as_string::<i32>(),
            p.column(1).as_primitive::<Date32Type>(),
        );
        for i in 0..p.num_rows() {
            let d = from_days(d.value(i));
            last.entry(f.value(i).to_owned())
                .and_modify(|x| *x = (*x).max(d))
                .or_insert(d);
        }
    }
    Ok(last)
}

/// Every `prices` row as a G2 [`ingest::gates::Bar`], sorted by `(sec, date)`, and the FIGI of
/// each `sec`; read a year at a time (about 1.4 GB for 25M rows).
fn price_bars(s: &Setup) -> Result<(Vec<ingest::gates::Bar>, Vec<String>), String> {
    use arrow::array::{Array, AsArray};
    use arrow::datatypes::{Date32Type, Float64Type, Int64Type};
    let (mut bars, mut names) = (Vec::new(), Vec::new());
    let mut index: std::collections::HashMap<String, u32> = Default::default();
    for y in s.ctx.from.year()..=s.today.year() {
        let (Some(a), Some(z)) = (
            NaiveDate::from_ymd_opt(y, 1, 1),
            NaiveDate::from_ymd_opt(y, 12, 31),
        ) else {
            continue;
        };
        let p = s
            .lake
            .read_dataset(
                "prices",
                Some(&[
                    "figi",
                    "date",
                    "open",
                    "high",
                    "low",
                    "close",
                    "volume",
                    "adj_close_vendor",
                ]),
                &[],
                Some((a, z)),
            )
            .map_err(|e| e.to_string())?;
        let f = p.column(0).as_string::<i32>();
        let d = p.column(1).as_primitive::<Date32Type>();
        let px = |c: usize| p.column(c).as_primitive::<Float64Type>();
        let (o, h, l, c, adj) = (px(2), px(3), px(4), px(5), px(7));
        let v = p.column(6).as_primitive::<Int64Type>();
        let num =
            |a: &arrow::array::Float64Array, i| if a.is_valid(i) { a.value(i) } else { f64::NAN };
        for i in 0..p.num_rows() {
            let sec = match index.get(f.value(i)) {
                Some(&k) => k,
                None => {
                    let k = u32::try_from(names.len()).map_err(|e| e.to_string())?;
                    names.push(f.value(i).to_owned());
                    index.insert(f.value(i).to_owned(), k);
                    k
                }
            };
            bars.push(ingest::gates::Bar {
                sec,
                date: from_days(d.value(i)),
                open: num(o, i),
                high: num(h, i),
                low: num(l, i),
                close: num(c, i),
                volume: if v.is_valid(i) { v.value(i) } else { -1 },
                adj: num(adj, i),
            });
        }
    }
    bars.sort_unstable_by_key(|b| (b.sec, b.date));
    Ok((bars, names))
}

/// Index of each FIGI in `names`.
fn sec_index(names: &[String]) -> std::collections::HashMap<&str, u32> {
    names
        .iter()
        .enumerate()
        .filter_map(|(i, n)| Some((n.as_str(), u32::try_from(i).ok()?)))
        .collect()
}

/// `(ex_date, value)` of a `splits` or `dividends` column per security index, sorted.
fn sec_events(
    s: &Setup,
    index: &std::collections::HashMap<&str, u32>,
    dataset: &str,
    value: &str,
) -> Result<ingest::gates::Events, String> {
    use arrow::array::AsArray;
    use arrow::datatypes::{Date32Type, Float64Type};
    let b = s
        .lake
        .read_dataset(dataset, Some(&["figi", "ex_date", value]), &[], None)
        .map_err(|e| e.to_string())?;
    let (f, d, v) = (
        b.column(0).as_string::<i32>(),
        b.column(1).as_primitive::<Date32Type>(),
        b.column(2).as_primitive::<Float64Type>(),
    );
    let mut out = ingest::gates::Events::new();
    for i in 0..b.num_rows() {
        if let Some(&sec) = index.get(f.value(i)) {
            out.entry(sec)
                .or_default()
                .push((from_days(d.value(i)), v.value(i)));
        }
    }
    out.values_mut().for_each(|v| v.sort_by_key(|x| x.0));
    Ok(out)
}

/// What G2 classifies ten-fold jumps with: the eligible rows of the last
/// `universe`, the filer's `filing_events` dates (8-K Item 5.03 apart), shares outstanding, and the owner reviews in
/// `$QUANT_CONFIG/price_reviews.toml` (optional; an unknown FIGI there is an error).
fn jump_context(
    s: &Setup,
    index: &std::collections::HashMap<&str, u32>,
) -> Result<ingest::gates::JumpContext, String> {
    use arrow::array::{Array, AsArray, Date32Array};
    use arrow::datatypes::{Date32Type, Float64Type};
    let mut cx = ingest::gates::JumpContext::default();
    let read = |d: &str, cols: &[&str]| {
        s.lake
            .read_dataset(d, Some(cols), &[], None)
            .map_err(|e| e.to_string())
    };
    let date = |a: &Date32Array, i: usize| a.is_valid(i).then(|| from_days(a.value(i)));
    let u = read("universe", &["figi", "date", "eligible"])?;
    let (f, d, e) = (
        u.column(0).as_string::<i32>(),
        u.column(1).as_primitive::<Date32Type>(),
        u.column(2).as_boolean(),
    );
    let mut eligible: std::collections::HashMap<u32, Vec<NaiveDate>> = Default::default();
    for i in (0..u.num_rows()).filter(|&i| e.value(i)) {
        if let Some(&sec) = index.get(f.value(i)) {
            eligible.entry(sec).or_default().push(from_days(d.value(i)));
        }
    }
    // shortcut: the last universe already excludes the rows G2 rejected, so a jump next to a
    // rejected span of an otherwise eligible security is WARN; recompute eligibility if one shows.
    if u.num_rows() > 0 {
        eligible.values_mut().for_each(|v| v.sort_unstable());
        cx.eligible = Some(eligible);
    }
    let ev = read("filing_events", &["figi", "item", "filing_date"])?;
    let (f, item, fd) = (
        ev.column(0).as_string::<i32>(),
        ev.column(1).as_string::<i32>(),
        ev.column(2).as_primitive::<Date32Type>(),
    );
    for i in 0..ev.num_rows() {
        if let (Some(&sec), Some(x)) = (index.get(f.value(i)), date(fd, i)) {
            cx.filed.entry(sec).or_default().push(x);
            if item.value(i) == "5.03" {
                cx.item503.entry(sec).or_default().push(x);
            }
        }
    }
    for v in cx.item503.values_mut().chain(cx.filed.values_mut()) {
        v.sort_unstable();
        v.dedup();
    }
    let fu = read(
        "fundamentals",
        &["figi", "filing_date", "shares_outstanding"],
    )?;
    let (f, fd) = (
        fu.column(0).as_string::<i32>(),
        fu.column(1).as_primitive::<Date32Type>(),
    );
    let sh = fu.column(2).as_primitive::<Float64Type>();
    for i in (0..fu.num_rows()).filter(|&i| sh.is_valid(i)) {
        if let (Some(&sec), Some(x)) = (index.get(f.value(i)), date(fd, i)) {
            cx.shares.entry(sec).or_default().push((x, sh.value(i)));
        }
    }
    cx.shares.values_mut().for_each(|v| v.sort_by_key(|x| x.0));
    let dir = std::env::var(calendar::ENV_QUANT_CONFIG).map_err(|_| "QUANT_CONFIG is not set")?;
    let path = std::path::Path::new(&dir).join("price_reviews.toml");
    if !path.exists() {
        return Ok(cx);
    }
    let bad = |e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
    let t: toml::Table = std::fs::read_to_string(&path)
        .map_err(|e| bad(&e))?
        .parse()
        .map_err(|e| bad(&e))?;
    apply_reviews(&t, index, &mut cx).map_err(|e| bad(&e))?;
    Ok(cx)
}

/// Applies the entries of `price_reviews.toml` (`t`) to `cx`: `[[accept]]` (a ten-fold jump or a
/// mismatch day), `[[exclude]]`, `[[drop_dividend]]` and `[[distribution]]`
/// (`QUALITY-GATES.md` G2). `index` maps a FIGI to its security index.
///
/// # Errors
/// A top-level key other than the four tables, or one of them that is not an array of tables; an
/// entry without a string field it needs, a date that does not parse, a FIGI without prices, or a
/// `ratio` that is not a positive finite number.
fn apply_reviews(
    t: &toml::Table,
    index: &std::collections::HashMap<&str, u32>,
    cx: &mut ingest::gates::JumpContext,
) -> Result<(), String> {
    if let Some((k, _)) = t.iter().find(|(k, v)| {
        !["accept", "exclude", "drop_dividend", "distribution"].contains(&k.as_str())
            || !v.is_array()
    }) {
        return Err(format!(
            "`{k}` is not one of the [[accept]], [[exclude]], [[drop_dividend]] and [[distribution]] tables"
        ));
    }
    let entries = |key: &str| {
        t.get(key)
            .and_then(toml::Value::as_array)
            .into_iter()
            .flatten()
    };
    let field = |e: &toml::Value, k: &str| -> Result<String, String> {
        e.get(k)
            .and_then(toml::Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| format!("an entry has no string `{k}`"))
    };
    let day = |e: &toml::Value, k: &str| {
        let v = field(e, k)?;
        NaiveDate::parse_from_str(&v, "%Y-%m-%d").map_err(|x| format!("{v}: {x}"))
    };
    let sec = |e: &toml::Value| {
        let figi = field(e, "figi")?;
        index
            .get(figi.as_str())
            .copied()
            .ok_or_else(|| format!("{figi} has no prices"))
    };
    for e in entries("accept") {
        let (sec, date) = (sec(e)?, day(e, "date")?);
        cx.accepted.insert((sec, date));
        cx.reviews.entry(sec).or_default().accepted.insert(date);
    }
    for e in entries("exclude") {
        cx.excluded
            .entry(sec(e)?)
            .or_default()
            .push((day(e, "from")?, day(e, "to")?));
    }
    for e in entries("drop_dividend") {
        let (sec, date) = (sec(e)?, day(e, "date")?);
        cx.reviews
            .entry(sec)
            .or_default()
            .drop_dividend
            .insert(date);
    }
    for e in entries("distribution") {
        let (sec, date) = (sec(e)?, day(e, "date")?);
        // TOML reads `ratio = 2` as an integer.
        let ratio = e
            .get("ratio")
            .and_then(|v| v.as_float().or_else(|| v.as_integer().map(|i| i as f64)))
            .filter(|r| r.is_finite() && *r > 0.0)
            .ok_or_else(|| {
                format!(
                    "the distribution of {} on {date} has no positive finite `ratio`",
                    field(e, "figi").unwrap_or_default()
                )
            })?;
        cx.reviews
            .entry(sec)
            .or_default()
            .distribution
            .push((date, ratio));
    }
    Ok(())
}

/// `delistings` rebuilt in full from the lake's `filing_events` (the delisting forms and
/// items only) and each security's prices: the last price date, and D0 drops a form the
/// prices outlive (`SURVIVORSHIP.md` §3).
fn write_delistings(s: &Setup) -> Result<String, String> {
    use arrow::array::AsArray;
    use arrow::datatypes::Date32Type;
    use ingest::edgar::{Security, events};
    use ingest::infra::quality::{Level, Row};
    let b = s
        .lake
        .read_dataset(
            "filing_events",
            Some(&[
                "figi",
                "ticker",
                "cik",
                "accession",
                "item",
                "form_type",
                "filing_date",
            ]),
            &[],
            None,
        )
        .map_err(|e| e.to_string())?;
    let col = |i: usize| b.column(i).as_string::<i32>();
    let (figi, ticker, cik, acc, item, form) = (col(0), col(1), col(2), col(3), col(4), col(5));
    let fd = b.column(6).as_primitive::<Date32Type>();
    let wanted = [
        "delisting_filing",
        "deregistration",
        "bankruptcy",
        "acquisition_completed",
        "change_in_control",
        "delisting_notice",
    ];
    let mut by_figi: std::collections::BTreeMap<&str, (&str, Security, Vec<events::Event>)> =
        Default::default();
    for i in 0..b.num_rows() {
        let event_type = events::event_type(form.value(i), item.value(i));
        if !wanted.contains(&event_type) {
            continue;
        }
        by_figi
            .entry(figi.value(i))
            .or_insert_with(|| {
                (
                    cik.value(i),
                    Security {
                        figi: figi.value(i).to_owned(),
                        ticker: ticker.value(i).to_owned(),
                        valid_to: None,
                    },
                    Vec::new(),
                )
            })
            .2
            .push(events::Event {
                accession: acc.value(i).to_owned(),
                item: item.value(i).to_owned(),
                form: form.value(i).to_owned(),
                filing_date: from_days(fd.value(i)),
                acceptance: None,
                event_type,
            });
    }
    let (bars, names) = price_bars(s)?;
    let index = sec_index(&names);
    let splits = sec_events(s, &index, "splits", "ratio")?;
    let series: std::collections::HashMap<u32, &[ingest::gates::Bar]> = bars
        .chunk_by(|a, b| a.sec == b.sec)
        .filter_map(|c| Some((c.first()?.sec, c)))
        .collect();
    let mut outlived: std::collections::BTreeMap<&str, usize> = Default::default();
    let rows: Vec<_> = by_figi
        .iter()
        .filter_map(|(f, (cik, sec, ev))| {
            let bars = index
                .get(f)
                .and_then(|i| series.get(i))
                .copied()
                .unwrap_or_default();
            let d = events::classify(ev, bars.last().map(|b| b.date))?;
            let sp = index
                .get(f)
                .and_then(|i| splits.get(i))
                .map(Vec::as_slice)
                .unwrap_or_default();
            let jumps: Vec<usize> = ingest::gates::ten_fold_jumps(bars, sp)
                .into_iter()
                .map(|j| j.0)
                .collect();
            if d.form25
                .or(d.form15)
                .is_some_and(|a| events::outlived(bars, a, &jumps))
            {
                *outlived.entry(d.class).or_default() += 1;
                return None;
            }
            Some((*cik, sec, d))
        })
        .collect();
    let batch = events::delisting_batch(&rows, Utc::now()).map_err(|e| e.to_string())?;
    s.lake
        .write_dataset("delistings", &batch, lake::Mode::Replace)
        .map_err(|e| e.to_string())?;
    let mut by_rule: std::collections::BTreeMap<&str, usize> = Default::default();
    for (_, _, d) in &rows {
        *by_rule.entry(d.rule).or_default() += 1;
    }
    let notes = format!(
        "{} rows from {} securities with delisting evidence; by rule {by_rule:?}; dropped by D0 (prices outlive the form) {outlived:?}",
        rows.len(),
        by_figi.len()
    );
    s.quality.push(Row {
        source: "SEC",
        dataset: "delistings".into(),
        entity: "all".into(),
        chunk: s.today.to_string(),
        level: Level::Ok,
        attempts: 1,
        notes: Some(notes.clone()),
    });
    Ok(notes)
}

/// The Rust gates of `QUALITY-GATES.md` §2 (G4 is Julia's `preflight()`): `data_quality` rows
/// with `source = Gate`, an aggregate per sub-check and one row per offender. Exits non-zero
/// when a HARD check fails or cannot run.
fn gates(rest: &[&str]) -> Result<(), String> {
    use std::collections::{HashMap, HashSet};

    use arrow::array::{Array, AsArray, StringArray};
    use arrow::datatypes::{Date32Type, Float64Type, TimestampNanosecondType};
    use ingest::gates::{self, FilingRow, Outcome};
    use ingest::infra::quality::{Check, Level, Row};
    const GATES: [&str; 9] = ["g0", "g1", "g2", "g3", "g5", "g6", "g7", "g8", "g9"];
    if let Some(g) = rest.iter().find(|g| !GATES.contains(g)) {
        return Err(format!("unknown gate {g}; usage: {GATES_USAGE}"));
    }
    let want = |g: &str| rest.is_empty() || rest.contains(&g);
    let (g7, g8) = (want("g7"), want("g8"));
    let s = setup("gates")?;
    let e = |e: lake::LakeError| e.to_string();
    let filers = filer_securities(&s.lake)?;
    let ciks: HashSet<String> = filers.keys().cloned().collect();
    let mut results: Vec<(&'static str, &'static str, Outcome)> = Vec::new();
    // G8 `edgar_survivorship`: `(year, matched, total)`, written after the aggregates.
    let mut survivorship_years = Vec::new();
    if want("g1") {
        for o in gate_g1(&s)? {
            results.push(("G1", "manifest", o));
        }
    }
    let cal = calendar::Calendar::from_env().map_err(|e| e.to_string())?;
    let eligible = if want("g3") || want("g5") || want("g6") {
        eligible_summary(&s)?
    } else {
        EligibleSummary::default()
    };
    if want("g5") {
        for o in gate_g5(&s, &cal, &eligible)? {
            results.push(("G5", "etf_holdings", o));
        }
    }
    if want("g6") {
        let panel = eligible
            .per_date
            .iter()
            .find(|(_, n)| **n >= 50)
            .map(|(d, _)| *d);
        let days = match (panel, eligible.per_date.keys().next_back()) {
            (Some(a), Some(&z)) => trading_days(&cal, a, z),
            _ => Vec::new(),
        };
        for o in gate_g6(&s, &days, eligible.end.unwrap_or(s.today))? {
            results.push(("G6", "macro", o));
        }
    }
    if want("g9") {
        for o in gate_g9(&s, &cal)? {
            results.push(("G9", "manifest", o));
        }
    }
    if want("g0") || want("g2") || want("g3") {
        let (bars, names) = price_bars(&s)?;
        if want("g3") {
            let index = sec_index(&names);
            let years: HashSet<(u32, i32)> = eligible
                .years
                .iter()
                .filter_map(|(f, ys)| Some((*index.get(f.as_str())?, ys)))
                .flat_map(|(sec, ys)| ys.iter().map(move |y| (sec, *y)))
                .collect();
            let end = bars.iter().map(|b| b.date).max().unwrap_or(s.today);
            let tdays = trading_days(&cal, s.ctx.from, end);
            for o in gates::completeness(&bars, &names, &years, &tdays) {
                results.push(("G3", "prices", o));
            }
        }
        if want("g0") {
            let m = s
                .lake
                .read_dataset("security_master", Some(&["figi", "ticker"]), &[], None)
                .map_err(e)?;
            let (f, t) = (
                m.column(0).as_string::<i32>(),
                m.column(1).as_string::<i32>(),
            );
            let spy = (0..m.num_rows())
                .find(|&i| t.value(i) == "SPY")
                .and_then(|i| names.iter().position(|n| n == f.value(i)))
                .and_then(|p| u32::try_from(p).ok());
            let dates: std::collections::BTreeSet<NaiveDate> = bars
                .iter()
                .filter(|b| Some(b.sec) == spy)
                .map(|b| b.date)
                .collect();
            let end = bars.iter().map(|b| b.date).max().unwrap_or(s.today);
            results.push((
                "G0",
                "prices",
                gates::calendar_match(&cal, &dates, s.ctx.from, end),
            ));
        }
        if want("g2") {
            let index = sec_index(&names);
            let splits = sec_events(&s, &index, "splits", "ratio")?;
            let divs = sec_events(&s, &index, "dividends", "amount")?;
            let cx = jump_context(&s, &index)?;
            for o in gates::price_sanity(&bars, &names, &splits, &divs, &cx) {
                results.push(("G2", "prices", o));
            }
        }
    }
    // The landed quarterly form index, read once. G7 checks its 10-K/10-Q from 2011-07; G8 also
    // needs the Form 25 and the reports back to 2005 (the audit's look-back from 2006-06-01).
    let (mut lines, mut unlanded) = (Vec::new(), Vec::new());
    if g7 || g8 {
        for (y, q) in ingest::edgar::quarters(if g8 { (2005, 1) } else { (2011, 3) }, s.today) {
            let chunk = format!("{y}q{q}");
            match s
                .manifest
                .landed(("sec_bulk", "form_idx", &chunk))
                .map_err(|e| e.to_string())?
            {
                Some((p, _, _)) => {
                    let body = ingest::infra::landing::read(std::path::Path::new(&p))
                        .map_err(|e| e.to_string())?;
                    lines.extend(ingest::edgar::index_lines(
                        &body,
                        &["10-K", "10-Q", "25", "25-NSE"],
                    ));
                }
                None => unlanded.push(chunk),
            }
        }
    }
    if g7 {
        let b = s
            .lake
            .read_dataset(
                "fundamentals",
                Some(&[
                    "figi",
                    "accession",
                    "filing_date",
                    "period_end",
                    "form_type",
                    "fiscal_period",
                    "acceptance_datetime",
                    "amends_accession",
                    "revenue_ttm",
                    "tag_used",
                    "revenues",
                ]),
                &[],
                None,
            )
            .map_err(e)?;
        let st = |i: usize| b.column(i).as_string::<i32>();
        let (figi, acc, form, fp, amends, tags) = (st(0), st(1), st(4), st(5), st(7), st(9));
        let (fd, pe) = (
            b.column(2).as_primitive::<Date32Type>(),
            b.column(3).as_primitive::<Date32Type>(),
        );
        let at = b.column(6).as_primitive::<TimestampNanosecondType>();
        let rev = b.column(8).as_primitive::<Float64Type>();
        let quarter = b.column(10).as_primitive::<Float64Type>();
        let opt = |a: &StringArray, i: usize| a.is_valid(i).then(|| a.value(i).to_owned());
        let rows: Vec<FilingRow> = (0..b.num_rows())
            .map(|i| FilingRow {
                figi: figi.value(i).to_owned(),
                accession: acc.value(i).to_owned(),
                filing_date: fd.is_valid(i).then(|| from_days(fd.value(i))),
                period_end: pe.is_valid(i).then(|| from_days(pe.value(i))),
                form: form.value(i).to_owned(),
                fiscal_period: opt(fp, i),
                acceptance_et: at.is_valid(i).then(|| {
                    eodhd::eastern(chrono::DateTime::from_timestamp_nanos(at.value(i))).date()
                }),
                amends: opt(amends, i),
                revenues: quarter.is_valid(i).then(|| quarter.value(i)),
                revenue_ttm: rev.is_valid(i).then(|| rev.value(i)),
                revenue_tag: opt(tags, i).and_then(|t| {
                    serde_json::from_str::<serde_json::Value>(&t)
                        .ok()?
                        .get("revenues")?
                        .as_str()
                        .map(str::to_owned)
                }),
            })
            .collect();
        let u = s
            .lake
            .read_dataset(
                "universe",
                Some(&["date", "figi", "cik", "eligible"]),
                &[],
                None,
            )
            .map_err(e)?;
        let (ud, uf, uc, ue) = (
            u.column(0).as_primitive::<Date32Type>(),
            u.column(1).as_string::<i32>(),
            u.column(2).as_string::<i32>(),
            u.column(3).as_boolean(),
        );
        let eligible: Vec<usize> = (0..u.num_rows()).filter(|&i| ue.value(i)).collect();
        let pairs: Vec<_> = eligible
            .iter()
            .map(|&i| (from_days(ud.value(i)), uf.value(i).to_owned()))
            .collect();
        // shortcut: without a universe, the index check uses every CIK of security_master (a
        // superset); it narrows to eligible universe CIKs once J9 writes `universe`.
        let index_ciks: HashSet<String> = if eligible.is_empty() {
            ciks.clone()
        } else {
            eligible
                .iter()
                .filter(|&&i| uc.is_valid(i))
                .map(|&i| uc.value(i).to_owned())
                .collect()
        };
        for o in gates::validate_filings(&rows, s.today, &cal) {
            results.push(("G7", "fundamentals", o));
        }
        results.push(("G7", "fundamentals", gates::staleness(&pairs, &rows)));
        let (unmatched, checked) = gates::index_unmatched(&lines, &index_ciks, &rows);
        // The XBRL accessions of only the filers with an unmatched filing.
        let (_, facts_path) = latest_zip(&s, "companyfacts_zip")?;
        let mut facts_zip = ingest::edgar::open(&facts_path)
            .map_err(|e| format!("{}: {e}", facts_path.display()))?;
        let mut with_facts = HashSet::new();
        for cik in unmatched
            .iter()
            .map(|l| l.cik.as_str())
            .collect::<std::collections::BTreeSet<_>>()
        {
            let name = format!("CIK{cik}.json");
            if let Some(b) =
                ingest::edgar::entry(&mut facts_zip, &name).map_err(|e| e.to_string())?
            {
                let v: serde_json::Value =
                    serde_json::from_slice(&b).map_err(|e| format!("{name}: {e}"))?;
                with_facts.extend(gates::fact_accessions(&v));
            }
        }
        let [mut idx, no_xbrl] = gates::index_misses(&unmatched, checked, &with_facts);
        // An earlier quarter the index lacks is G8's concern (chunk ids sort by time).
        let unlanded: Vec<_> = unlanded.iter().filter(|c| c.as_str() >= "2011q3").collect();
        if !unlanded.is_empty() {
            idx.level = Level::Fail;
            idx.note = format!("form.idx not landed for {unlanded:?}; {}", idx.note);
        }
        results.push(("G7", "fundamentals", idx));
        results.push(("G7", "fundamentals", no_xbrl));
        results.push(("G7", "fundamentals", gates::tag_switches(&rows)));
        results.push(("G7", "fundamentals", gates::ttm_nulls(&rows)));
        results.push(("G7", "fundamentals", gates::ttm_below_quarter(&rows)));
    }
    if g8 {
        let (_, subs_path) = latest_zip(&s, "submissions_zip")?;
        let zip =
            ingest::edgar::open(&subs_path).map_err(|e| format!("{}: {e}", subs_path.display()))?;
        // Main entries are `CIK##########.json`; pages carry a `-submissions-NNN` suffix.
        let in_zip: HashSet<String> = zip
            .file_names()
            .filter(|n| n.len() == 18 && n.starts_with("CIK") && n.ends_with(".json"))
            .filter_map(|n| n.get(3..13).map(str::to_owned))
            .collect();
        results.push((
            "G8",
            "filing_events",
            gates::missing_submissions(&ciks, &in_zip),
        ));
        let ev = s
            .lake
            .read_dataset(
                "filing_events",
                Some(&["accession", "item", "form_type", "filing_date"]),
                &[],
                None,
            )
            .map_err(e)?;
        let (acc, item, form) = (
            ev.column(0).as_string::<i32>(),
            ev.column(1).as_string::<i32>(),
            ev.column(2).as_string::<i32>(),
        );
        let fd = ev.column(3).as_primitive::<Date32Type>();
        let items: Vec<(String, String)> = (0..ev.num_rows())
            .filter(|&i| form.value(i).starts_with("8-K") && from_days(fd.value(i)) >= s.ctx.from)
            .map(|i| (acc.value(i).to_owned(), item.value(i).to_owned()))
            .collect();
        results.push(("G8", "filing_events", gates::items_share(&items)));
        let last = last_prices(&s)?;
        let mut cutoff = last.values().max().copied().unwrap_or(s.today);
        for _ in 0..10 {
            cutoff = cal.prev_trading_day(cutoff).map_err(|e| e.to_string())?;
        }
        let mut explained = HashSet::new();
        let d = s
            .lake
            .read_dataset("delistings", Some(&["figi"]), &[], None)
            .map_err(e)?;
        let f = d.column(0).as_string::<i32>();
        explained.extend((0..d.num_rows()).map(|i| f.value(i).to_owned()));
        let c = s
            .lake
            .read_dataset(
                "price_coverage",
                Some(&["figi", "coverage_status"]),
                &[],
                None,
            )
            .map_err(e)?;
        let (f, st) = (
            c.column(0).as_string::<i32>(),
            c.column(1).as_string::<i32>(),
        );
        explained.extend(
            (0..c.num_rows())
                .filter(|&i| f.is_valid(i) && st.value(i) == "gap")
                .map(|i| f.value(i).to_owned()),
        );
        let mut o = gates::unexplained_ends(&last, cutoff, &explained);
        o.note = format!("{}; cutoff {cutoff}", o.note);
        results.push(("G8", "delistings", o));
        // The audit's benchmark: of the issuers EDGAR shows delisted, the share the prices hold.
        let filings: Vec<_> = lines
            .iter()
            .map(|l| (l.form.clone(), l.company.clone(), l.cik.clone(), l.date))
            .collect();
        let before = NaiveDate::from_ymd_opt(s.today.year(), 1, 1).ok_or("no 1 January")?;
        let issuers = gates::delisted_issuers(&filings, before);
        // Per CIK the latest last bar of its priced securities, predecessor spells included.
        let by_cik: HashMap<String, NaiveDate> = filers
            .iter()
            .filter_map(|(cik, secs)| {
                let newest = secs.iter().filter_map(|x| last.get(&x.figi)).max()?;
                Some((cik.clone(), *newest))
            })
            .collect();
        // Per normalized name the latest last bar of the priced securities without a CIK.
        let m = s
            .lake
            .read_dataset("security_master", Some(&["figi", "cik", "name"]), &[], None)
            .map_err(e)?;
        let (figi, cik, name) = (
            m.column(0).as_string::<i32>(),
            m.column(1).as_string::<i32>(),
            m.column(2).as_string::<i32>(),
        );
        // shortcut: one latest last bar per name key, so a key two CIK-less securities share can
        // hide the older one's match inside the Form 25 window (0 today, R15); keep a
        // Vec<NaiveDate> per key if G8 ever gates.
        let mut by_name: HashMap<String, NaiveDate> = HashMap::new();
        for i in (0..m.num_rows()).filter(|&i| !cik.is_valid(i)) {
            if let Some(d) = last.get(figi.value(i)) {
                let newest = by_name
                    .entry(ingest::identity::name_key(name.value(i)))
                    .or_insert(*d);
                *newest = (*newest).max(*d);
            }
        }
        let (mut o, years) = gates::edgar_survivorship(&issuers, &by_cik, &by_name);
        if !unlanded.is_empty() {
            o.level = Level::Warn;
            o.note = format!("form.idx not landed for {unlanded:?}; {}", o.note);
        }
        results.push(("G8", "prices", o));
        survivorship_years = years;
    }
    let mut hard_fail = Vec::new();
    for (gate, dataset, o) in &results {
        println!(
            "{gate} {:<22} {:<4} {}",
            o.chunk,
            match o.level {
                Level::Ok => "OK",
                Level::Warn => "WARN",
                Level::Fail => "FAIL",
            },
            o.note
        );
        if o.level == Level::Fail {
            hard_fail.push(format!("{gate} {}", o.chunk));
        }
        let row = |entity: String, chunk: String, notes: String| Row {
            source: "Gate",
            dataset: (*dataset).into(),
            entity,
            chunk,
            level: o.level,
            attempts: 1,
            notes: Some(notes),
        };
        s.quality.push_gate(
            row("*".into(), o.chunk.into(), o.note.clone()),
            Check {
                id: gate,
                measured: o.measured,
                threshold: o.threshold,
            },
        );
        // The note is in the chunk so two offences of one entity keep distinct keys.
        let unique: std::collections::BTreeSet<_> = o.offenders.iter().collect();
        for (entity, note) in unique {
            s.quality.push_gate(
                row(entity.clone(), format!("{} {note}", o.chunk), note.clone()),
                Check {
                    id: gate,
                    measured: None,
                    threshold: None,
                },
            );
        }
    }
    // A year of `edgar_survivorship` is a row of its own (entity = the year) with its own level:
    // WARN under the threshold, OK from it.
    for (year, matched, total) in survivorship_years {
        let share = matched as f64 / total as f64;
        let (level, label) = if share < gates::EDGAR_SHARE_MIN {
            (Level::Warn, "WARN")
        } else {
            (Level::Ok, "OK")
        };
        let note = format!("matched {matched} of {total}");
        println!(
            "G8 {:<22} {label:<4} {year}: {note} ({:.1}%)",
            "edgar_survivorship",
            share * 100.0
        );
        s.quality.push_gate(
            Row {
                source: "Gate",
                dataset: "prices".into(),
                entity: year.to_string(),
                chunk: format!("edgar_survivorship {note}"),
                level,
                attempts: 1,
                notes: Some(note),
            },
            Check {
                id: "G8",
                measured: Some(share),
                threshold: Some(gates::EDGAR_SHARE_MIN),
            },
        );
    }
    s.quality.write(&s.lake).map_err(e)?;
    if hard_fail.is_empty() {
        Ok(())
    } else {
        Err(format!("HARD checks failed: {hard_fail:?}"))
    }
}

const GATES_USAGE: &str = "quant-ingest gates [g0] [g1] [g2] [g3] [g5] [g6] [g7] [g8] [g9]";

/// The calendar's trading days in `[from, to]`.
fn trading_days(cal: &calendar::Calendar, from: NaiveDate, to: NaiveDate) -> Vec<NaiveDate> {
    from.iter_days()
        .take_while(|d| *d <= to)
        .filter(|d| cal.is_trading_day(*d))
        .collect()
}

/// What G3, G5 and G6 read of the eligible `universe` rows.
#[derive(Default)]
struct EligibleSummary {
    /// Eligible names per date.
    per_date: std::collections::BTreeMap<NaiveDate, usize>,
    /// The calendar years with an eligible day, per FIGI.
    years: std::collections::HashMap<String, std::collections::BTreeSet<i32>>,
    /// The last `universe` date (the data end J9 built to).
    end: Option<NaiveDate>,
}

/// One pass over `universe`, a year at a time.
fn eligible_summary(s: &Setup) -> Result<EligibleSummary, String> {
    use arrow::array::AsArray;
    use arrow::datatypes::Date32Type;
    let mut out = EligibleSummary::default();
    for y in s.ctx.from.year()..=s.today.year() {
        let (Some(a), Some(z)) = (
            NaiveDate::from_ymd_opt(y, 1, 1),
            NaiveDate::from_ymd_opt(y, 12, 31),
        ) else {
            continue;
        };
        let u = s
            .lake
            .read_dataset(
                "universe",
                Some(&["date", "figi", "eligible"]),
                &[],
                Some((a, z)),
            )
            .map_err(|e| e.to_string())?;
        let (d, f, e) = (
            u.column(0).as_primitive::<Date32Type>(),
            u.column(1).as_string::<i32>(),
            u.column(2).as_boolean(),
        );
        for i in 0..u.num_rows() {
            let day = from_days(d.value(i));
            out.end = out.end.max(Some(day));
            if !e.value(i) {
                continue;
            }
            *out.per_date.entry(day).or_default() += 1;
            match out.years.get_mut(f.value(i)) {
                Some(ys) => {
                    ys.insert(y);
                }
                None => {
                    out.years.insert(f.value(i).to_owned(), [y].into());
                }
            }
        }
    }
    Ok(out)
}

/// G1: the manifest's states, the raw provenance of `prices`, `splits`, `dividends` and
/// `etf_holdings`, and a 5% sample of the landed bodies re-hashed.
fn gate_g1(s: &Setup) -> Result<Vec<ingest::gates::Outcome>, String> {
    use std::collections::HashSet;

    use arrow::array::{Array, AsArray};
    use ingest::infra::landing;
    let chunks = s.manifest.chunks().map_err(|e| e.to_string())?;
    let keyed: HashSet<String> = load_figis(&s.lake)?.into_keys().collect();
    let landed: HashSet<&str> = chunks.iter().filter_map(|c| c.sha256.as_deref()).collect();
    let mut lake_hashes: Vec<(&str, HashSet<String>)> = Vec::new();
    for dataset in ["prices", "splits", "dividends", "etf_holdings"] {
        let mut set = HashSet::new();
        // prices a year at a time (25M rows); the others are small.
        let ranges: Vec<Option<(NaiveDate, NaiveDate)>> = if dataset == "prices" {
            (s.ctx.from.year()..=s.today.year())
                .map(|y| NaiveDate::from_ymd_opt(y, 1, 1).zip(NaiveDate::from_ymd_opt(y, 12, 31)))
                .filter(Option::is_some)
                .collect()
        } else {
            vec![None]
        };
        for r in ranges {
            let b = s
                .lake
                .read_dataset(dataset, Some(&["raw_sha256"]), &[], r)
                .map_err(|e| e.to_string())?;
            let c = b.column(0).as_string::<i32>();
            for i in (0..b.num_rows()).filter(|&i| c.is_valid(i)) {
                if !set.contains(c.value(i)) {
                    set.insert(c.value(i).to_owned());
                }
            }
        }
        lake_hashes.push((dataset, set));
    }
    let salt = s.quality.date.to_string();
    let (mut bad, mut n) = (Vec::new(), 0usize);
    for c in &chunks {
        let (Some(path), Some(sha)) = (&c.raw_path, &c.sha256) else {
            continue;
        };
        let key = format!("{} {} {}", c.source, c.entity, c.chunk);
        if !ingest::gates::sampled(&key, &salt, 20) {
            continue;
        }
        n += 1;
        match landing::read(std::path::Path::new(path)) {
            Ok(b) if landing::sha256_hex(&b) == *sha => {}
            Ok(_) => bad.push((key, "SHA-256 differs from the manifest".to_owned())),
            Err(e) => bad.push((key, format!("cannot read {path}: {e}"))),
        }
    }
    Ok(vec![
        ingest::gates::chunk_states(&chunks, &keyed, s.today),
        ingest::gates::raw_provenance(&lake_hashes, &landed),
        ingest::gates::rehash(bad, n),
    ])
}

/// The chunks G5 re-parses: iShares bodies whose rows are in `etf_holdings` (`compacted`). A
/// failed chunk keeps its landed body (an HTML page), and a superseded one is `gone`; neither
/// is in the lake, and one such file must not fail the gate for good.
fn g5_chunks(
    chunks: &[ingest::infra::manifest::ChunkRow],
) -> impl Iterator<Item = &ingest::infra::manifest::ChunkRow> {
    use ingest::infra::manifest::Status;
    chunks
        .iter()
        .filter(|c| c.source == "ishares" && c.status == Status::Compacted)
}

/// G5 on the archived snapshots: their `etf_holdings` rows, the tickers of the landed files
/// that do not normalize, the member rows of `universe` from the first usable snapshot.
fn gate_g5(
    s: &Setup,
    cal: &calendar::Calendar,
    eligible: &EligibleSummary,
) -> Result<Vec<ingest::gates::Outcome>, String> {
    use std::collections::BTreeMap;

    use arrow::array::{Array, AsArray};
    use arrow::datatypes::{Date32Type, Float64Type};
    use ingest::infra::landing;
    let h = s
        .lake
        .read_dataset(
            "etf_holdings",
            Some(&["etf", "snapshot_date", "available_date", "weight", "figi"]),
            &[],
            None,
        )
        .map_err(|e| e.to_string())?;
    let (etf, sd, ad) = (
        h.column(0).as_string::<i32>(),
        h.column(1).as_primitive::<Date32Type>(),
        h.column(2).as_primitive::<Date32Type>(),
    );
    let (w, f) = (
        h.column(3).as_primitive::<Float64Type>(),
        h.column(4).as_string::<i32>(),
    );
    let mut snaps: BTreeMap<(String, NaiveDate), ingest::gates::Snapshot> = BTreeMap::new();
    for i in 0..h.num_rows() {
        let date = from_days(sd.value(i));
        let x = snaps
            .entry((etf.value(i).to_owned(), date))
            .or_insert_with(|| ingest::gates::Snapshot {
                etf: etf.value(i).to_owned(),
                snapshot_date: date,
                available_date: from_days(ad.value(i)),
                ..Default::default()
            });
        let weight = if w.is_valid(i) { w.value(i) } else { 0.0 };
        x.rows += 1;
        x.weight += weight;
        if f.is_null(i) {
            x.unresolved += 1;
            x.unresolved_weight += weight;
        }
    }
    let chunks = s.manifest.chunks().map_err(|e| e.to_string())?;
    for c in g5_chunks(&chunks) {
        let Some(path) = c.raw_path.as_deref() else {
            continue;
        };
        let body = landing::read(std::path::Path::new(path)).map_err(|e| e.to_string())?;
        let snap = ingest::ishares::parse(&body).map_err(|e| format!("{path}: {e}"))?;
        if let Some(x) = snaps.get_mut(&(c.entity.clone(), snap.snapshot_date)) {
            x.unparseable = snap
                .dropped
                .get("ticker_does_not_normalize")
                .copied()
                .unwrap_or_default();
        }
    }
    let end = eligible.end.unwrap_or(s.today);
    let first = snaps.values().map(|x| x.available_date).min();
    let mut members = ingest::gates::MemberRows::new();
    if let Some(a) = first.filter(|a| *a <= end) {
        let u = s
            .lake
            .read_dataset(
                "universe",
                Some(&["date", "in_iwf", "in_iwp", "sector", "sector_source"]),
                &[],
                Some((a, end)),
            )
            .map_err(|e| e.to_string())?;
        let d = u.column(0).as_primitive::<Date32Type>();
        let (iwf, iwp) = (u.column(1).as_boolean(), u.column(2).as_boolean());
        let (sector, source) = (
            u.column(3).as_string::<i32>(),
            u.column(4).as_string::<i32>(),
        );
        let yes = |a: &arrow::array::BooleanArray, i| a.is_valid(i) && a.value(i);
        for i in (0..u.num_rows()).filter(|&i| yes(iwf, i) || yes(iwp, i)) {
            let m = members.entry(from_days(d.value(i)).year()).or_default();
            m.0 += 1;
            m.1 += usize::from(sector.is_null(i));
            m.2 += usize::from(source.is_valid(i) && source.value(i) == "sic_fallback");
        }
    }
    let tdays = first.map_or_else(Vec::new, |a| trading_days(cal, a, end));
    let first_eligible = eligible.per_date.keys().next().copied();
    let snaps: Vec<_> = snaps.into_values().collect();
    Ok(ingest::gates::holdings(
        &snaps,
        &tdays,
        &members,
        first_eligible,
    ))
}

/// G6 over every `macro` row, on the panel's trading days `panel`.
fn gate_g6(
    s: &Setup,
    panel: &[NaiveDate],
    data_end: NaiveDate,
) -> Result<Vec<ingest::gates::Outcome>, String> {
    use arrow::array::{Array, AsArray};
    use arrow::datatypes::{Date32Type, Float64Type};
    let m = s
        .lake
        .read_dataset(
            "macro",
            Some(&[
                "series_id",
                "obs_date",
                "value",
                "known_from",
                "known_from_basis",
            ]),
            &[],
            None,
        )
        .map_err(|e| e.to_string())?;
    let (id, obs) = (
        m.column(0).as_string::<i32>(),
        m.column(1).as_primitive::<Date32Type>(),
    );
    let (v, known, basis) = (
        m.column(2).as_primitive::<Float64Type>(),
        m.column(3).as_primitive::<Date32Type>(),
        m.column(4).as_string::<i32>(),
    );
    let rows: Vec<ingest::gates::Obs> = (0..m.num_rows())
        .map(|i| ingest::gates::Obs {
            series: id.value(i).to_owned(),
            obs_date: from_days(obs.value(i)),
            value: v.is_valid(i).then(|| v.value(i)),
            known_from: from_days(known.value(i)),
            lag_rule: basis.is_valid(i) && basis.value(i) == "lag_rule",
        })
        .collect();
    Ok(ingest::gates::macro_series(&rows, panel, data_end))
}

/// G9: each dataset's latest recorded inputs hash against its stage files now, and a 2% sample
/// of the stage files re-hashed (the EODHD ones re-parsed from their landed bodies).
fn gate_g9(s: &Setup, cal: &calendar::Calendar) -> Result<[ingest::gates::Outcome; 2], String> {
    use ingest::infra::manifest::Status;
    let mut latest: std::collections::BTreeMap<String, (String, String)> = Default::default();
    // Ordered by write time: the last row of a dataset is its current compaction.
    for (d, p, h, _) in s.manifest.partitions().map_err(|e| e.to_string())? {
        latest.insert(d, (p, h));
    }
    let mut checked = Vec::new();
    for (dataset, (partition, recorded)) in latest {
        let sources: Vec<&str> = partition.trim_end_matches("/*").split('+').collect();
        let (_, now) =
            ingest::infra::stage::inputs(&s.manifest, &s.paths.stage, &sources, &dataset)
                .map_err(|e| e.to_string())?;
        checked.push((dataset, partition, recorded, now));
    }
    let salt = s.quality.date.to_string();
    let tmp = s.paths.stage.join(".g9");
    let (mut bad, mut n, mut reparsed) = (Vec::new(), 0usize, 0usize);
    for c in s.manifest.chunks().map_err(|e| e.to_string())? {
        let (Some(path), Some(sha)) = (c.stage_path.as_deref(), c.stage_sha256.as_deref()) else {
            continue;
        };
        let key = format!("{} {} {}", c.source, c.entity, c.chunk);
        if !matches!(c.status, Status::Parsed | Status::Compacted)
            || !ingest::gates::sampled(&key, &salt, 50)
        {
            continue;
        }
        n += 1;
        match std::fs::read(path) {
            Ok(b) if ingest::infra::landing::sha256_hex(&b) == sha => {}
            Ok(_) => {
                bad.push((key, "stage file differs from its recorded hash".to_owned()));
                continue;
            }
            Err(e) => {
                bad.push((key, format!("cannot read {path}: {e}")));
                continue;
            }
        }
        // shortcut: only EODHD chunks (99% of the stage files) are re-parsed; the SEC, ALFRED
        // and iShares parsers need their job's whole context, so those stage files are only
        // re-hashed; re-parse them once those jobs parse one chunk at a time.
        if c.source == "eodhd" {
            reparsed += 1;
            match reparse_eodhd(s, cal, &c, path, &tmp) {
                Ok(h) if h == sha => {}
                Ok(_) => bad.push((key, "re-parsed from the landed body, it differs".to_owned())),
                Err(e) => bad.push((key, format!("re-parse failed: {e}"))),
            }
        }
    }
    // The scratch directory holds only this run's re-parsed copies.
    let _ = std::fs::remove_dir_all(&tmp);
    Ok(ingest::gates::replay(&checked, bad, n, reparsed))
}

/// The SHA-256 of the stage file an EODHD chunk gives when re-parsed from its landed body, with
/// the FIGI and ticker its recorded stage file carries (G9 tests the parser, not identity).
fn reparse_eodhd(
    s: &Setup,
    cal: &calendar::Calendar,
    c: &ingest::infra::manifest::ChunkRow,
    stage_path: &str,
    tmp: &std::path::Path,
) -> Result<String, String> {
    use arrow::array::{Array, AsArray};
    use ingest::infra::landing;
    let e = |e: &dyn std::fmt::Display| e.to_string();
    let staged = lake::read_file(std::path::Path::new(stage_path)).map_err(|x| e(&x))?;
    let first = |col: &str| {
        staged
            .column_by_name(col)
            .map(|a| a.as_string::<i32>())
            .filter(|a| !a.is_empty() && a.is_valid(0))
            .map_or_else(String::new, |a| a.value(0).to_owned())
    };
    let (raw, sha, at) = s
        .manifest
        .landed((&c.source, &c.entity, &c.chunk))
        .map_err(|x| e(&x))?
        .ok_or("not landed")?;
    let body = landing::read(std::path::Path::new(&raw)).map_err(|x| e(&x))?;
    let origin = eodhd::Origin {
        figi: first("figi"),
        ticker: first("ticker"),
        fetched_at: at,
        raw_sha256: sha,
    };
    let batch = match c.chunk.as_str() {
        "eod-full" => {
            let splits = match s
                .manifest
                .landed((&c.source, &c.entity, "splits-full"))
                .map_err(|x| e(&x))?
            {
                Some((p, _, _)) => eodhd::parse_splits(
                    &landing::read(std::path::Path::new(&p)).map_err(|x| e(&x))?,
                ),
                None => Vec::new(),
            };
            eodhd::prices(&body, &splits, cal, &origin)
                .map_err(|x| e(&x))?
                .0
        }
        "splits-full" => {
            eodhd::splits_batch(&eodhd::parse_splits(&body), &origin)
                .map_err(|x| e(&x))?
                .0
        }
        "div-full" => eodhd::dividends(&body, &origin).map_err(|x| e(&x))?.0,
        other => return Err(format!("no re-parse for {other}")),
    };
    std::fs::create_dir_all(tmp).map_err(|x| e(&x))?;
    let out = tmp.join(format!("{}-{}.parquet", c.entity, c.chunk));
    lake::write_file(&out, &batch).map_err(|x| e(&x))?;
    let hash = landing::sha256_hex(&std::fs::read(&out).map_err(|x| e(&x))?);
    std::fs::remove_file(&out).map_err(|x| e(&x))?;
    Ok(hash)
}

/// J8: every vintage of the 9 macro series (BACKFILL.md §5.3): vintage dates, windows of at
/// most 2,000 vintages, pages of 100,000 rows; stitched and staged per series, then compacted.
fn macro_backfill() -> Result<(), String> {
    use ingest::alfred;
    use ingest::infra::fetch::Request;
    use ingest::infra::quality::{Level, Row};
    let Setup {
        paths,
        lake,
        manifest,
        quality,
        today,
        ..
    } = setup("macro")?;
    let key = std::env::var("FRED_API_KEY")
        .ok()
        .filter(|k| !k.is_empty())
        .ok_or("FRED_API_KEY is not set")?;
    let src = SourceSpec::FRED.id;
    let fetcher = Fetcher::new(
        SourceSpec::FRED,
        "juniquant quant-ingest",
        manifest.clone(),
        paths.raw.clone(),
        quality.clone(),
    )
    .map_err(|e| e.to_string())?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    // The landed body of a chunk (fetched now or in an earlier run); None if it failed (the
    // fetcher logged it). Err stops the run (key refused, manifest or disk).
    type Body = Option<(Vec<u8>, chrono::DateTime<Utc>)>;
    let get = |entity: &str, chunk: &str, url: &str| -> Result<Body, String> {
        let r = Request {
            entity,
            chunk,
            url,
            ext: "json",
            cost: 1,
            dataset: "macro",
            empty_is_gone: false,
        };
        rt.block_on(fetcher.fetch(&r)).map_err(|e| e.to_string())?;
        match manifest
            .landed((src, entity, chunk))
            .map_err(|e| e.to_string())?
        {
            Some((p, _, at)) => ingest::infra::landing::read(std::path::Path::new(&p))
                .map(|b| Some((b, at)))
                .map_err(|e| e.to_string()),
            None => Ok(None),
        }
    };
    let log = |entity: &str, level: Level, notes: String| {
        quality.push(Row {
            source: SourceSpec::FRED.label,
            dataset: "macro".into(),
            entity: entity.to_owned(),
            chunk: "all_vintages".into(),
            level,
            attempts: 1,
            notes: Some(notes),
        });
    };
    let start = NaiveDate::parse_from_str(alfred::OBSERVATION_START, "%Y-%m-%d")
        .map_err(|e| e.to_string())?;
    let (mut incomplete, mut fatal) = (0usize, None);
    'series: for s in alfred::SERIES {
        // Refetched daily: a new vintage date renames the open window, which is then refetched.
        let body = match get(
            s.id,
            &format!("vintagedates-{today}"),
            &alfred::vintage_dates_url(s.id, &key),
        ) {
            Ok(Some((b, _))) => b,
            Ok(None) => {
                incomplete += 1;
                continue;
            }
            Err(e) => {
                fatal = Some(e);
                break;
            }
        };
        let dates = match alfred::parse_vintage_dates(&body) {
            Ok(d) => d,
            Err(e) => {
                log(s.id, Level::Fail, format!("vintagedates: {e}"));
                incomplete += 1;
                continue;
            }
        };
        let ws = alfred::windows(&dates);
        let (mut rows, mut future) = (Vec::new(), 0);
        for w in &ws {
            let mut offset = 0;
            loop {
                let chunk = w.chunk(offset);
                let url = alfred::observations_url(s.id, &key, w, offset);
                let (body, at) = match get(s.id, &chunk, &url) {
                    Ok(Some(b)) => b,
                    Ok(None) => {
                        incomplete += 1;
                        continue 'series;
                    }
                    Err(e) => {
                        fatal = Some(e);
                        break 'series;
                    }
                };
                match alfred::parse_observations(&body, at) {
                    Ok(p) => {
                        future += p.future;
                        rows.extend(p.rows);
                        if p.count <= offset + alfred::PAGE {
                            break;
                        }
                        offset += alfred::PAGE;
                    }
                    Err(e) => {
                        log(s.id, Level::Fail, format!("{chunk}: {e}"));
                        incomplete += 1;
                        continue 'series;
                    }
                }
            }
        }
        let (rows, joined) = alfred::stitch(rows, &alfred::boundaries(&ws));
        let Some(earliest) = rows.first().map(|r| r.obs_date) else {
            log(s.id, Level::Fail, "no observations".into());
            incomplete += 1;
            continue;
        };
        let batch = alfred::batch(s, &rows).map_err(|e| e.to_string())?;
        let lag_rule = alfred::known_from(s, &rows)
            .iter()
            .filter(|(_, b)| *b == alfred::Basis::LagRule)
            .count();
        let observations = rows
            .iter()
            .map(|r| r.obs_date)
            .collect::<std::collections::BTreeSet<_>>()
            .len();
        let deferred = (earliest - start).num_days() > alfred::DEFERRED_AFTER_DAYS;
        let skey = (src, s.id, "all_vintages");
        manifest.ensure(skey).map_err(|e| e.to_string())?;
        ingest::infra::stage::write_stage(
            &paths.stage,
            &manifest,
            "macro",
            skey,
            alfred::PARSE_VERSION,
            &batch,
        )
        .map_err(|e| e.to_string())?;
        let notes = format!(
            "{} rows, {observations} observations from {earliest}; {} vintage dates in {} windows, {joined} intervals stitched; {lag_rule} lag_rule; {future} future-dated rows dropped{}",
            rows.len(),
            dates.len(),
            ws.len(),
            if deferred {
                format!("; deferred: does not reach {}", alfred::OBSERVATION_START)
            } else {
                String::new()
            }
        );
        println!("macro: {}: {notes}", s.id);
        let level = if deferred || future > 0 {
            Level::Warn
        } else {
            Level::Ok
        };
        log(s.id, level, notes);
    }
    // Whatever happened, keep what was staged and the quality rows.
    let compacted = ingest::infra::stage::compact(&lake, &manifest, &paths.stage, src, "macro")
        .map_err(|e| e.to_string())
        .and_then(|c| {
            manifest
                .compacted(src)
                .map(|_| c)
                .map_err(|e| e.to_string())
        });
    println!("macro: compaction {compacted:?}");
    let written = quality
        .write(&lake)
        .map_err(|e| format!("data_quality: {e}"));
    let rows = quality.rows();
    let count = |l| rows.iter().filter(|r| r.level == l).count();
    println!(
        "macro: quality OK {} WARN {} FAIL {}",
        count(Level::Ok),
        count(Level::Warn),
        count(Level::Fail)
    );
    written?;
    compacted?;
    match (fatal, incomplete) {
        (Some(e), _) => Err(format!("stopped early: {e} (re-run resumes)")),
        (None, 0) => Ok(()),
        (None, n) => Err(format!(
            "{n} series incomplete (see data_quality; re-run resumes)"
        )),
    }
}

/// The stage sources of `fundamentals`, in precedence order: the bulk zip, then the daily API.
const EDGAR_SOURCES: &[&str] = &["sec_bulk", "sec_api"];

/// 10-digit CIK -> its securities, from `security_master` and the predecessor filers' `cik`
/// spells of `security_spells`.
fn filer_securities(
    lake: &lake::Lake,
) -> Result<std::collections::BTreeMap<String, Vec<ingest::edgar::Security>>, String> {
    use arrow::array::{Array, AsArray};
    let b = lake
        .read_dataset(
            "security_master",
            Some(&["figi", "ticker", "cik"]),
            &[],
            None,
        )
        .map_err(|e| e.to_string())?;
    let (f, t, c) = (
        b.column(0).as_string::<i32>(),
        b.column(1).as_string::<i32>(),
        b.column(2).as_string::<i32>(),
    );
    let mut by_cik: std::collections::BTreeMap<String, Vec<ingest::edgar::Security>> =
        Default::default();
    let mut ticker = std::collections::BTreeMap::new();
    for i in 0..b.num_rows() {
        ticker.insert(f.value(i), t.value(i));
        if c.is_valid(i) {
            by_cik
                .entry(c.value(i).to_owned())
                .or_default()
                .push(ingest::edgar::Security {
                    figi: f.value(i).to_owned(),
                    ticker: t.value(i).to_owned(),
                    valid_to: None,
                });
        }
    }
    // A predecessor filer's spell (identity, `edgar_succession`): its filings up to `valid_to`.
    let sp = lake
        .read_dataset(
            "security_spells",
            Some(&["figi", "id_type", "value", "valid_to"]),
            &[],
            None,
        )
        .map_err(|e| e.to_string())?;
    let (sf, st, sv) = (
        sp.column(0).as_string::<i32>(),
        sp.column(1).as_string::<i32>(),
        sp.column(2).as_string::<i32>(),
    );
    let to = sp.column(3).as_primitive::<arrow::datatypes::Date32Type>();
    for i in (0..sp.num_rows()).filter(|&i| st.value(i) == "cik" && to.is_valid(i)) {
        let Some(tk) = ticker.get(sf.value(i)) else {
            continue;
        };
        by_cik
            .entry(sv.value(i).to_owned())
            .or_default()
            .push(ingest::edgar::Security {
                figi: sf.value(i).to_owned(),
                ticker: (*tk).to_owned(),
                valid_to: Some(from_days(to.value(i))),
            });
    }
    Ok(by_cik)
}

/// The newest landed chunk (a fetch date) of a zip, and its path.
fn latest_zip(s: &Setup, entity: &str) -> Result<(String, std::path::PathBuf), String> {
    let dir = s.paths.raw.join("sec_bulk").join(entity);
    let mut chunks: Vec<String> = std::fs::read_dir(&dir)
        .map_err(|e| format!("{}: {e} (run `quant-ingest edgar fetch`)", dir.display()))?
        .filter_map(|d| d.ok()?.file_name().into_string().ok())
        .collect();
    chunks.sort();
    for chunk in chunks.into_iter().rev() {
        if let Some((p, _, _)) = s
            .manifest
            .landed(("sec_bulk", entity, &chunk))
            .map_err(|e| e.to_string())?
        {
            return Ok((chunk, p.into()));
        }
    }
    Err(format!(
        "{entity}: nothing landed (run `quant-ingest edgar fetch`)"
    ))
}

/// J7 daily: read the EDGAR daily form index of every weekday since the zips; for each of our
/// filers listed with a 10-K/10-Q (or amendment) that day, fetch its submissions and
/// companyfacts JSON once (chunk = that day), rebuild its rows (older filings from the zip
/// pages) and stage those filed from three days before; then compact zip + daily rows.
/// J6 daily: the same for filers listed with an event form (8-K, 25, 15, NT), from the
/// submissions JSON alone, then `delistings` rebuilt.
fn edgar_daily() -> Result<(), String> {
    use ingest::edgar::{self, events, facts};
    use ingest::infra::fetch::Request;
    use ingest::infra::manifest::Status;
    use ingest::infra::quality::{Level, Row};
    let s = setup("edgar-daily")?;
    let by_cik = filer_securities(&s.lake)?;
    let (zip_chunk, facts_path) = latest_zip(&s, "companyfacts_zip")?;
    let (_, subs_path) = latest_zip(&s, "submissions_zip")?;
    let zip_date = NaiveDate::parse_from_str(&zip_chunk, "%Y-%m-%d")
        .map_err(|e| format!("{zip_chunk}: {e}"))?;
    let (bulk, api) = (
        sec_fetcher(&s, SourceSpec::SEC_BULK)?,
        sec_fetcher(&s, SourceSpec::SEC_API)?,
    );
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    // The landed body of a chunk, fetched now or earlier; None if it failed or is gone.
    let get =
        |f: &Fetcher, entity: &str, chunk: &str, url: &str| -> Result<Option<Vec<u8>>, String> {
            let r = Request {
                entity,
                chunk,
                url,
                ext: if f.spec.id == "sec_bulk" {
                    "txt"
                } else {
                    "json"
                },
                cost: 1,
                dataset: "fundamentals",
                empty_is_gone: false,
            };
            rt.block_on(f.fetch(&r)).map_err(|e| e.to_string())?;
            match s
                .manifest
                .landed((f.spec.id, entity, chunk))
                .map_err(|e| e.to_string())?
            {
                Some((p, _, _)) => ingest::infra::landing::read(std::path::Path::new(&p))
                    .map(Some)
                    .map_err(|e| e.to_string()),
                None => Ok(None),
            }
        };
    let days = edgar::daily_days(zip_date, s.today);
    let (mut todo, mut ev_todo) = (Vec::new(), Vec::new());
    for d in &days {
        if let Some(body) = get(
            &bulk,
            "daily_idx",
            &d.to_string(),
            &edgar::daily_index_url(*d),
        )? {
            let ours = |forms: &[&str]| -> Vec<(NaiveDate, String)> {
                edgar::form_ciks(&body, forms)
                    .into_iter()
                    .filter(|c| by_cik.contains_key(c))
                    .map(|c| (*d, c))
                    .collect()
            };
            todo.extend(ours(&edgar::PERIODIC));
            ev_todo.extend(ours(&events::FORMS));
        }
    }
    let mut subs = edgar::open(&subs_path).map_err(|e| format!("{}: {e}", subs_path.display()))?;
    // shortcut: a predecessor's facts come from the zip, so one it filed after the zip is missed
    // until the next zip; fetch its companyfacts if a succession ever lands between zips.
    let mut facts_zip =
        edgar::open(&facts_path).map_err(|e| format!("{}: {e}", facts_path.display()))?;
    let spells = edgar::spells(&by_cik);
    let (mut staged, mut rows_staged, mut failed) = (0usize, 0usize, Vec::new());
    for (d, cik) in &todo {
        let entity = format!("CIK{cik}");
        let fchunk = format!("facts-{d}");
        if s.manifest
            .status(("sec_api", &entity, &fchunk))
            .map_err(|e| e.to_string())?
            .is_some_and(|st| matches!(st, Status::Parsed | Status::Compacted))
        {
            continue;
        }
        let main = get(
            &api,
            &entity,
            &format!("submissions-{d}"),
            &format!("https://data.sec.gov/submissions/{entity}.json"),
        )?;
        let body = get(
            &api,
            &entity,
            &fchunk,
            &format!("https://data.sec.gov/api/xbrl/companyfacts/{entity}.json"),
        )?;
        let (Some(main), Some(body)) = (main, body) else {
            failed.push(cik.clone());
            continue;
        };
        let parse = |b: &[u8]| {
            serde_json::from_slice::<serde_json::Value>(b).map_err(|e| format!("{entity}: {e}"))
        };
        let (main, body) = (parse(&main)?, parse(&body)?);
        // Recent filings from the API, older ones from the zip (they do not change).
        let mut filings = main
            .pointer("/filings/recent")
            .map(facts::filings)
            .unwrap_or_default();
        if let Some(z) =
            edgar::entry(&mut subs, &format!("{entity}.json")).map_err(|e| e.to_string())?
        {
            let z: serde_json::Value = parse(&z)?;
            let seen: std::collections::BTreeSet<String> =
                filings.iter().map(|f| f.accession.clone()).collect();
            filings.extend(
                edgar::all_filings(&mut subs, &z)
                    .map_err(|e| e.to_string())?
                    .into_iter()
                    .filter(|f| !seen.contains(&f.accession)),
            );
        }
        let from = *d - chrono::Duration::days(3);
        let secs = by_cik.get(cik).map(Vec::as_slice).unwrap_or_default();
        let (per_sec, _) = edgar::filer_rows(
            &spells,
            cik,
            secs,
            &filings,
            &facts::parse_facts(&body),
            s.today,
            &mut |c| edgar::filer_facts(&mut facts_zip, c),
        )
        .map_err(|e| e.to_string())?;
        let batch = edgar::filer_batch(cik, &per_sec, from).map_err(|e| e.to_string())?;
        ingest::infra::stage::write_stage(
            &s.paths.stage,
            &s.manifest,
            "fundamentals",
            ("sec_api", &entity, &fchunk),
            facts::PARSE_VERSION,
            &batch,
        )
        .map_err(|e| e.to_string())?;
        staged += 1;
        rows_staged += batch.num_rows();
    }
    // J6: the event rows of the day from the submissions JSON (the same chunk as above when the
    // filer also filed a 10-K/10-Q, so no second request), staged on that chunk's key.
    let (mut ev_staged, mut ev_rows) = (0usize, 0usize);
    for (d, cik) in &ev_todo {
        let entity = format!("CIK{cik}");
        let chunk = format!("submissions-{d}");
        if s.manifest
            .status(("sec_api", &entity, &chunk))
            .map_err(|e| e.to_string())?
            .is_some_and(|st| matches!(st, Status::Parsed | Status::Compacted))
        {
            continue;
        }
        let Some(main) = get(
            &api,
            &entity,
            &chunk,
            &format!("https://data.sec.gov/submissions/{entity}.json"),
        )?
        else {
            failed.push(cik.clone());
            continue;
        };
        let main: serde_json::Value =
            serde_json::from_slice(&main).map_err(|e| format!("{entity}: {e}"))?;
        let filings = main
            .pointer("/filings/recent")
            .map(facts::filings)
            .unwrap_or_default();
        let from = *d - chrono::Duration::days(3);
        let (ev, _) = events::events(&filings, s.today);
        let secs = by_cik.get(cik).map(Vec::as_slice).unwrap_or_default();
        let rows: Vec<_> = secs
            .iter()
            .flat_map(|sec| {
                ev.iter()
                    .filter(move |e| e.filing_date >= from && sec.owns(e.filing_date))
                    .map(move |e| (cik.as_str(), sec, e))
            })
            .collect();
        let batch = events::batch(&rows).map_err(|e| e.to_string())?;
        ingest::infra::stage::write_stage(
            &s.paths.stage,
            &s.manifest,
            "filing_events",
            ("sec_api", &entity, &chunk),
            events::PARSE_VERSION,
            &batch,
        )
        .map_err(|e| e.to_string())?;
        ev_staged += 1;
        ev_rows += batch.num_rows();
    }
    let compact = |dataset| {
        ingest::infra::stage::compact_sources(
            &s.lake,
            &s.manifest,
            &s.paths.stage,
            EDGAR_SOURCES,
            dataset,
        )
        .map_err(|e| e.to_string())
    };
    let compacted = compact("fundamentals")?;
    let ev_compacted = compact("filing_events")?;
    s.manifest.compacted("sec_api").map_err(|e| e.to_string())?;
    let delisted = write_delistings(&s)?;
    let notes = format!(
        "{} days since the {zip_chunk} zips; {} filer-days with a periodic filing; {staged} staged ({rows_staged} rows); {} with an event form, {ev_staged} staged ({ev_rows} event rows); {} failed (retried next run)",
        days.len(),
        todo.len(),
        ev_todo.len(),
        failed.len()
    );
    println!("filing_events: compaction {ev_compacted:?}; delistings: {delisted}");
    s.quality.push(Row {
        source: "SEC",
        dataset: "fundamentals".into(),
        entity: "daily_idx".into(),
        chunk: s.today.to_string(),
        level: if failed.is_empty() {
            Level::Ok
        } else {
            Level::Warn
        },
        attempts: 1,
        notes: Some(notes.clone()),
    });
    s.quality.write(&s.lake).map_err(|e| e.to_string())?;
    println!("edgar daily: {notes}; compaction {compacted:?}");
    if failed.is_empty() {
        Ok(())
    } else {
        Err(format!("{} filers failed: {failed:?}", failed.len()))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "test")]

    use std::sync::Arc;
    use std::time::Duration;

    use chrono::{NaiveDate, Utc};
    use ingest::infra::SourceSpec;
    use ingest::infra::fetch::Fetcher;
    use ingest::infra::landing::Landed;
    use ingest::infra::manifest::{ChunkRow, Manifest, Status};
    use ingest::infra::quality::{Level, QualityLog, Row};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::{apply_reviews, archive_day, archive_listings, g5_chunks, reject_body};

    fn row(source: &str, entity: &str, chunk: &str, status: Status) -> ChunkRow {
        ChunkRow {
            source: source.into(),
            entity: entity.into(),
            chunk: chunk.into(),
            status,
            sha256: Some("ab".into()),
            raw_path: Some(format!("/raw/{source}/{entity}/{chunk}.csv.zst")),
            stage_path: None,
            stage_sha256: None,
        }
    }

    #[test]
    fn archive_day_gives_a_morning_run_the_previous_evening() {
        let at = |s: &str| archive_day(s.parse().unwrap());
        let d = |y, m, n| NaiveDate::from_ymd_opt(y, m, n).unwrap();
        // A boot catch-up at 08:00 EDT on Thursday archives Wednesday evening.
        assert_eq!(at("2026-10-22T12:00:00Z"), d(2026, 10, 21));
        // The 21:00 EDT timer run, and one after a flock wait past midnight.
        assert_eq!(at("2026-10-23T01:00:07Z"), d(2026, 10, 22));
        assert_eq!(at("2026-10-23T04:30:00Z"), d(2026, 10, 22));
        // 21:00 EDT on the spring-forward Sunday is still that day.
        assert_eq!(at("2027-03-15T01:00:00Z"), d(2027, 3, 14));
    }

    #[test]
    fn g5_reads_only_compacted_chunks() {
        // A failed or superseded chunk keeps its landed body (an HTML page); G5 must not read it.
        let rows = [
            row("ishares", "IWF", "latest-2026-10-27", Status::Compacted),
            row("ishares", "IWF", "latest-2026-10-28", Status::Failed),
            row("ishares", "IWP", "latest-2026-10-28", Status::Fetched),
            row("ishares", "IWP", "latest-2026-10-29", Status::Gone),
            row("eodhd", "AAPL.US", "eod-full", Status::Compacted),
        ];
        let read: Vec<_> = g5_chunks(&rows)
            .map(|c| (c.entity.as_str(), c.chunk.as_str()))
            .collect();
        assert_eq!(read, [("IWF", "latest-2026-10-27")]);
    }

    /// `price_reviews.toml` as `text`, read for the securities `F0` and `F1`.
    fn reviews_of(text: &str) -> Result<ingest::gates::JumpContext, String> {
        let index = std::collections::HashMap::from([("F0", 0), ("F1", 1)]);
        let mut cx = ingest::gates::JumpContext::default();
        apply_reviews(&text.parse::<toml::Table>().unwrap(), &index, &mut cx)?;
        Ok(cx)
    }

    #[test]
    fn the_review_loader_reads_the_day_tables() {
        let cx = reviews_of(
            r#"
            [[accept]]
            figi = "F0"
            date = "2021-11-05"
            note = "a real move"

            [[drop_dividend]]
            figi = "F1"
            date = "2018-11-13"
            note = "the vendor recorded the spin-off twice"

            [[distribution]]
            figi = "F1"
            date = "2021-11-05"
            ratio = 1.544
            note = "never recorded"

            [[distribution]]
            figi = "F1"
            date = "2022-01-03"
            ratio = 2
            note = "TOML reads a whole number as an integer"
            "#,
        )
        .unwrap();
        let day = |s: &str| NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap();
        assert!(
            cx.accepted.contains(&(0, day("2021-11-05"))),
            "the jump check reads it too"
        );
        let (f0, f1) = (cx.reviews.get(&0).unwrap(), cx.reviews.get(&1).unwrap());
        assert!(f0.accepted.contains(&day("2021-11-05")));
        assert_eq!(
            f1.drop_dividend,
            std::collections::HashSet::from([day("2018-11-13")])
        );
        assert_eq!(
            f1.distribution,
            [(day("2021-11-05"), 1.544), (day("2022-01-03"), 2.0)]
        );
        assert_eq!(cx.reviews.len(), 2);
    }

    #[test]
    fn the_review_loader_refuses_an_unknown_figi_and_a_bad_ratio() {
        let entry = |table: &str, figi: &str, extra: &str| {
            format!("[[{table}]]\nfigi = \"{figi}\"\ndate = \"2021-11-05\"\n{extra}\n")
        };
        for (text, why) in [
            (entry("drop_dividend", "NOPE", ""), "NOPE has no prices"),
            (
                entry("distribution", "NOPE", "ratio = 1.5"),
                "NOPE has no prices",
            ),
            (entry("distribution", "F1", ""), "ratio"),
            (entry("distribution", "F1", "ratio = 0"), "ratio"),
            (entry("distribution", "F1", "ratio = -1.5"), "ratio"),
            (entry("distribution", "F1", "ratio = nan"), "ratio"),
            (entry("distribution", "F1", "ratio = inf"), "ratio"),
            (entry("distribution", "F1", "ratio = \"1.5\""), "ratio"),
            (
                entry("drop_dividend", "F1", "").replace("2021-11-05", "5 Nov"),
                "5 Nov",
            ),
            (entry("exlude", "F1", ""), "`exlude`"),
            ("[exclude]\nfigi = \"F1\"\n".to_owned(), "`exclude`"),
        ] {
            let err = reviews_of(&text).unwrap_err();
            assert!(err.contains(why), "{err} for {text}");
        }
    }

    #[test]
    fn an_unparsed_body_fails_its_chunk_and_replaces_its_ok_row() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = Manifest::open(&dir.path().join("manifest.db")).unwrap();
        let quality = QualityLog::new("ishares", NaiveDate::from_ymd_opt(2026, 10, 14).unwrap());
        let key = ("ishares", "IWF", "latest-2026-10-14");
        // What a 200 HTML page leaves behind: the chunk `fetched`, and the fetcher's OK row.
        manifest.begin_fetch(key).unwrap();
        let landed = Landed {
            path: "/raw/page.csv.zst".into(),
            sha256: "ab".into(),
            bytes: 2,
            new: true,
        };
        manifest.fetched(key, 200, Utc::now(), &landed).unwrap();
        let dq = |level, notes: Option<&str>| Row {
            source: SourceSpec::ISHARES.label,
            dataset: "etf_holdings".into(),
            entity: "IWF".into(),
            chunk: "latest-2026-10-14".into(),
            level,
            attempts: 1,
            notes: notes.map(Into::into),
        };
        quality.push(dq(Level::Ok, None));

        let why = "no 'Fund Holdings as of' line (not a holdings file)";
        let (label, dataset) = (SourceSpec::ISHARES.label, "etf_holdings");
        reject_body(&manifest, &quality, label, dataset, key, why).unwrap();

        assert_eq!(manifest.status(key).unwrap(), Some(Status::Failed));
        // One FAIL row and no OK: the lake rejects two rows with one key (see `QualityLog::replace`).
        assert_eq!(quality.rows(), [dq(Level::Fail, Some(why))]);
    }

    const NASDAQ: &str = include_str!("../tests/fixtures/nasdaqlisted.csv");
    const OTHER: &str = include_str!("../tests/fixtures/otherlisted.csv");
    const PAGE: &str = "<html><body>Maintenance</body></html>";

    /// Serve `script` (status, body), one response per connection, in order.
    async fn serve(script: Vec<(u16, &'static str)>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            for (status, body) in script {
                let (mut sock, _) = listener.accept().await.unwrap();
                let _ = sock.read(&mut vec![0; 4096]).await.unwrap();
                let resp = format!(
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });
        base
    }

    /// A Nasdaq Trader fetcher with test-sized waits, and the manifest and log it writes to.
    fn listings_fetcher(dir: &std::path::Path) -> (Fetcher, Arc<Manifest>, QualityLog) {
        let manifest = Arc::new(Manifest::open(&dir.join("manifest.db")).unwrap());
        let quality = QualityLog::new("listings", NaiveDate::from_ymd_opt(2026, 10, 14).unwrap());
        let spec = SourceSpec {
            base_backoff: Duration::from_millis(1),
            rate_limit_backoff: Duration::from_millis(1),
            rate: 1000.0,
            ..SourceSpec::NASDAQTRADER
        };
        let fetcher = Fetcher::new(
            spec,
            "test",
            manifest.clone(),
            dir.join("raw"),
            quality.clone(),
        )
        .unwrap();
        (fetcher, manifest, quality)
    }

    #[tokio::test]
    async fn a_rejected_listing_fails_its_chunk_and_a_later_good_day_heals_it() {
        let dir = tempfile::tempdir().unwrap();
        let (fetcher, manifest, quality) = listings_fetcher(dir.path());
        // Day 1: a maintenance page in place of otherlisted. Day 2: both files are good.
        let script = vec![(200, NASDAQ), (200, PAGE), (200, NASDAQ), (200, OTHER)];
        let base = serve(script).await;
        let (n, o) = (format!("{base}/n"), format!("{base}/o"));
        let files = [("nasdaqlisted", n.as_str()), ("otherlisted", o.as_str())];
        let (d14, d15) = ("latest-2026-10-14", "latest-2026-10-15");
        let status = |kind: &str, chunk: &str| manifest.status(("nasdaqtrader", kind, chunk));

        let failed = archive_listings(&fetcher, &manifest, &quality, d14, &files).await;
        let failed = failed.unwrap();
        assert_eq!(failed.len(), 1, "{failed:?}");
        assert!(
            failed.iter().all(|f| f.starts_with("otherlisted: ")),
            "{failed:?}"
        );
        // The good file stays `fetched` (kept raw); the bad one goes back to `failed`.
        assert_eq!(status("nasdaqlisted", d14).unwrap(), Some(Status::Fetched));
        assert_eq!(status("otherlisted", d14).unwrap(), Some(Status::Failed));
        // One row per chunk: the FAIL replaced the fetch's OK row (the lake rejects a repeated key).
        let rows = quality.rows();
        let seen: Vec<_> = rows.iter().map(|r| (r.entity.as_str(), r.level)).collect();
        assert_eq!(
            seen,
            [("nasdaqlisted", Level::Ok), ("otherlisted", Level::Fail)]
        );
        assert!(
            rows.iter()
                .all(|r| r.source == "NasdaqTrader" && r.dataset == "listings")
        );

        // The next day's good file closes the failed day, which is never retried.
        let failed = archive_listings(&fetcher, &manifest, &quality, d15, &files).await;
        assert_eq!(failed.unwrap(), Vec::<String>::new());
        assert_eq!(status("otherlisted", d14).unwrap(), Some(Status::Gone));
        assert_eq!(status("otherlisted", d15).unwrap(), Some(Status::Fetched));
        assert_eq!(status("nasdaqlisted", d14).unwrap(), Some(Status::Fetched));

        // A re-run of a day that is done sends no request (the script is spent) and changes
        // nothing: a request would fail, and leave a FAIL row and a `failed` chunk.
        let logged = quality.rows().len();
        let failed = archive_listings(&fetcher, &manifest, &quality, d15, &files).await;
        assert_eq!(failed.unwrap(), Vec::<String>::new());
        assert_eq!(quality.rows().len(), logged);
        assert_eq!(status("otherlisted", d15).unwrap(), Some(Status::Fetched));
    }

    #[tokio::test]
    async fn a_refusal_stops_the_source_and_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let (fetcher, manifest, quality) = listings_fetcher(dir.path());
        // Only the first request is answered: a second would find nobody listening.
        let base = serve(vec![(403, "")]).await;
        let (n, o) = (format!("{base}/n"), format!("{base}/o"));
        let files = [("nasdaqlisted", n.as_str()), ("otherlisted", o.as_str())];
        let day = "latest-2026-10-14";

        let failed = archive_listings(&fetcher, &manifest, &quality, day, &files).await;
        let failed = failed.unwrap();
        assert_eq!(failed.len(), 1, "{failed:?}");
        assert!(
            failed.iter().all(|f| f.starts_with("nasdaqlisted: ")),
            "{failed:?}"
        );
        let status = |kind: &str| manifest.status(("nasdaqtrader", kind, day)).unwrap();
        assert_eq!(status("nasdaqlisted"), Some(Status::Failed));
        assert_eq!(status("otherlisted"), None, "not tried after a refusal");
        // The refusal's FAIL row is kept for the caller to write.
        let seen: Vec<_> = quality
            .rows()
            .iter()
            .map(|r| (r.entity.clone(), r.level))
            .collect();
        assert_eq!(seen, [("nasdaqlisted".to_owned(), Level::Fail)]);
    }
}
