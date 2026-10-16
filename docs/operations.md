# Operations

How the scheduled jobs run on this box. It is Debian, natively, with no containers (owner,
2026-10-12); the Unraid deployment is a later phase. Today there is one job, the daily archive
of the two sources that serve only their latest file. The convention for any later job is in
[`15-ai-dev-workflow`](../.claude/skills/15-ai-dev-workflow/SKILL.md) (Scheduling).

## The daily job

| Piece | What |
|---|---|
| Script | [`ops/daily.sh`](../ops/daily.sh) |
| Units | [`quant-daily.service`](../ops/systemd/quant-daily.service) and [`quant-daily.timer`](../ops/systemd/quant-daily.timer), installed as systemd user units that link into this checkout (see [The job runs this checkout](#the-job-runs-this-checkout)) |
| Schedule | every day at 21:00 New York time; `Persistent=true`, so a run missed while the box was off starts at the next boot |
| Commands | `quant-ingest ishares snapshot`, then `quant-ingest listings archive`, then `quant-ingest gates g1 g5`; all three always run |
| Result | the service fails if any of the three exits non-zero; the journal says which and why, except for a lock timeout, which prints nothing (see [Logs](#logs)) |
| Environment | `ops/daily.sh` loads `.env` and sets `QUANT_REGISTRY_PATH` and `LAKE_IO_BIN`; nothing else does |
| Lock | the three commands run under `flock -w 3600 $QUANT_STATE/locks/jobs.lock` (see [The job lock](#the-job-lock)) |

**Why every day.** iShares and Nasdaq Trader serve only their latest file, so a file that is
not archived before the next one replaces it is lost for good (DECISIONS D13, D20). The iShares
snapshot is checked daily and every new as-of date is kept (D2, amended 2026-10-14); that is 2
requests a day, and 2 more for Nasdaq Trader. The October month-end file is one of them: it can
be fetched only until the next business day's file replaces it.

**Why 21:00.** Nasdaq Trader created its files at 18:01 ET on the one day observed. The time
at which iShares publishes is not known yet: at 22:06 ET on 2026-10-14 its latest files were still
the ones as of 2026-10-13. The [first two weeks](#the-first-two-weeks) measure it.

The gates `g1 g5` check what the two commands wrote: G1 the manifest (no failed chunk, raw
hashes present), G5 the archived holdings (unresolved identifiers, truncated files). They are not
the full gate run, see [Before a panel build](#before-a-panel-build).

## Install

```bash
cd /opt/juniquant
export PATH="$HOME/.cargo/bin:$PATH"
cargo build --release -p ingest        # the job runs target/release/quant-ingest
loginctl show-user nico -p Linger      # must print Linger=yes
systemctl --user link /opt/juniquant/ops/systemd/quant-daily.service /opt/juniquant/ops/systemd/quant-daily.timer
systemctl --user enable --now quant-daily.timer
systemctl --user list-timers quant-daily.timer
```

- `NEXT` shows 21:00, tonight's or tomorrow's.
- `link` links the unit files instead of copying them. After editing one in `ops/systemd/`, run
  `systemctl --user daemon-reload`.
- **Linger** keeps the user manager, and so the timer, running without a login. If it prints
  `Linger=no`, run `loginctl enable-linger nico` once (done on 2026-10-14; it needed no sudo).
- The job needs `.env` with `QUANT_ROOT`, `QUANT_STATE`, `QUANT_CONFIG` and `EODHD_API_KEY`
  (`setup()` requires the key although neither source makes an EODHD call).

## The job runs this checkout

The unit files are links into `/opt/juniquant`, and at 21:00 the job runs whatever the working
tree holds: `ops/daily.sh`, and the untracked `target/release/quant-ingest` from the branch that
built it last. Until it is merged, `ops/` exists only on `steps-1-7`.

- Keep this checkout on a branch that contains `ops/` (`steps-1-7` and its descendants, or `main`
  after the merge). A `git switch` to `main` or `design-security-id` deletes `ops/daily.sh` and the
  unit files: the next 21:00 run fails with `status=203/EXEC`, and after the next reload or boot
  the timer is gone.
- Do not run `cargo build --release` on another branch, or within minutes of 21:00. A binary
  built on `main` or `design-security-id` has no `listings archive` (the run fails) and an
  `ishares snapshot` that exits 0 when a fetch fails (a lost file goes unnoticed). And a run that
  starts while cargo replaces the binary finds none.

Such a failure is loud, but it shows only at the next session start or `is-failed` check, and each
missed evening loses that day's files.

## Check that it runs

```bash
systemctl --user list-timers quant-daily.timer       # NEXT is the coming 21:00, LAST the previous run
systemctl --user show -p Result quant-daily.service  # Result=success after a good run
systemctl --user is-failed quant-daily.service       # prints "failed" after a bad one
loginctl show-user nico -p Linger                    # Linger=yes
```

`.claude/skills/15-ai-dev-workflow/scripts/session-start.sh` warns when the service has failed
or the timer is not active.

## Logs

```bash
journalctl --user -u quant-daily -n 50            # the last run
journalctl --user -u quant-daily --since yesterday
```

Each command's own output is in the journal, and a failure ends its part with
`quant-ingest: <reason>`. A failed fetch is also a row in `data_quality`
(`source` `iShares`, `NasdaqTrader` or `Gate`).

The one failure with no reason line is a lock timeout. `flock -w 3600` gives up after an hour,
prints nothing and exits 1, so the journal has only systemd's `status=1/FAILURE` and
`Failed with result 'exit-code'` lines. Look for a rebuild that held `jobs.lock` (see
[The job lock](#the-job-lock)).

A good run (2026-10-14, abridged) prints one `ishares:` line per fund, with the as-of date of the
file, the compaction, one `listings:` line per file, with its creation stamp, and then the G1 and
G5 checks, all `OK`:

```text
ishares: IWF as of 2026-10-13 (usable 2026-10-14): 371 holdings, 0 without FIGI, dropped {"not_common": 1, "not_equity": 4}
ishares: IWP as of 2026-10-13 (usable 2026-10-14): 270 holdings, 0 without FIGI, dropped {"not_common": 1, "not_equity": 5}
ishares: compaction Written { rows: 1282, duplicates: 0 }
listings: nasdaqlisted created 2026-10-14 18:01, 349417 bytes
listings: otherlisted created 2026-10-14 18:01, 542379 bytes
G1 raw_hashes             OK   0 of 18034 distinct raw_sha256 in prices, splits, dividends and etf_holdings not in the manifest
G5 unresolved             OK   0 of 4 snapshots over 1% of rows or 0.5% of weight without a FIGI
```

## Run it by hand

> **Do not run `ishares snapshot` or `listings archive` between 20:00 and 21:00 ET.** Both name
> their chunk after the evening they archive: the New York date of the run, or the day before for
> a run before 20:00 ET (a boot catch-up, a retry after midnight). A chunk that was fetched is
> never fetched again. The sources regenerate their files late in the day (Nasdaq Trader at about
> 18:01 ET, from one observation; the iShares time is not known yet), so a run between 20:00 and
> 21:00 can land a file not yet regenerated under that evening's id. The 21:00 run then skips it,
> and that day's file is lost for good, because the sources serve only the latest file. Use
> `systemctl --user start quant-daily.service`, not the bare commands: the service loads `.env`,
> sets the registry path and takes the job lock.

Outside 20:00-21:00 ET:

```bash
systemctl --user start quant-daily.service        # returns when the run has ended
systemctl --user show -p Result quant-daily.service
journalctl --user -u quant-daily -n 40
```

A second run on the same night is safe: a chunk that was fetched is skipped, and one that
failed is fetched again. A later good run also closes the earlier failed days in the manifest, so
G1 and G5 go green again.

## The job lock

Lake locks are per dataset and do not wait: a second writer of a dataset dies with `LockHeld`.
The job lock `$QUANT_STATE/locks/jobs.lock` (`/srv/quant/state/locks/jobs.lock`) queues whole
jobs instead. The daily job takes it and waits up to an hour. So does every manual lake rebuild:

```bash
flock -w 3600 /srv/quant/state/locks/jobs.lock <command>
```

A rebuild still running at 21:00 then holds the timer back instead of killing either job, and
a rebuild started during the daily job waits for it. If a rebuild outlasts the wait, the daily
job fails (`flock` exits 1 without a message, see [Logs](#logs)). Start the service once the
rebuild has ended, before 20:00 ET the next day: until then the run files the missed evening's
files under that evening's chunk id (see the warning under [Run it by hand](#run-it-by-hand)).

## Before a panel build

The daily job rewrites `etf_holdings` every day, and `preflight()` accepts a gate's verdict only
if its run started after the last write to the lake (`data_quality` aside). After the daily job the
verdicts of G0, G2, G3, G6, G7 and G9 are therefore stale, and `gates g1 g5` refreshes only G1 and
G5. A panel build runs the full `gates` first, then `preflight()`, and does not start on a HARD
fail:

```bash
# once per checkout: cargo build --release -p lake   (builds lake-io, which preflight.jl needs;
# Install builds only ingest, and the daily job does not use lake-io)
cd /opt/juniquant && set -a && . ./.env && set +a
export PATH="$HOME/.cargo/bin:$PATH" QUANT_REGISTRY_PATH=/opt/juniquant/schemas/registry.json LAKE_IO_BIN=/opt/juniquant/target/release/lake-io
flock -w 3600 /srv/quant/state/locks/jobs.lock ./target/release/quant-ingest gates
julia --project=features features/bin/preflight.jl
```

## The first two weeks

From 2026-10-14, until the timer has proved itself. The first run, started by hand on 2026-10-14
at 22:06 ET, kept the files as of 2026-10-13 (one observation), so a file seems to be published
the day after its as-of date. Then the query's first line, 2026-10-14, appears after the run of
2026-10-15, and the tenth business day, 2026-10-27, after the run of 2026-10-28.

- Each morning, `journalctl --user -u quant-daily --since yesterday` shows the 21:00 run ending
  in `Finished quant-daily.service`. A failed run ends in `Failed with result` instead, preceded
  by a `quant-ingest:` line unless it was a lock timeout.
- On a weekend or holiday the sources are expected to serve the last business day's files again
  (iShares served Friday's on Sunday 2026-10-11; Nasdaq Trader is still to verify, see
  `SOURCES.md`). Then the `ishares:` lines repeat the previous as-of date, the `listings:` lines
  the previous creation stamp, and the compaction line counts the repeated rows as dropped.
  `duplicates` is a running total over every stage file: each night that repeats an as-of date
  adds the two files' holdings (641 at 2026-10-13's counts), it never returns to 0, and `rows`
  stays what it was the night before. With the one-day lag seen so far, Saturday's run brings
  Friday's file and Sunday's and Monday's runs repeat it (641 after Sunday 10-18, 1,282 after
  Monday 10-19). That is not a failure. The first weekend is 2026-10-17/18.
- After 10 business days, this query must show every business day once for each ETF
  (`export PATH="$HOME/.duckdb/cli/latest:$PATH"`):

  ```sql
  SELECT etf, snapshot_date, count(*) n FROM read_parquet('/srv/quant/lake/etf_holdings/*/*.parquet', hive_partitioning=true)
  WHERE snapshot_date >= DATE '2026-10-14' GROUP BY ALL ORDER BY 2, 1;
  ```

- If an as-of date is missing, iShares replaces its file before 21:00. Tell the owner and add a
  morning run, whose chunk id then needs the hour.

## Uninstall

```bash
systemctl --user stop quant-daily.timer
systemctl --user disable quant-daily.timer quant-daily.service
```

This removes the links that `link` and `enable` made; the files in `ops/systemd/` stay. Linger
stays on; `loginctl disable-linger nico` turns it off.
