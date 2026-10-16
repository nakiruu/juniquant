# Project status

Where the build stands, what is verified and what is still open. This is the page to update
at the end of every work session. The build order and quality bar are in
[`INFRASTRUCTURE-PLAN.md`](INFRASTRUCTURE-PLAN.md); the specification is in
[`../.claude/skills/`](../.claude/skills/).

_Last updated: 2026-10-16, branch `steps-1-7`._

**Current phase: I2, ingestion and the 15+ year backfill, up to the owner's review of the
survivorship report.** Foundation and shared contracts (I0, I1) are done and merged. Probes
P1-P6 are run and the common ingest infrastructure is built. On 2026-10-14 every quality gate
G0-G9 was built, in commits `caaba32` and `3337c25`. The branch `design-security-id` (38 commits)
was pushed the same day. The plan for the next steps is
[`superpowers/plans/2026-10-14-steps-1-7.md`](superpowers/plans/2026-10-14-steps-1-7.md), on
branch `steps-1-7`: its Steps 1-4 are built and Step 5's memo is written (commits under
[Next steps](#next-steps)), and five owner reviews wait ([Owner reviews
waiting](#open-items)). I2 closes when the owner signs off the survivorship packet (O3), and I3
(the panel, plan Step 6) starts after the reviews. Nothing downstream of the lake (panel,
models, portfolio, execution) exists yet.

Legend: **Done** = implemented, tested, merged to `main`. **WIP** = code exists but is not
merged, or is not yet exercised against the live source. **Spec only** = specified in a skill,
no implementation (skill `scripts/` hold non-normative sketches).

## By phase

| Phase | What | State |
|---|---|---|
| I0 | Repository foundation: Cargo and Julia workspaces, strict lints, `make check`, CI, pre-commit constitution hook | **Done** |
| I1 | Shared contracts: `symbols`, `calendar`, `lake`, schema registry, Julia `NYSECalendar` and `LakeIO` | **Done** (merged 2026-10-11) |
| I2 | Probes, common ingest infrastructure, per-source workers, the backfill | **In progress**; closes when the owner reviews the survivorship report (plan Step 2); components below |
| I3 | Universe and panel (Julia) | Spec only; next after the owner reviews of plan Steps 2-5 |
| I4 | GSPQR training, TCP, EVT, regime | Spec only |
| Later | Portfolio, CPCV backtest, ledger, dashboard, execution | Spec only |

## By component

| Component | Path | State | Notes |
|---|---|---|---|
| Canonical tickers, symbol map, lock groups | [`symbols/`](../symbols/README.md) | **Done** | Fixtures are the authority; dated ticker holdings (DECISIONS B5) |
| NYSE calendar (Rust) | [`calendar/`](../calendar/README.md) | **Done** | Reproduces the golden fixtures and the 1990-2100 holiday list |
| NYSE calendar (Julia) | [`julia/NYSECalendar`](../julia/NYSECalendar/README.md) | **Done** | Twin of the Rust crate; read-only |
| Lake I/O, schema registry | [`lake/`](../lake/README.md), [`schemas/`](../schemas/) | **Done** | 36 datasets registered; atomic writes, merge on primary key, date-filtered reads |
| Julia lake access | [`julia/LakeIO`](../julia/LakeIO/src/LakeIO.jl) | **Done** | Goes through the Rust `lake-io` binary over Arrow IPC |
| Probe harness, probes P1-P6 | [`ingest/src/probe/`](../ingest/src/probe/), [`probes/`](probes/README.md) | **Done** | Results recorded; open items below |
| Common ingest infrastructure | [`ingest/src/infra/`](../ingest/README.md) | **Done** | Landing zone, manifest, rate buckets, retry, stage and compact, quality log |
| W5 EODHD prices, splits, dividends | `ingest/src/eodhd.rs`, `quant-ingest eodhd backfill` | **WIP** | Committed and run in full: the lake of 2026-10-13 (data end 2026-10-09) passes `preflight()`; on `design-security-id`, not merged to `main` |
| W6 EDGAR (fundamentals, filing events, delistings, CIK side of `security_master`) | `ingest/src/edgar.rs`, `ingest/src/edgar/`, `quant-ingest edgar` (fetch, fundamentals, events, sic, delistings, daily) | **WIP** | Run in full on the lake of 2026-10-13; fundamentals rebuilt 2026-10-15 and 2026-10-16 (the TTM fixes of Step 4 and the final review) |
| W7 FRED / ALFRED (`macro`) | `ingest/src/alfred.rs`, `quant-ingest macro` (backfill, daily) | **WIP** | Backfilled 2026-10-12; daily runs not scheduled |
| W8 iShares holdings (`etf_holdings`) | `quant-ingest ishares snapshot` | **WIP** | Fails loudly and heals G1 and G5 (`6dbcad3`, `daf9657`; an interrupted day and an unresolved holding heal too, `b46fce8`); installed 2026-10-14 to run daily at 21:00 New York time from a systemd timer, first scheduled run 2026-10-15 ([`operations.md`](operations.md)) |
| W9 Listings (`listings`) | `quant-ingest listings archive` | **WIP** | Raw archive of the Nasdaq Trader symbol directories since 2026-10-14 (`cd3570c`), and installed to run daily from the same timer; the parse into `listings` is a later replay of the raw files (DECISIONS D13) |
| Quality gates G0-G9 | `ingest/src/gates.rs`, `features/src/preflight.jl`, `config/quality_gates.toml` | **WIP** | All built 2026-10-14 (`caaba32`, `3337c25`); this branch adds G8 `edgar_survivorship` (`a50c7d0`), G2 `day_mismatch` (`e276fb4`, `b492c92`) and G7 `ttm_below_quarter` (`89c4a77`); `preflight()` passes on the lake of 2026-10-16 (fundamentals and universe rebuilt that day, data end 2026-10-09); G10 applies only with a second price source |
| Panel, models, regime, overlay, portfolio, backtest, ledger, trade summary | | Spec only | |
| Execution, lock monitor, audit journal, Schwab client | | Spec only | The calendar and symbol crates are the only parts built; the lock rule has golden fixtures and Julia oracles |
| Dashboard | | Spec only | |

## Quality gates that pass today

`make check` runs Rust format, clippy (`-D warnings`), tests and rustdoc; Julia parse checks,
golden fixtures and package tests; the schema registry check; markdown and link checks; and the
pre-commit hook's own tests. On 2026-10-16 (`steps-1-7`, the final review's fix wave)
`cargo test --workspace` (247 tests), clippy, format, rustdoc, the Features tests (1,147) and
`make schemas-check md-check` passed.

