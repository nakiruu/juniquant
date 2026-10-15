# The universe builder on synthetic inputs: windows, split-aligned market cap, percentile ties,
# eligibility precedence, the snapshot join, point-in-time truncation and coverage statuses.
using Features
using Features: percentile_by_date, MIN_HISTORY, edgar_coverage, unresolved_row, write_unresolved,
    broad_universe_caveat, split_terms, near_integer
using Dates
using SHA: sha256
using Test

const S = Union{Missing,String}

function days(n)
    out, d = Date[], Date(2020, 1, 2)
    while length(out) < n
        dayofweek(d) <= 5 && push!(out, d)
        d += Day(1)
    end
    return out
end

const T = days(800)

function inputs(n = length(T))
    a = (figi = fill("A", n), ticker = fill("AAA", n), date = T[1:n], close = fill(10.0, n),
         volume = Union{Missing,Int}[1_000_000 for _ in 1:n])
    b = (figi = fill("B", n), ticker = fill("BBB", n), date = T[1:n], close = fill(1.0, n),
         volume = Union{Missing,Int}[100 for _ in 1:n])
    prices = map(vcat, a, b)
    master = (figi = ["A", "B"], ticker = ["AAA", "BBB"], cik = S["0000000001", missing],
              sic = S["7372", missing])
    fund = (figi = ["A", "B"], filing_date = [T[50], T[50]],
            shares_outstanding = Union{Missing,Float64}[1.0e9, 5.0],
            shares_asof_date = Union{Missing,Date}[T[45], missing])
    splits = (figi = ["A"], ex_date = [T[60]], numerator = [2.0], denominator = [1.0], ratio = [2.0])
    return prices, master, fund, splits
end

row(u, f, d, prices) = only(r for r in eachindex(u.src) if prices.figi[u.src[r]] == f && u.date[r] == d)

