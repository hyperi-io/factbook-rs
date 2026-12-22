<!-- Project:   factbook -->
<!-- File:      docs/configuration.md -->
<!-- Purpose:   Every configuration key, its type and its default -->
<!-- License:   Apache-2.0 -->
<!-- Copyright: (c) 2026 HYPERI PTY LIMITED -->

# Configuration

Every key a deployment can set. Unknown keys are rejected when config loads, so a misspelt key is reported rather than silently defaulted.

## GeoIP

These keys sit in a `geoip` block in your service's config, or on a `GeoIpConfig` built in code:

| Key | Type | Default | Description |
|---|---|---|---|
| `enabled` | bool | `true` | Provision databases |
| `provider` | selection | below | Where each half comes from |
| `city_db_path` | path | unset | Location database to use as it is |
| `asn_db_path` | path | unset | Network database to use as it is |
| `auto_download` | block | below | Transfer settings |

- `enabled: false` is for a service that calls `ensure_databases` unconditionally and wants an off switch in config.
- `provider` defaults to DB-IP for location and sapics `origin-asn` for networks. The choices are in [data-sources.md](data-sources.md).
- Setting a path bypasses the provider for that half, and the other half is still provisioned. Replace that file by rename, because rewriting a mapped file in place faults the process.

### Auto-download

The `auto_download` block sets how a database or a table source is fetched, checked and held:

| Key | Type | Default | Description |
|---|---|---|---|
| `enabled` | bool | `true` | Fetch a missing or stale copy |
| `data_dir` | path | `/var/lib/geoip` | Where databases are written |
| `maxmind_account_id` | secret | unset | Needed by `max_mind` on either tier |
| `maxmind_license_key` | secret | unset | Needed by `max_mind` on either tier |
| `ipinfo_token` | secret | unset | Needed by `ip_info` |
| `max_age_days` | u32 | `30` | Ceiling on a copy's age |
| `connect_timeout_secs` | u64 | `30` | Longest wait for a connection |
| `read_timeout_secs` | u64 | `60` | Longest wait with no bytes arriving |
| `verify_content` | bool | `true` | Probe a downloaded database for a known address |
| `min_size_percent` | u8 | `50` | Smallest replacement, as a share of the copy on disk |
| `age_from_source` | bool | `true` | Count the age metric from the publisher's build stamp |
| `resident_max_bytes` | u64 | `134217728` | Heap or map for a database, memory limit for a table |

- With `enabled: false` the files on disk are returned and none are fetched.
- `validate` rejects a zero timeout and a `min_size_percent` above 100. A `min_size_percent` of zero turns that floor off.
- `verify_content` covers databases. A table source is loaded before it replaces the copy on disk, whatever this says.
- `age_from_source` changes the metric alone. Freshness counts from the local write.
- The three credentials are redacted in debug and display output. They never reach a logged URL or a process argument.

A geo provider publishes on a cadence, and `max_age_days` can shorten it. MaxMind and IPinfo also have a minimum of one day between fetches, which is what their download caps allow. A table source has neither, so with `max_age_days: 0` every `Table::ensure` call treats its copy as stale. A lock or a retry wait can still hold the fetch.