## `sp_ratio` inputs, measured 2026-10-16

Plan Task 4.4, for the owner's decisions O7 and O8. The numbers are the share of eligible
universe rows with a `revenue_ttm`, measured on the lake after Tasks 4.1 and 4.2
(`fundamentals` of 2026-10-15). The "before" figures are the plan's, from before Task 4.1. Its
fallback had no age limit. The 455-day query without its limit, on today's lake, matches the
five figures the plan states (its range ends and 2018); the plan gives no interior years, so
those cannot be compared.

| Years | Latest filing, before | Latest filing, now | Fallback, before (any age) | Fallback within 455 days, now |
|---|---|---|---|---|
| 2012-17 | 75.7-81.1% | 77.2-82.4% | 81.0-86.6% | 80.7-84.7% |
| 2018 | 62.0% | 82.2% | 86.2% | 84.1% |
| 2019 | 73.0% | 88.4% | 91.2-93.6% (2019-26) | 90.2% |
| 2020-26 | 85.2-88.2% | 88.0-90.0% | see 2019 | 90.7-92.1% |

- **Pass marks:**
  - on the latest filing, 2018 (82.2%) is within 3 points of 2017 (81.6%): **pass**;
  - with the 455-day fallback, 2013-18 sit at 83.8-84.7%, short of 85% by 1,213-4,477 rows a
    year: **fail**. 2019-26 pass.
- **The 2018 misses, 72,216 rows:**
  - 50,401 rows (246 securities) have fundamentals but no revenue TTM yet: banks 19,612 rows
    (96 securities), REITs 11,897 (52) and one real-estate name 251, pharma 3,944 (26), oil
    and gas 3,478 (15), brokers, personal credit, investment advice and other finance services
    3,349 (16, no insurer),
    utilities 2,469 (14), other 5,401 (26);
  - 9,299 rows (55 securities) have a newest TTM older than 455 days;
  - 12,516 rows (77 securities) have no fundamentals row yet.
- **Revenue-like tags (for O8)**, in 200 sampled 2018 filers with a null `revenues` row. Only 68
  of the 200 are eligible on any 2018 day, so these are filer counts, not universe rows:
  - 78 of the 200 report none of the six tags in 2017-19; 56 of those 78 are financial;
  - the top candidates are bank lines. With filer counts: `InterestIncomeExpenseNet` 102
    (21 of them non-financial, where it is net interest, not revenue),
    `InterestAndDividendIncomeOperating` 77, `NoninterestIncome` 75,
    `InterestIncomeExpenseAfterProvisionForLoanLoss` 74, `InterestAndFeeIncomeLoansAndLeases` 64;
  - the full list and the method are in the Task 4.4 report,
    `/srv/quant/reports/sp-ratio-inputs-2026-10-16.md` (outside the repository).

## Open items

**Probes**

