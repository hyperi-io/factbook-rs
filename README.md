# factbook

A self-maintaining fact enricher for data at scale. IP geolocation works with no account.

<!-- BADGES:START -->
[![Build Status](https://github.com/hyperi-io/factbook-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/hyperi-io/factbook-rs/actions)
[![Crates.io](https://img.shields.io/crates/v/factbook?logo=rust)](https://crates.io/crates/factbook)
[![Licence](https://img.shields.io/github/license/hyperi-io/factbook-rs)](https://github.com/hyperi-io/factbook-rs/blob/main/LICENSE)
[![docs.rs](https://img.shields.io/docsrs/factbook?logo=rust)](https://docs.rs/factbook)
<!-- BADGES:END -->

> Reference data is rarely what a system is built for, and costs a surprising
> amount anyway. Someone writes a downloader. Someone writes a freshness check.
> Someone discovers the provider answered 200 with a login page and quietly
> overwrote a good database with 35 KB of HTML. Someone else notices the
> enrichment table does a full traversal for a key that appears ten thousand
> times a minute. Every service grows its own copy of all four.

factbook fetches reference data, verifies it, and answers lookups from it while the next copy arrives.

- [Locates an address and names its network](https://github.com/hyperi-io/factbook-rs/blob/main/docs/data-sources.md) from free databases, with no signup.
- Takes [MaxMind or IPinfo](https://github.com/hyperi-io/factbook-rs/blob/main/docs/data-sources.md) in their place when you have an account.
- Serves [CSV and JSON tables you name](https://github.com/hyperi-io/factbook-rs/blob/main/docs/configuration.md#table-sources), by address, CIDR range or column.
- [Checks every download](https://github.com/hyperi-io/factbook-rs/blob/main/docs/architecture.md#download-checks) and keeps the old copy when one fails.
- [Answers a repeat lookup](https://github.com/hyperi-io/factbook-rs/blob/main/docs/architecture.md#cache) in hundreds of nanoseconds.

## Using it

```console
cargo add factbook
```

### GeoIP, with no account anywhere

The default. factbook downloads what is missing or stale and opens it behind a cache:

```rust,no_run
use factbook::geoip::{CacheConfig, GeoIp, GeoIpConfig, ensure_databases};

# async fn example() -> Result<(), Box<dyn std::error::Error>> {
let databases = ensure_databases(&GeoIpConfig::default()).await?;
let geoip = GeoIp::from_databases(&databases, CacheConfig::default())?;

if let Some(record) = geoip.lookup("8.8.8.8".parse()?) {
    println!("{:?} / {:?}", record.country_code, record.city_name);
}
# Ok(())
# }
```

factbook starts no timer. To stay current, call `ensure_databases` and then `geoip.refresh_if_changed()` [on your own schedule](https://github.com/hyperi-io/factbook-rs/blob/main/docs/architecture.md#how-data-flows), and lookups carry on while the file is replaced.

The default takes DB-IP Lite for location and sapics `origin-asn` for networks. Between them they answer for [more of the address space](https://github.com/hyperi-io/factbook-rs/blob/main/docs/data-sources.md) than MaxMind's free tier, which needs an account.

### What people point it at

- IP geolocation from the built-in providers, and reputation from a table you name.
- Fraud correlation: ASN, hosting and proxy tables joined onto the event that needs scoring.
- Telco BGP: prefix-to-origin and operator names at carrier granularity.
- Defence telemetry: a reference table fetched over the operator's own link.

### GeoIP with a provider account

Name the provider and hand it your credentials. The tier is stated, never inferred from which credential happens to be set:

```rust,no_run
use factbook::geoip::{
    AutoDownloadConfig, GeoIpConfig, GeoIpProvider, ProviderSelection, ensure_databases,
};

# async fn example() -> Result<(), Box<dyn std::error::Error>> {
let config = GeoIpConfig {
    provider: ProviderSelection::from(GeoIpProvider::MaxMind),
    auto_download: AutoDownloadConfig {
        maxmind_account_id: Some("123456".into()),
        maxmind_license_key: Some("your-licence-key".into()),
        ..AutoDownloadConfig::default()
    },
    ..GeoIpConfig::default()
};

let databases = ensure_databases(&config).await?;
# Ok(())
# }
```

Credentials are `Secret`: redacted in `Debug` and `Display`, never a process argument. The IPinfo token goes on as a query parameter added by the request builder, never into a URL string the crate logs. Supply credentials from your secrets layer. Call `factbook::geoip::validate` when your config loads, and a missing credential is reported by name before the first fetch. Nothing calls it for you.

Provisioning and lookup are separate calls, so a service that pre-seeds its databases skips the first one. A service with a reader already, such as a Vector process, takes the download half alone:

```console
cargo add factbook --no-default-features --features geoip-download
```

### A source you name yourself

A source is config: a URL, a file name, an encoding, where the column names come from, and which key reaches a row. Adding one needs no recompile:

```yaml
url: https://example.net/networks.csv
checksum_url: https://example.net/networks.csv.sha256
file: networks.csv
format: csv
index:
  column: asn
```

```rust,no_run
use factbook::geoip::AutoDownloadConfig;
use factbook::table::{Index, Table, TableFormat, TableSource};

# async fn run() -> Result<(), Box<dyn std::error::Error>> {
let source = TableSource::new(
    "https://example.net/networks.csv",
    "networks.csv",
    TableFormat::Csv { header: true },
    Index::Column("asn".to_string()),
);

let table = Table::ensure(&source, &AutoDownloadConfig::default()).await?;
if let Some(row) = table.get("13335") {
    println!("{:?}", row.get("name"));
}
# Ok(())
# }
```

CSV and JSON, raw or gzipped, are indexed by an address, a CIDR range or any column. Column names come from the file, or from config for a file with no header:

```yaml
format:
  csv:
    header: false
schema:
  named: [asn, name, country]
```

An unknown key is an error, so a misspelt `indx` is caught when the config loads.

`get` answers for one key with a hash lookup, and `get_by_address` for an address or CIDR table. `find` returns the rows where several conditions hold at once, and an exact match on the indexed column uses the index:

```rust
use factbook::table::{Condition, Index, Query, Schema, Table, TableFormat};

# fn example() -> Result<(), factbook::table::TableError> {
# let csv = "asn,name,country\n13335,CLOUDFLARENET,US\n15169,GOOGLE,US\n";
# let table = Table::from_reader(
#     csv.as_bytes(),
#     TableFormat::Csv { header: true },
#     &Schema::Auto,
#     &Index::Column("asn".to_string()),
# )?;
let conditions = [
    Condition::Equals { column: "asn", value: "13335" },
    Condition::Equals { column: "country", value: "US" },
];

for matched in table.find(Query::new(&conditions)) {
    println!("{:?}", matched.row().get("name"));
}
# Ok(())
# }
```

The query also takes folded case (which reads every row), a value in the data that stands for "any", date ranges and the columns to return.

## Documentation

- [Getting started](https://github.com/hyperi-io/factbook-rs/blob/main/docs/getting-started.md): from an empty project to a resolved address
- [Data sources](https://github.com/hyperi-io/factbook-rs/blob/main/docs/data-sources.md): what each source fills in, and why the default is what it is
- [Configuration](https://github.com/hyperi-io/factbook-rs/blob/main/docs/configuration.md): every key and its default
- [Metrics](https://github.com/hyperi-io/factbook-rs/blob/main/docs/metrics.md): what to watch and alert on
- [Architecture](https://github.com/hyperi-io/factbook-rs/blob/main/docs/architecture.md): how the parts fit, and why a bad download can't replace a good copy

## Getting help

Open bugs: [this repo](https://github.com/hyperi-io/factbook-rs/issues?q=is%3Aopen+is%3Aissue+type%3ABug+-label%3Abacklog+-label%3Anext-minor) | [whole DFE suite](https://github.com/search?type=issues&q=is%3Aopen+is%3Aissue+type%3ABug+-label%3Abacklog+-label%3Anext-minor+repo%3Ahyperi-io%2Fdfe-infra+repo%3Ahyperi-io%2Fdfe-docker+repo%3Ahyperi-io%2Fdfe-deploy+repo%3Ahyperi-io%2Fdfe-engine+repo%3Ahyperi-io%2Fdfe-loader+repo%3Ahyperi-io%2Fdfe-receiver+repo%3Ahyperi-io%2Fdfe-fetcher+repo%3Ahyperi-io%2Fdfe-archiver+repo%3Ahyperi-io%2Fdfe-transform-vrl+repo%3Ahyperi-io%2Fdfe-transform-vector+repo%3Ahyperi-io%2Fdfe-transform-elastic+repo%3Ahyperi-io%2Fdfe-ui+repo%3Ahyperi-io%2Fdfe-hyperdx+repo%3Ahyperi-io%2Fscalo-rs+repo%3Ahyperi-io%2Fscalo-py+repo%3Ahyperi-io%2Flogreducer+repo%3Ahyperi-io%2Fdfe-schemas+repo%3Ahyperi-io%2Fvector-vrl+repo%3Ahyperi-io%2Fculvert+repo%3Ahyperi-io%2Fdfe-clickhouse-rs+repo%3Ahyperi-io%2Ffactbook-rs)

factbook ships no reference data. Each source you configure sets the terms for its data, and [SOURCES.md](https://github.com/hyperi-io/factbook-rs/blob/main/SOURCES.md) links to them.

Licensed under [Apache-2.0](https://github.com/hyperi-io/factbook-rs/blob/main/LICENSE).