The two timeouts apply to the HTTP client factbook builds, and [a client you inject](#bringing-your-own-http-client) keeps its own. There is no total request timeout, because one would fail a slow link that is still making progress. A stalled transfer fails inside `read_timeout_secs`.

### How a database is held

`resident_max_bytes` decides how a database is opened. At or under it the file is read onto the heap, so no lookup waits for a page from disk. Above it the file is mapped, and its pages arrive when the operating system supplies them.

A resident copy costs its size in each process. A mapped one is shared through the page cache, so one copy serves every process on the node. Set the key to zero to map everything, which suits several processes on a host short of memory.

`CacheConfig` has the same key, and the lookup half reads that one. Provisioning and lookup are separate calls and can be compiled apart, so copy the value across when you change it.

### Cache

`CacheConfig` is built in code and has no config-file form. It is separate from provisioning, because a service that pre-seeds its databases still sets up a cache:

| Field | Type | Default | Description |
|---|---|---|---|
| `capacity` | usize | `100_000` | Addresses held before eviction starts |
| `max_age` | duration | unset | How long a cached answer stays usable |
| `collect_extra_fields` | bool | `true` | Keep source fields the record has no type for |
| `resident_max_bytes` | u64 | `134217728` | Largest file read onto the heap |

Leave `max_age` unset. An answer changes when the file behind it changes, and `refresh_if_changed` clears the cache when it swaps the readers. A time limit evicts correct answers early.

`collect_extra_fields` decides what an entry costs. An ISP edition has `isp` and `organization`, and a city build has geoname ids, confidence scores and names in eight languages. Keeping them takes an entry from a few hundred bytes on a lean ASN table to two to four kilobytes on a rich city build. Off, those fields are never decoded, and the typed fields are the same either way.

## Table sources

A table source is any file factbook has no provider for, described in config:

| Key | Type | Default | Description |
|---|---|---|---|
| `url` | string | required | Where to fetch it |
| `file` | string | required | Name it is written under, inside `data_dir` |
| `format` | `csv` or `json` | required | How rows are encoded |
| `index` | `ip`, `prefix` or `{column: name}` | required | The key that reaches a row |
| `checksum_url` | string | unset | A digest to verify the file against |
| `archive` | `raw` or `gzip` | `raw` | How the fetched bytes are packaged |
| `schema` | `auto` or `{named: [...]}` | `auto` | Where column names come from |

The common case is four keys:

```yaml
url: https://example.net/networks.csv
file: networks.csv
format: csv
index:
  column: asn
```

A CSV published without a header has no other way to name its columns:

```yaml
url: https://example.net/networks.csv.gz
archive: gzip
file: networks.csv
format:
  csv:
    header: false
schema:
  named: [asn, name, country]
index:
  column: asn
```

### Reaching a row by CIDR range

`index: prefix` keys the rows by range and answers an address with the most specific range containing it, so a `/24` wins over the `/8` around it. A bare address counts as a range of one address, because publishers mix single hosts into a prefix list.

```yaml
url: https://example.net/announcements.csv
file: announcements.csv
format: csv
index: prefix
```

The column is found the same way `ip` finds one -- a conventional name (`prefix`, `network`, `cidr`, `range`, `subnet`) is preferred, and a source using none is sampled instead. Name it with `index: {column: ...}` when neither works.

### Keeping a table current

`Table::ensure` returns a new table each time. Call it on your own schedule and swap the result in, and keep the table you have when it returns an error.

### A table too big for memory

A table source is a CSV or a JSON document, and holding one costs several times the file. For a table `resident_max_bytes` decides whether it loads at all. Past the ceiling the read stops, releases what it took, and `Table::ensure` returns `OverResidentCeiling`. Raise the ceiling, or point the source at less data.

A download is held to the same ceiling before it replaces anything, so one that wouldn't load leaves the copy on disk in place. With no copy on disk the caller gets `Fetch(Unparseable)` with the same message.

There is no fallback. Serving an oversized source from a converted database isn't built, and [issue #2](https://github.com/hyperi-io/factbook-rs/issues/2) tracks it. The [Memory](architecture.md#memory) section says why a table can't be mapped.

### How the formats differ on a bad row

A CSV row of the wrong width is rejected, with the line number and both counts. A CSV states its width once, so a wrong row means an unquoted separator that would shift every later column without complaint.

A JSON source is one array of objects, `[{...}, {...}]`. Ragged JSON widens the table instead of failing it. Objects with differing keys are ordinary in published feeds, and a key an object lacks is an absent cell rather than an error.

## Bringing your own HTTP client

Both `GeoIpConfig` and `TableSource` accept a configured `reqwest::Client`, which is how a deployment behind a proxy or trusting a private certificate authority reaches a provider. An injected client is used exactly as it stands, so `connect_timeout_secs` and `read_timeout_secs` stop applying and the client's timeouts govern. Every other setting above still applies.

A client is a handle rather than a setting, so it is excluded from equality: a consumer comparing an old config against a new one to decide whether to reload compares what an operator sets.

### Authenticate a table source through its client

`TableSource` has no credential field. A token, a signed header or a client certificate reaches the request through the client the source is handed:

```rust
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};

let mut headers = HeaderMap::new();
let mut auth = HeaderValue::from_str(&format!("Bearer {token}"))?;
auth.set_sensitive(true);
headers.insert(AUTHORIZATION, auth);

let source = TableSource::new(url, "networks.csv", format, index)
    .with_http_client(reqwest::Client::builder().default_headers(headers).build()?);
```

That client fetches the digest at `checksum_url` as well as the file, so a source with its checksum endpoint behind the same wall needs no further wiring. `http_client` is skipped by serde and never comes from a config file, which splits the two concerns the way they are usually owned: the operator's config names the source, and the calling code attaches the credential from wherever it keeps secrets.

The geo providers are the exception. Their credentials have the keys `maxmind_account_id`, `maxmind_license_key` and `ipinfo_token`, because factbook knows how each endpoint expects to be asked.
