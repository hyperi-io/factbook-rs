<!-- Project:   factbook -->
<!-- File:      docs/metrics.md -->
<!-- Purpose:   Every metric emitted, and which feature emits it -->
<!-- License:   Apache-2.0 -->
<!-- Copyright: (c) 2026 HYPERI PTY LIMITED -->

# Metrics

Everything factbook emits, through the [`metrics`](https://crates.io/crates/metrics) facade. Nothing is recorded unless the host installs a recorder, so a consumer with no observability stack pays for the call and nothing else.

## Watch the database age above all else

`enrichment_database_age_seconds` is the one to alert on. The download counter says an attempt failed, and the age says the data is going stale, whatever the cause. Lookups keep returning records, they are just increasingly wrong.

Alert it against the provider's cadence: daily sources under a couple of days, monthly ones under a couple of months.

It counts from the timestamp the publisher stamped into the database, not from when the file landed here. Those differ by however long the copy sat published before anyone fetched it, and a monthly database downloaded this morning is not fresh data. Set `auto_download.age_from_source: false` for a publisher with a stamp you can't trust, and the gauge falls back to time since the local write.

Freshness is a separate question and still counts from the local write, so a database with a build stamp older than the staleness window is not re-fetched on every run.

## Acquisition, on by default

The `metrics` feature is in the default set. The age gauge is set for each database an `ensure_databases` call returns, including the calls that download nothing. The download counter moves when a download was attempted. A table source emits neither of those two, and has its backing gauge alone.

What the gauge costs depends on the build. A default build takes the age from the publisher's build stamp, which means opening the database as a memory map and parsing its metadata. A `geoip-download`-only build has no reader to do that with, and `age_from_source: false` asks for the local write time instead. Either of those costs one `stat`.

These four series come from the `metrics` feature:

| Metric | Type | Labels | Description |
|---|---|---|---|
| `enrichment_database_age_seconds` | gauge | `type`, `kind` | Seconds since the publisher built the database |
| `enrichment_download_total` | counter | `type`, `kind`, `result` | One per download attempt, by how it ended |
| `enrichment_database_backing` | gauge | `type`, `kind`, `backing` | Whether an open database is on the heap or mapped |
| `enrichment_table_backing` | gauge | `type`, `file`, `backing` | That a table loaded and is held in memory |

`kind` is `city` or `asn`. `type` is `geoip` on the database series and `table` on the table one. Where a database is a set of files, its age is the oldest file's.

The `result` label separates five outcomes:

| Result | Meaning | What to do |
|---|---|---|
| `ok` | The download replaced the file | - |
| `refused` | Bytes arrived and a check rejected them | See what the provider published |
| `failed` | Bytes never arrived | Look at the network, endpoint or credential |
| `busy` | Another process holds the file's lock | Expected with a shared data directory |
| `unentitled` | The account has no claim on this database | Compare the tier with the account's products |

- Alert on `refused` and `failed` separately. `refused` is usually the provider's problem: a login page, a stub, a body past the 4 GiB ceiling or a database that answers nothing. `failed` is yours.
- A size floor, a table schema or a resident ceiling in your config can cause `refused` too. A copy on disk keeps serving either way.
- `busy` that never clears means one process is stuck.

To drop metrics entirely, `cargo add factbook --no-default-features --features geoip` drops the facade dependency, and every call site compiles to nothing.

The two backing gauges say where the bytes are:

- `enrichment_database_backing` writes both `resident` and `mapped`, 1 for the one in use and 0 for the other. Read it when lookup latency has a tail the cache doesn't explain, because a mapped database can stall a lookup while a page is read from the file.
- `enrichment_table_backing` has one backing, `resident`, set when a table loads. A table download past `auto_download.resident_max_bytes` is rejected and a copy on disk keeps loading, so the gauge doesn't change and a `warn` log line shows the rejection. With no copy on disk, `Table::ensure` returns the error.

## Lookup, off by default

The `metrics-lookup` feature is opt-in: it costs three to four times a cache hit, and the hit path is the one the crate exists to make fast. Take it when you want cache behaviour visible and can afford it.

```console
cargo add factbook --features metrics-lookup
```

These four series come from `metrics-lookup`:

| Metric | Type | Labels | Description |
|---|---|---|---|
| `enrichment_cache_hits_total` | counter | `type` | Addresses the cache held |
| `enrichment_cache_misses_total` | counter | `type` | Addresses that cost a database read |
| `enrichment_cache_size` | gauge | `type` | Entries held, against the configured capacity |
| `enrichment_duration_seconds` | histogram | `type` | Time for one lookup, hit or miss |

Watch the hit percentage. If it is low against data you expect repeat hits on, raise `CacheConfig::capacity`, because the working set is not fitting. If raising it doesn't move the percentage, the traffic is not repeating and the cache is not what to tune. Check `enrichment_duration_seconds` instead: a miss costs a database read, so a workload that is mostly misses is bounded by the reader rather than by cache size.

Treat the four names as a contract. They are bare and each has a `type` label, so one recorder hosts factbook beside other enrichers without the series colliding. Rename one in a fork and it records under a name nothing is watching.