- P7 (iShares history depth) ran 2026-10-11: no history over HTTP, so membership starts at the
  first archived snapshot (D20). P8 (Form 25 timing) has not run.
- P4: EODHD's publication time for a trading day is unmeasured; rerun on a weekday evening.
- P5: confirm the nightly regeneration of the EDGAR bulk zips (HEAD on two consecutive days).
- Details and decisions: [`probes/README.md`](probes/README.md).

**Owner reviews waiting** (the packets are in `/srv/quant/reports/`, outside the repository)

- O3, `i2-review-2026-10-15.md`: sign off I2 on the measured EDGAR coverage and the
  survivorship caveat (plan Task 2.3). Unblocks: I2 closes.
- O4, `split_distributions-2026-10-15.csv`: the rule that tells share splits from
  distributions, and its borderline rows (Task 3.1). Unblocks: the universe's share counts stand
  as built, or one constant changes and J9 reruns.
- O5, `price-review-3-2026-10-15.md` and `price-review-3-2026-10-15.csv`: the 266 day-mismatch
  days (117 on eligible rows): accept the day, drop a duplicate dividend or add a distribution
  (Task 3.3). Unblocks: Task 3.3 steps 2-4 (G2 `day_mismatch` with 0 unreviewed days) and the
  reviews that `tri` applies in Step 6.
- O6, `predecessor_candidates.csv` with its cover note `predecessor-candidates-2026-10-16.md`:
  the candidate predecessor filers of 357 securities, 42 of them with eligible days to fill
  (Task 4.3). Unblocks: Task 4.3 steps 5-6, the accepted rows in
  `config/identifier_overrides.csv`, then identity, edgar events, edgar fundamentals, gates, J9,
  gates and preflight.
- O7-O11, `owner-decisions-O7-O11-2026-10-16.md`: `sp_ratio` staleness (O7), more revenue tags
  (O8), the D18 candidate block (O9), the market cap and its upper test (O10) and the first
  GSPQR generation (O11). Unblocks: Task 5.1 steps 2-4 (`DECISIONS.md` and the skills), then
  Step 6, which does not start before O10.

**Owner decisions and actions**

- Shares outstanding for multi-class issuers such as BRK (P5 finding).
- ICE BofA credit spreads were deferred in P6; confirm.
- `.env` holds `FRED_API_KEY` and `SEC_EDGAR_EMAIL` (W7 and identity ran with them).
- `config/fractional_eligible.toml` is seeded by the owner (D9); until then the Bootstrap tier
  trades nothing.
- Check the ICE Global Personal Trading Policy for pre-clearance terms before live trading.

**Known shortcuts** (each is a `shortcut:` comment in the code)

- Manifest uses one SQLite connection behind a mutex (`ingest/src/infra/manifest.rs`).
- Compaction rebuilds every partition of a dataset from all its stage files and keeps the first
  row per primary key in stage-file order (`first_per_key`); the daily bulk chunks need a "later
  stage file wins" rule (`ingest/src/infra/stage.rs`).
- Probes use blocking HTTP and a fixed interval instead of the production bucket.

**Documentation debt**

- [`operations.md`](operations.md) covers the daily timer; the Unraid deployment, backups and
  halts are planned for the execution phase.
- `docs/data.md` will gain a generated dataset table from `schemas/registry.json`.
- `docs/adr/` holds `0001-figi-security-key.md`.

## Next steps

The plan is [`superpowers/plans/2026-10-14-steps-1-7.md`](superpowers/plans/2026-10-14-steps-1-7.md).
Steps 1-4 are built on this branch; what remains waits on the owner reviews above.

1. Step 1, built (`6dbcad3`..`fb7a3aa`, and `b46fce8` from the final review): `ishares snapshot`
   fails loudly and heals G1 and G5, the Nasdaq Trader files are archived raw, and the daily
   timer, installed 2026-10-14 (first scheduled run 2026-10-15), runs both. Its first two weeks
   are checked as [`operations.md`](operations.md) says; the October month-end file must not be
   missed.
2. Step 2, built (`a50c7d0`, `06b7663`): survivorship measured against EDGAR. The owner's O3
   sign-off closes I2.
3. Step 3, built (`b67dac7`..`b492c92`, and `a2dcc25`): distributions stop scaling the share
   count, and G2 lists the day mismatches. Waits for O4 and O5.
4. Step 4, built (`45da863`..`deb8dae`, and `cc3e0eb`, `f069565`): revenue TTM across tags and
   filers, predecessor filers from a reviewed list, the `sp_ratio` inputs measured. Waits for O6.
5. Step 5: the O7-O11 memo is written; the decisions go into `DECISIONS.md` and the skills once
   the owner rules.
6. Phase I3: the panel (plan Step 6), then I4 (plan Step 7).

See also the 2026-10-10 [session handoff](../handoff101026.md) (historical).