@testset "Features" begin
    @testset "sic_sector" begin
        r = [(100, 999, "Consumer Staples"), (800, 899, "Materials")]
        @test sic_sector(r, "0811") == "Materials"
        @test sic_sector(r, "0200") == "Consumer Staples"
        @test sic_sector(r, "9999") === missing
        @test sic_sector(r, missing) === missing
        @test_throws ErrorException sic_sector([(1, 2, "X"), (1, 2, "Y")], "1")
        @test !isempty(load_sic_ranges(joinpath(@__DIR__, "..", "..", "config", "sic_to_gics.toml")))
    end

    @testset "percentile ties" begin
        d = fill(Date(2024), 4)
        @test percentile_by_date(d, Union{Missing,Float64}[1, 2, 2, 3]) == [0, 0.5, 0.5, 1]
        @test percentile_by_date([Date(2024)], Union{Missing,Float64}[5.0]) == [1.0]
    end

    @testset "split_terms" begin
        @test split_terms(2376.0, 1000.0) == (297, 125)  # lowest terms
        @test split_terms(1.5, 1.0) == (3, 2)             # scaled by 10 first
        @test split_terms(1.0563, 1.0) == (10563, 10000)  # scaled by 10^4
        @test split_terms(1.0, 250.0) == (1, 250)
        @test split_terms(1.00001, 1.0) === nothing        # fractional at k = 4
        @test split_terms(1.017, 1.0) == (1017, 1000)       # 1.017 * 1000 is 1016.9999999999999: float noise (SUM 2022-12-14)
        @test split_terms(60000.12345, 1.0) === nothing     # 600001234.5 is a fraction, not noise
        @test split_terms(-4.0, 1.0) === nothing && split_terms(NaN, 1.0) === nothing
    end

    @testset "near_integer" begin
        @test near_integer(2.99999, 1e-4)                                  # 3, rounded
        @test near_integer(2.0001, 1e-4) && !near_integer(2.0005, 1e-4)
        @test near_integer(2.0019, 1e-3) && !near_integer(2.0019, 1e-4)
        @test !near_integer(1.00001, 1e-4) && !near_integer(0.99999, 1e-4)  # n = 1 is no split
        @test near_integer(1000.0, 1e-4) && !near_integer(1001.0, 1e-4)     # n stops at 1000
        @test !near_integer(0.16667, 1e-4)                                  # below 1 there is no n
        @test !near_integer(2.376, 1e-3) && !near_integer(1.841, 1e-3)
    end

    @testset "share_split" begin
        @test share_split(4.0, 1.0)            # 4-for-1
        @test share_split(1.0, 8.0)            # 1-for-8
        @test share_split(1.0, 6.0)            # 1-for-6
        @test share_split(1.0, 250.0)          # 1-for-250
        @test share_split(4.0, 33.0)           # below 1 is a share change: WLH 2013-05-16, 1-for-8.25
        @test share_split(0.888889, 1.0)       # below 1 needs no terms (fractional at k = 4)
        @test share_split(250.0, 1.0)          # (b) 250-for-1: q is 1
        @test share_split(2000.0, 1.0)         # (b) alone: over the cap of (a), the 1.5 of (c) and the 1000 of (d)
        @test share_split(20.0, 19.0)          # (a) the cap on the terms
        @test !share_split(21.0, 10.0)         # (a) one past the cap: PBCT 2007-04-16, 2.1-for-1
        @test share_split(21.0, 20.0)          # 5% stock dividend ((c): q divides 100, r <= 1.5)
        @test share_split(105.0, 100.0)        # 5% written as 105/100
        @test share_split(103.0, 100.0)        # 3% stock dividend
        @test share_split(29.0, 20.0)          # 45%: still under the 1.5 cap
        @test !share_split(31.0, 20.0)         # 55%: over the 1.5 cap
        @test !share_split(239.0, 100.0)       # DD 2025-11-03 like: a whole percentage above 1.5
        @test !share_split(1.63, 1.0)          # VYX 2023-10-17 like
        @test !share_split(41.0, 40.0)         # 2.5%: q = 40 does not divide 100
        @test share_split(1.5, 1.0)            # 3-for-2 written as 1.5/1
        @test share_split(1.1 + 0.2, 1.0)      # 13/10 through the terms and (a), for a ratio of 1 or more
        @test share_split(0.16667, 1.0)        # 1-for-6 written rounded (below 1)
        @test share_split(2.99999, 1.0)        # 3-for-1 written rounded ((d): near an integer)
        @test !share_split(2376.0, 1000.0)     # EBAY 2015-07-20, PayPal
        @test !share_split(1841.0, 1000.0)     # BAX 2015-07-01, Baxalta
        @test !share_split(1.0563, 1.0)
        @test !share_split(2002.0, 1000.0)     # 2.002 is 0.1% from 2: not within 1e-4
        @test !share_split(1001.00001, 1.0)    # within 1e-4 of 1001, but n stops at 1000
        @test !share_split(1.00001, 1.0)       # still fractional at k = 4, and n = 1
        @test !share_split(0.0, 1.0) && !share_split(-4.0, 1.0) && !share_split(4.0, 0.0)
        @test !share_split(-4.0, -1.0)         # a ratio of 4, but neither number is positive
        @test !share_split(NaN, 1.0) && !share_split(4.0, Inf)
    end

    prices, master, fund, splits = inputs()
    u = universe_rows(prices, master, fund, splits, T)
    @testset "trailing metrics" begin
        a = r -> row(u, "A", T[r], prices)
        @test u.history_days[a(1)] == 1 && u.history_days[a(800)] == 800
        @test u.median_dollar_vol_60d[a(39)] === missing
        @test u.median_dollar_vol_60d[a(40)] == 1.0e7
        @test u.market_cap[a(49)] === missing
        @test u.market_cap[a(55)] == 10.0 * 1.0e9
        @test u.market_cap[a(61)] == 10.0 * 2.0e9  # shares carried through the split
        @test u.market_cap[a(400)] === missing  # the count is more than 455 days old
        @test all(ismissing, u.market_cap[[r for r in eachindex(u.src) if prices.figi[u.src[r]] == "B"]])
        @test u.mcap_pct[a(61)] === missing  # one of two names has a cap: under 60% (D21)
        @test all(u.in_scope)
    end

    @testset "point in time" begin
        cut = 500
        keep = findall(<=(T[cut]), prices.date)
        trunc = map(c -> c[keep], prices)
        v = universe_rows(trunc, master, fund, splits, T)
        for r in eachindex(v.src)
            f, d = trunc.figi[v.src[r]], v.date[r]
            s = row(u, f, d, prices)
            @test isequal((v.history_days[r], v.median_dollar_vol_60d[r], v.market_cap[r], v.mcap_pct[r]),
                          (u.history_days[s], u.median_dollar_vol_60d[s], u.market_cap[s], u.mcap_pct[s]))
        end
    end

    @testset "market cap ignores a distribution row" begin
        # 1,000 shares filed on day 1; EBAY's PayPal spin-off, recorded as 2376/1000, on day 3.
        p = (figi = fill("E", 3), ticker = fill("EEE", 3), date = T[1:3], close = [66.29, 66.29, 28.57],
             volume = Union{Missing,Int}[1_000_000 for _ in 1:3])
        m = (figi = ["E"], ticker = ["EEE"], cik = S["0000000005"], sic = S["7372"])
        f = (figi = ["E"], filing_date = [T[1]], shares_outstanding = Union{Missing,Float64}[1000.0],
             shares_asof_date = Union{Missing,Date}[missing])
        s = (figi = ["E"], ex_date = [T[3]], numerator = [2376.0], denominator = [1000.0], ratio = [2.376])
        v = universe_rows(p, m, f, s, T)
        @test v.market_cap[row(v, "E", T[2], p)] == 66.29 * 1000
        @test v.market_cap[row(v, "E", T[3], p)] == 28.57 * 1000  # the count is not 2.376 times larger
        d = (s..., numerator = [21.0], denominator = [20.0], ratio = [1.05])  # a 5% stock dividend does scale it
        w = universe_rows(p, m, f, d, T)
        @test w.market_cap[row(w, "E", T[3], p)] == 28.57 * 1000 * 1.05
    end

    holdings = (etf = ["IWF", "IWP", "IWP", "IWP", "IWP"], figi = S["A", "A", "C", "E", missing],
                ticker = ["AAA", "AAA", "CCC", "EEE", "DDD"],
                snapshot_date = fill(T[789], 5), available_date = fill(T[790], 5),
                weight = Union{Missing,Float64}[1.5, 0.5, 0.1, 0.1, 0.1],
                sector = S["Information Technology", "Cash and/or Derivatives", "-", "-", "-"])
    ranges = [(7370, 7379, "Information Technology")]
    @testset "columns and eligibility" begin
        c = universe_columns(u, eachindex(u.src), prices, master, holdings, ranges)
        at(f, d) = only(i for i in eachindex(c.date) if c.figi[i] == f && c.date[i] == d)
        i = at("A", T[789])
        @test !c.in_iwf[i] && !c.in_iwp[i] && c.snapshot_date[i] === missing
        @test c.sector[i] == "Information Technology" && c.sector_source[i] == "sic_fallback"
        @test c.eligible[i] && c.exclusion_reason[i] === missing
        i = at("A", T[790])
        @test c.in_iwf[i] && c.in_iwp[i] && c.weight_iwf[i] == 1.5 && c.weight_iwp[i] == 0.5
        @test c.snapshot_date[i] == T[789] && c.snapshot_age_days[i] == 1
        @test c.sector_source[i] == "gics_snapshot"
        @test c.eligible[i]  # $10M a day, 790 days, the only market cap: not a member condition
        @test c.exclusion_reason[at("A", T[MIN_HISTORY-1])] == "history"
        j = at("B", T[790])
        @test c.exclusion_reason[j] == "liquidity" && !c.in_iwf[j] && c.snapshot_date[j] == T[789]
        @test c.sector[j] === missing && c.sector_source[j] === missing
    end

    @testset "size floor" begin
        p, m, f, s = inputs()
        m = (m..., cik = S["0000000001", "0000000002"])
        p = (p..., volume = Union{Missing,Int}[fill(1_000_000, 800); fill(10_000_000, 800)])
        # A quarterly filer each: A 1e8 shares at 10 (a 1e9 cap), B 1e10 at 1.
        q = [50, 300, 550, 780]
        f = (figi = [fill("A", 4); fill("B", 4)], filing_date = [T[q]; T[q]],
             shares_outstanding = Union{Missing,Float64}[fill(1.0e8, 4); fill(1.0e10, 4)],
             shares_asof_date = Union{Missing,Date}[missing for _ in 1:8])
        v = universe_rows(p, m, f, s, T)
        c = universe_columns(v, eachindex(v.src), p, m, holdings, ranges)
        i = only(i for i in eachindex(c.date) if c.figi[i] == "A" && c.date[i] == T[790])
        @test c.mcap_pct[i] == 0.0 && c.exclusion_reason[i] == "size" && !c.eligible[i]
        # A share count that makes the median day trade over half the cap is no count.
        g = (f..., shares_outstanding = Union{Missing,Float64}[fill(1000.0, 4); fill(1.0e10, 4)])
        w = universe_rows(p, m, g, s, T)
        @test w.market_cap[row(w, "A", T[790], p)] === missing
        @test w.mcap_pct[row(w, "A", T[790], p)] === missing  # one of two capped: under 60%
    end

    @testset "scope" begin
        p, m, f, s = inputs()
        m = (m..., security_type = S["Common Stock", "ETP"])
        annual = (figi = ["A", "A"], filing_date = [T[100], T[400]], form_type = ["20-F", "10-K"])
        v = universe_rows(p, m, f, s, T; annual = annual)
        c = universe_columns(v, eachindex(v.src), p, m, holdings, ranges)
        at(x, d) = only(i for i in eachindex(c.date) if c.figi[i] == x && c.date[i] == d)
        @test c.exclusion_reason[at("A", T[99])] == "history"
        @test c.exclusion_reason[at("A", T[200])] == "scope"  # a foreign private issuer then
        @test c.eligible[at("A", T[790])]  # a 10-K filer since T[400]
        @test c.exclusion_reason[at("B", T[790])] == "scope"  # an ETF
    end

    @testset "coverage" begin
        pd = Dict("A" => T, "E" => T[1:795])
        dl = (figi = S["E"], delist_class = S["acquired"], est_last_trading_date = [T[797]],
              bankruptcy_filing_date = Union{Missing,Date}[missing])
        m = (figi = ["A", "C", "E"], ticker = ["AAA", "CCC", "EEE"], cik = S["1", missing, "3"])
        cov = coverage_table(holdings, m, pd, dl, T, T[800], DateTime(2026, 10, 12))
        by = Dict(coalesce(f, t) => i for (i, (f, t)) in enumerate(zip(cov.figi, cov.ticker)))
        @test length(cov.ticker) == 4  # A once although in both ETFs
        a = by["A"]
        @test cov.coverage_status[a] == "complete" && cov.terminal_class[a] == "none"
        @test cov.n_member_days[a] == 11 && cov.n_member_days_priced[a] == 11
        @test cov.gap_reason[by["C"]] == "vendor_no_data"
        @test cov.gap_reason[by["DDD"]] == "identity_unresolved" && cov.figi[by["DDD"]] === missing
        e = by["E"]
        @test cov.coverage_status[e] == "terminal_known" && cov.terminal_class[e] == "acquired"
        empty = coverage_table(map(c -> c[1:0], holdings), m, pd, dl, T, T[800], DateTime(2026))
        @test eltype(empty.figi) == S && isempty(empty.ticker)
        other = Dict("A" => [(T[795], T[800], "symbol_reused")])
        c2 = coverage_table(holdings, m, pd, dl, T, T[800], DateTime(2026); rejected = other)
        @test c2.gap_reason[by["A"]] == "symbol_reused"
        bad_bar = Dict("A" => [(T[795], T[795], "foreign_quotes")])
        c3 = coverage_table(holdings, m, pd, dl, T, T[800], DateTime(2026); rejected = bad_bar)
        @test c3.coverage_status[by["A"]] == "complete"
        # Every other security with prices gets a row for its terminal value (D20).
        dl2 = (figi = S["E", "N", "P"],
               delist_class = S["acquired", "delisted_performance", "delisted_performance"],
               est_last_trading_date = [T[797], T[699], T[700]],
               bankruptcy_filing_date = Union{Missing,Date}[missing, missing, missing],
               form25_filing_date = Union{Missing,Date}[missing, T[699], T[700]])
        m2 = (figi = ["A", "C", "E", "N", "P"], ticker = ["AAA", "CCC", "EEE", "NNN", "PPP"],
              cik = S["1", missing, "3", "4", "5"],
              exchange = S["NASDAQ", missing, "NYSE", "NASDAQ", "NYSE MKT"])
        sp = Dict("A" => (T[1], T[800]), "N" => (T[1], T[700]), "P" => (T[1], T[750]),
                  "Q" => (T[1], T[600]))
        c4 = coverage_table(holdings, m2, pd, dl2, T, T[800], DateTime(2026); spans = sp)
        by4 = Dict(coalesce(f, t) => i for (i, (f, t)) in enumerate(zip(c4.figi, c4.ticker)))
        @test length(c4.ticker) == 7  # four member rows, three others; A once
        n, p = by4["N"], by4["P"]
        @test c4.first_member_date[n] === missing && c4.n_member_days[n] == 0
        @test (c4.terminal_class[n], c4.later_price[n], c4.listing_exchange[n]) ==
              ("performance_delist", false, "nasdaq")
        @test c4.coverage_status[n] == "terminal_known"
        @test (c4.terminal_class[p], c4.later_price[p], c4.listing_exchange[p]) ==
              ("performance_delist", true, "nyse_amex")  # 50 days of trade after its Form 25
        @test c4.terminal_class[by4["A"]] == "none" && c4.later_price[by4["A"]] === missing
        q = by4["Q"]  # ends with no delisting row: censored
        @test (c4.terminal_class[q], c4.coverage_status[q], c4.gap_reason[q]) ==
              ("unknown", "gap", "vendor_truncated")
    end

    @testset "G2 rejections" begin
        dq = (source = ["Gate", "Gate", "Gate", "Gate", "Gate", "SEC"],
              check_id = S["G2", "G2", "G2", "G2", "G2", missing],
              run_id = ["r2", "r2", "r2", "r1", "r1", "r3"],
              entity = ["*", "A", "A", "*", "A", "A"],
              chunk = ["spans", "spans $(T[100]) $(T[109]) vendor_wrong_holder",
                       "rows $(T[300]) high < low", "spans", "spans $(T[1]) $(T[799]) reviewed",
                       "spans $(T[1]) $(T[799]) reviewed"])
        rj = g2_rejected(dq)
        @test rj == Dict("A" => [(T[100], T[109], "vendor_wrong_holder"), (T[300], T[300], "rows")])
        @test isempty(g2_rejected(map(c -> c[6:6], dq)))
        p, m, f, s = inputs()
        v = universe_rows(p, m, f, s, T; rejected = rj)
        @test v.history_days[row(v, "A", T[800], p)] == 789  # 11 rejected bars do not count
        c = universe_columns(v, eachindex(v.src), p, m, holdings, ranges; rejected = rj)
        at(d) = only(i for i in eachindex(c.date) if c.figi[i] == "A" && c.date[i] == d)
        @test c.exclusion_reason[at(T[105])] == "data_quality" && !c.eligible[at(T[105])]
        @test c.exclusion_reason[at(T[300])] == "data_quality" && c.eligible[at(T[800])]
    end

    @testset "preflight" begin
        md = member_days(holdings, Dict("A" => "AAA", "C" => "CCC", "E" => "EEE"), T, T[800])
        @test length(md[("A", "AAA")]) == 11
        @test all(==(1.5), values(md[("A", "AAA")]))  # IWF's weight, not IWP's 0.5
        @test haskey(md, (missing, "DDD"))
        cov = (figi = S["A", "C", missing, "Z"], ticker = ["AAA", "CCC", "DDD", "ZZZ"],
               coverage_status = ["complete", "gap", "gap", "gap"],
               gap_reason = S[missing, "vendor_no_data", "identity_unresolved", missing])
        th = Dict("warn_pct" => 2.0, "ack_pct" => 10.0)
        checks, years = g4(md, cov, Set(["A", "C", "Q"]), Dict("A" => Set(T[790:800])), th)
        st = Dict(c.chunk => c.status for c in checks)
        @test st["coverage_rows"] == "FAIL"  # holding E and priced Q have no row
        @test only(c.note for c in checks if c.chunk == "coverage_rows") ==
              "2 holdings or priced securities without a price_coverage row: E Q"
        @test st["gap_reasons"] == "FAIL"  # Z
        @test st["missing_share"] == "WARN"
        @test sum(y.member_days for y in years) == 44  # A, C, E and DDD on 11 days
        @test sum(y.missing_days for y in years) == 33  # all but A's
        @test all(y.missing_pct_by_weight == round(100 * 0.3 / 1.8; digits = 2) for y in years)
        @test mergewith(+, (y.by_reason for y in years)...) ==
              Dict("vendor_no_data" => 11, "identity_unresolved" => 11, "no_coverage_row" => 11)
        one = (figi = S["A"], ticker = ["AAA"], coverage_status = ["complete"], gap_reason = S[missing])
        ok, none = g4(Dict(), one, Set(["A"]), Dict(), th)  # before the first member day
        @test all(c.status == "OK" for c in ok) && isempty(none)
        dq = (source = ["Gate", "Gate", "Gate", "Gate", "Gate"],
              check_id = S["G2", "G2", "G2", "G7", "G2"],
              run_id = ["20261013T100000Z-gates", "20261013T200000Z-gates",
                        "20261013T200000Z-gates", "20261013T200000Z-gates",
                        "20261013T200000Z-gates"],
              entity = ["*", "*", "*", "*", "BBG000B9XRY4"],
              chunk = ["rows", "rows", "ten_fold", "staleness", "rows 2024-01-02 high < low"],
              status = ["FAIL", "OK", "OK", "FAIL", "OK"],
              measured = Union{Missing,Float64}[0.01, 0.0, 0.0, 0.9, missing],
              threshold = Union{Missing,Float64}[0.001, 0.001, 0.0, 0.97, missing],
              notes = S["a", "b", "c", "d", "e"])
        v = gate_verdict(dq, "G2", DateTime(2026, 10, 13, 15))
        @test v.passed && v.run_id == "20261013T200000Z-gates" && length(v.checks) == 2
        @test !gate_verdict(dq, "G2", DateTime(2026, 10, 13, 21)).passed  # lake rewritten since
        @test !gate_verdict(dq, "G7", DateTime(2026, 10, 13, 15)).passed
        @test gate_verdict(dq, "G9", DateTime(2026)).run_id === missing
    end

    # data_quality as preflight reads it, from rows (source, check_id, run_id, entity, chunk, status,
    # notes).
    dq_of(r) = (source = [x[1] for x in r], check_id = S[x[2] for x in r], run_id = [x[3] for x in r],
                entity = [x[4] for x in r], chunk = [x[5] for x in r], status = [x[6] for x in r],
                measured = Union{Missing,Float64}[missing for _ in r],
                threshold = Union{Missing,Float64}[missing for _ in r], notes = S[x[7] for x in r])
    g8, ident = "20261015T030126Z-gates", "20261013T152623Z-identity"
    unresolved_rows = [
        ("OpenFIGI", "*", ident, "ACW.US", "identity", "WARN",
         "identity_unresolved: ambiguous name \"ACCURIDE\": BBG000BYC7B1 BBG000QF2TP4"),
        ("OpenFIGI", "*", ident, "AAV.US", "identity", "WARN",
         "identity_unresolved: no FIGI (isin Some(\"US0036872093\"), name \"ADVANTAGE OIL\")"),
        ("OpenFIGI", "*", ident, "DR.US", "identity", "OK", "out_of_scope: Depositary Receipt"),
        ("OpenFIGI", "*", "20261013T144820Z-identity", "OLD.US", "identity", "WARN",
         "identity_unresolved: no FIGI (isin None, name \"OLD\")"),  # an earlier identity run
    ]
    edgar_rows = [
        ("Gate", "G8", "20261013T031437Z-gates", "2010", "edgar_survivorship matched 9 of 9", "OK",
         "matched 9 of 9"),  # an earlier run
        ("Gate", "G8", g8, "*", "edgar_survivorship", "WARN",
         "form.idx not landed for [\"2005q1\"]; matched 3 of 5 issuers EDGAR shows delisted (60.0%)"),
        ("Gate", "G8", g8, "2011", "edgar_survivorship matched 2 of 3", "WARN", "matched 2 of 3"),
        ("Gate", "G8", g8, "2010", "edgar_survivorship matched 1 of 2", "WARN", "matched 1 of 2"),
        ("Gate", "G8", g8, "EOD:BWY", "ends_explained prices end 2010-06-16", "WARN",
         "prices end 2010-06-16"),
        ("Gate", "G2", "20261016T000000Z-gates", "*", "rows", "OK", "a later run of another gate"),
    ]
    dq = dq_of([edgar_rows; unresolved_rows])
    header = "code,isin,name,reason"

    @testset "edgar_coverage" begin
        ec = edgar_coverage(dq)
        @test ec.check == "G8 edgar_survivorship"
        @test ec.run_id == g8  # the later run of G2 does not hide it
        @test ec.by_year == [(year = 2010, matched = 1, total = 2), (year = 2011, matched = 2, total = 3)]
        @test ec.all == (matched = 3, total = 5)  # a prefix on the note does not matter
        @test startswith(ec.note, "form.idx not landed")
        none = edgar_coverage(dq_of(unresolved_rows))  # no G8 run: says so, does not throw
        @test none.run_id === nothing && none.all === nothing && isempty(none.by_year)
        @test occursin("no G8 edgar_survivorship", none.note)
        bare = [("Gate", "G8", g8, "*", "edgar_survivorship", "WARN", "no issuer EDGAR shows delisted")]
        @test (e = edgar_coverage(dq_of(bare))).run_id == g8 && e.all === nothing && isempty(e.by_year)
        bad = [("Gate", "G8", g8, "2010", "edgar_survivorship", "WARN", "matched all of them")]
        @test_throws ErrorException edgar_coverage(dq_of(bad))
    end

    @testset "unresolved_row" begin
        note(isin, name) = "identity_unresolved: no FIGI (isin $isin, name $name)"
        @test unresolved_row("AAV.US", note("Some(\"US0036872093\")", "\"ADVANTAGE OIL\"")) ==
              (code = "AAV", isin = "US0036872093", name = "ADVANTAGE OIL", reason = "no FIGI")
        @test unresolved_row("AAC-U.US", note("None", "\"AAC U\"")) ==
              (code = "AAC-U", isin = "", name = "AAC U", reason = "no FIGI")
        ambiguous = "identity_unresolved: ambiguous name \"ACCURIDE\": BBG000BYC7B1 BBG000QF2TP4"
        @test unresolved_row("ACW.US", ambiguous) == (code = "ACW", isin = "", name = "ACCURIDE",
                                                      reason = "ambiguous name: BBG000BYC7B1 BBG000QF2TP4")
        # Rust's {:?} escapes a quote and a backslash in a string; a name may hold a comma too.
        debug(s) = "\"" * replace(s, "\\" => "\\\\", "\"" => "\\\"") * "\""
        nasty = "A, \"B\" \\C"
        r = unresolved_row("X.US", note("Some($(debug("U\"S")))", debug(nasty)))
        @test (r.isin, r.name) == ("U\"S", nasty)
        @test unresolved_row("ZZZ.US", "identity_unresolved: a form that is new") ==
              (code = "ZZZ", isin = "", name = "", reason = "a form that is new")  # kept, not dropped
    end

    @testset "write_unresolved" begin
        mktempdir() do root
            rows = [(code = "A", isin = "", name = "PLAIN", reason = "no FIGI"),
                    (code = "B", isin = "US1", name = "ACME, \"X\" INC", reason = "ambiguous name: F1")]
            u = write_unresolved(root, rows)
            path = joinpath(root, "reports", "survivorship_unresolved.csv")
            @test readlines(path) == [header, "A,,PLAIN,no FIGI",
                                      "B,US1,\"ACME, \"\"X\"\" INC\",ambiguous name: F1"]
            @test u == (file = "reports/survivorship_unresolved.csv",
                        sha256 = bytes2hex(open(sha256, path)), rows = 2)
            @test !isfile(path * ".tmp")
            @test write_unresolved(root, rows[1:0]).rows == 0 && readlines(path) == [header]
        end
    end

    @testset "broad_universe_caveat" begin
        mktempdir() do root
            bu = broad_universe_caveat(dq, root)
            @test bu.identity_run == ident
            @test bu.identity_unresolved_codes == 2  # neither the OK row nor the earlier run
            @test length(bu.edgar_coverage.by_year) == 2
            path = joinpath(root, bu.unresolved_codes.file)
            @test bu.unresolved_codes.rows == 2
            @test bu.unresolved_codes.sha256 == bytes2hex(open(sha256, path))
            @test readlines(path) == [header, "AAV,US0036872093,ADVANTAGE OIL,no FIGI",
                                      "ACW,,ACCURIDE,ambiguous name: BBG000BYC7B1 BBG000QF2TP4"]
            none = broad_universe_caveat(dq_of(edgar_rows), root)  # no identity run
            @test none.identity_run === missing && none.identity_unresolved_codes == 0
            @test none.unresolved_codes.rows == 0 && readlines(path) == [header]
        end
    end
end
