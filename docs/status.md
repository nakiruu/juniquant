# Project status

Where the build stands, what is verified and what is still open. This is the page to update
at the end of every work session. The build order and quality bar are in
[`INFRASTRUCTURE-PLAN.md`](INFRASTRUCTURE-PLAN.md); the specification is in
[`../.claude/skills/`](../.claude/skills/).

_Last updated: 2026-10-14, branch `steps-1-7`._

**Current phase: I2, ingestion and the 15+ year backfill, up to the owner's review of the
survivorship report.** Foundation and shared contracts (I0, I1) are done and merged. Probes
P1-P6 are run and the common ingest infrastructure is built. On 2026-10-14 every quality gate
G0-G9 was built, and `preflight()` passes on the lake of 2026-10-13 (data end 2026-10-09), in
commits `caaba32` and `3337c25`. The branch `design-security-id` (38 commits) was pushed the
same day. The plan for the next steps is
[`superpowers/plans/2026-10-14-steps-1-7.md`](superpowers/plans/2026-10-14-steps-1-7.md), on
branch `steps-1-7`: I2 closes when the owner reviews the survivorship report (plan Step 2), and
I3 (the panel) is next after Steps 2-5. Nothing downstream of the lake (panel, models,
portfolio, execution) exists yet.

Legend: **Done** = implemented, tested, merged to `main`. **WIP** = code exists but is not
merged, or is not yet exercised against the live source. **Spec only** = specified in a skill,
no implementation (skill `scripts/` hold non-normative sketches).

## By phase

| Phase | What | State |
|---|---|---|
| I0 | Repository foundation: Cargo and Julia workspaces, strict lints, `make check`, CI, pre-commit constitution hook | **Done** |
| I1 | Shared contracts: `symbols`, `calendar`, `lake`, schema registry, Julia `NYSECalendar` and `LakeIO` | **Done** (merged 2026-10-11) |
| I2 | Probes, common ingest infrastructure, per-source workers, the backfill | **In progress**; closes when the owner reviews the survivorship report (plan Step 2); components below |
| I3 | Universe and panel (Julia) | Spec only; next after plan Steps 2-5 |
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
| W6 EDGAR (fundamentals, filing events, delistings, CIK side of `security_master`) | | Spec only | Bulk file format settled by P5 |
| W7 FRED / ALFRED (`macro`) | | Spec only | Vintage behaviour settled by P6 |
| W8 iShares holdings (`etf_holdings`) | `quant-ingest ishares snapshot` | **WIP** | Fails loudly and heals G1 and G5 (`6dbcad3`, `daf9657`); installed 2026-10-14 to run daily at 21:00 New York time from a systemd timer, first scheduled run 2026-10-15 ([`operations.md`](operations.md)) |
| W9 Listings (`listings`) | `quant-ingest listings archive` | **WIP** | Raw archive of the Nasdaq Trader symbol directories since 2026-10-14 (`cd3570c`), and installed to run daily from the same timer; the parse into `listings` is a later replay of the raw files (DECISIONS D13) |
| Quality gates G0-G9 | `ingest/src/gates.rs`, `features/src/preflight.jl`, `config/quality_gates.toml` | **WIP** | All built 2026-10-14 (`caaba32`, `3337c25`); `preflight()` passes on the lake of 2026-10-13 (data end 2026-10-09); G10 applies only with a second price source |
| Panel, models, regime, overlay, portfolio, backtest, ledger, trade summary | | Spec only | |
| Execution, lock monitor, audit journal, Schwab client | | Spec only | The calendar and symbol crates are the only parts built; the lock rule has golden fixtures and Julia oracles |
| Dashboard | | Spec only | |

## Quality gates that pass today

`make check` runs Rust format, clippy (`-D warnings`), tests and rustdoc; Julia parse checks,
golden fixtures and package tests; the schema registry check; markdown and link checks; and the
pre-commit hook's own tests. `cargo test --workspace` passed on `i2-probes` on 2026-10-11, when
the W5 code was still uncommitted (not rerun for this update).

## Open items

**Probes**

- P7 (iShares history depth) and P8 (Form 25 timing) have not run. P7 gates the universe start
  and the holdings backfill (DECISIONS D1).
- P4: EODHD's publication time for a trading day is unmeasured; rerun on a weekday evening.
- P5: confirm the nightly regeneration of the EDGAR bulk zips (HEAD on two consecutive days).
- Details and decisions: [`probes/README.md`](probes/README.md).

**Owner decisions and actions**

- Shares outstanding for multi-class issuers such as BRK (P5 finding).
- ICE BofA credit spreads were deferred in P6; confirm.
- `.env` holds the variable names but `FRED_API_KEY` and `SEC_EDGAR_EMAIL` are still to be
  filled in; `QUANT_ROOT`, `QUANT_STATE` and the disk budget must be set before a backfill.
- `config/fractional_eligible.toml` is seeded by the owner (D9); until then the Bootstrap tier
  trades nothing.
- Check the ICE Global Personal Trading Policy for pre-clearance terms before live trading.

**Known shortcuts** (each is a `shortcut:` comment in the code)

- Manifest uses one SQLite connection behind a mutex (`ingest/src/infra/manifest.rs`).
- Compaction rebuilds every partition of a dataset and fails on a duplicate key across stage
  files; the daily bulk chunks need a "later stage file wins" rule (`ingest/src/infra/stage.rs`).
- Probes use blocking HTTP and a fixed interval instead of the production bucket.

**Documentation debt**

- [`operations.md`](operations.md) covers the daily timer; the Unraid deployment, backups and
  halts are planned for the execution phase.
- `docs/data.md` will gain a generated dataset table from `schemas/registry.json`.
- `docs/adr/` is empty: no non-constitutional decision has needed a record beyond `DECISIONS.md`.

## Next steps

The plan is [`superpowers/plans/2026-10-14-steps-1-7.md`](superpowers/plans/2026-10-14-steps-1-7.md).

1. Step 1 (this branch): `ishares snapshot` fails loudly and heals G1 and G5, the Nasdaq Trader
   files are archived raw, and the daily timer, installed 2026-10-14 (first scheduled run
   2026-10-15), runs both. Its first two weeks are checked as
   [`operations.md`](operations.md) says; the October month-end file must not be missed.
2. Step 2: survivorship measured against EDGAR; the owner reviews the report, which closes I2.
3. Steps 3-5: spin-off share counts, revenue TTM across tags and filers, and the owner decisions
   O7-O11 written into `DECISIONS.md` and the skills.
4. Phase I3: the panel (plan Step 6), then I4 (plan Step 7).

See also the 2026-10-10 [session handoff](../handoff101026.md) (historical).
