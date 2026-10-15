# The owner's list for decision O4: every `splits` row for which `share_split` is false, written to
# `<reports dir>/split_distributions-<date>.csv` (default `$QUANT_ROOT/reports`, today's date). Read-only
# on the lake. Env as build-universe.jl (QUANT_ROOT, QUANT_REGISTRY_PATH, LAKE_IO_BIN). After the owner
# changes the rule in `features/src/universe.jl`, run it again to regenerate the list:
#
#   julia --startup-file=no --project=features features/bin/split-distributions.jl [DATE [REPORTS_DIR]]
#
# Columns: figi,ticker,ex_date,numerator,denominator,p,q,borderline. `p` and `q` are the lowest terms of
# `split_terms` (empty for a pair still fractional at k = 4).
# borderline: the row is a distribution AND either 20 < max(p, q) <= 100 (the 20 is MAX_SPLIT_TERM), or
# r = numerator / denominator is within 1e-3 relative of an integer n, 2 <= n <= 1000 (a looser test than
# the 1e-4 of share_split).
# Order: borderline rows first, then by the larger term, so equal reduced ratios sit together.
using Dates
using Features
using Features: MAX_SPLIT_TERM, split_terms, near_integer, write_atomic, csv_field
using LakeIO
using SHA: sha256

date = length(ARGS) >= 1 ? Date(ARGS[1]) : today()
dir = length(ARGS) >= 2 ? ARGS[2] : joinpath(ENV["QUANT_ROOT"], "reports")

t = read_dataset("splits"; columns = ["figi", "ticker", "ex_date", "numerator", "denominator"])
terms = [split_terms(t.numerator[i], t.denominator[i]) for i in eachindex(t.figi)]
rows = [i for i in eachindex(t.figi) if !share_split(t.numerator[i], t.denominator[i])]
borderline(i) = (terms[i] !== nothing && MAX_SPLIT_TERM < maximum(terms[i]) <= 100) ||
                near_integer(t.numerator[i] / t.denominator[i], 1e-3)
largest(i) = terms[i] === nothing ? typemax(Int) : maximum(terms[i])
sort!(rows; by = i -> (!borderline(i), largest(i), something(terms[i], (0, 0)), t.ex_date[i],
                       t.ticker[i], t.figi[i]))

num(x::Float64) = isinteger(x) ? string(Int(x)) : string(x)
pq(i) = terms[i] === nothing ? ("", "") : string.(terms[i])
line(i) = join(csv_field.((t.figi[i], t.ticker[i], string(t.ex_date[i]), num(t.numerator[i]),
                           num(t.denominator[i]), pq(i)..., string(borderline(i)))), ",") * "\n"
text = "figi,ticker,ex_date,numerator,denominator,p,q,borderline\n" * join(line(i) for i in rows)

# Smoke check: the spin-off the rule was built around is listed, and as a plain distribution.
ebay = findfirst(i -> t.ticker[i] == "EBAY" && t.ex_date[i] == Date(2015, 7, 20), rows)
(ebay !== nothing && !borderline(rows[ebay])) ||
    error("EBAY 2015-07-20 (2376/1000) is not listed as a plain distribution")

path = joinpath(dir, "split_distributions-$date.csv")
mkpath(dir)
write_atomic(io -> write(io, text), path)
println("splits: $(length(t.figi)) rows; distributions: $(length(rows)); borderline: $(count(borderline, rows))")
println("wrote $path (sha256 $(bytes2hex(sha256(text))))")
