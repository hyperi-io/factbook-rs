<!-- Project:   factbook -->
<!-- File:      docs/architecture.md -->
<!-- Purpose:   How acquisition, verification and lookup fit together -->
<!-- License:   Apache-2.0 -->
<!-- Copyright: (c) 2026 HYPERI PTY LIMITED -->

# factbook architecture

factbook is a library in two halves that meet at a file on disk: acquisition fetches and verifies reference data, and lookup answers from it through a cache. Each half is a separate feature, so your service can take either one.

```mermaid
flowchart LR
    accTitle: L3 Components -- factbook
    accDescr: Your service calls acquisition, which fetches from a provider or your URL, verifies the file and renames it into the data directory. GeoIP lookup and Tables open files from the data directory and return records and rows to your service.

    source["Provider or<br/>your URL"]

    subgraph lib["factbook"]
        direction LR
        acquire["Acquisition"]
        dir[("Data<br/>directory")]
        lookup["GeoIP lookup"]
        tables["Tables"]
    end

    host["Your service"]

    source --> acquire
    acquire --> dir
    dir --> lookup
    dir --> tables
    lookup --> host
    tables --> host

    classDef default fill:#F8FAFC,stroke:#64748B,stroke-width:1px,color:#0F172A
    classDef store fill:#DDF3EC,stroke:#00785A,stroke-width:1px,color:#0B3327
    classDef ext fill:#EEF0F2,stroke:#6B7280,stroke-width:1px,stroke-dasharray:4 3,color:#1F2937
    classDef group fill:none,stroke:#64748B,stroke-width:1px,stroke-dasharray:2 4
    class dir store
    class source,host ext
    class lib group
```

*Figure 1. L3 Components -- factbook.* Up: top of factbook-rs. Down: [L4 Detail -- Download checks](#download-checks), [L4 Detail -- Database and table backing](#memory).

## How data flows

1. Your service calls `ensure_databases` for GeoIP or `Table::ensure` for a table, and acquisition looks at the copy in the data directory.
2. A missing or stale copy is fetched from its provider, or from your URL, into a `.part` file. No fetch starts when downloads are off or a retry wait is running.
3. The `.part` file is verified, then renamed over the old copy. A file that fails a check is dropped and the old copy stays.
4. `GeoIp::from_databases` opens the databases, on the heap or as a memory map. `Table::ensure` loads a table into memory.
5. A lookup answers from the cache, and a miss reads the database. A table answers from its index.
6. Your service calls `refresh_if_changed` on its own schedule. It reopens each database that was replaced, swaps the readers in one atomic store and clears the cache. For a table it calls `Table::ensure` again and uses the one it returns.

## Components

Figure 1's parts, and what each one does:

| Part | Role |
|---|---|
| Acquisition | Resolve the source, fetch, verify and rename into place |
| Data directory | Hold each file between the two halves |
| GeoIP lookup | Open the databases, cache answers, return a `GeoIpRecord` |
| Tables | Load a CSV or JSON source and index it by one key |

## External dependencies

- A provider's endpoint or your URL, over HTTP. The providers are in [data-sources.md](data-sources.md), and `custom` needs none.
- A data directory acquisition can write to. The lookup half only reads, so a read-only mount works for it.
- A `metrics` recorder, if you want the series in [metrics.md](metrics.md). Without one, nothing is recorded.

## Deployment variants

Features decide which half is compiled in and which dependencies come with it:

| Feature | Pulls in | For |
|---|---|---|
| `geoip-download` | HTTP, TLS, gzip, tar | Fetching and verifying, and tables |
| `geoip-lookup` | Database reader, cache | Answering |
| `metrics` | The `metrics` facade | Downloads, database age and backing |
| `metrics-lookup` | The same facade and `geoip-lookup` | Cache hits, misses, size and lookup time |

The defaults are both halves and `metrics`. A download-only build has no database reader, and a lookup-only build has no HTTP client. A service that pre-seeds its databases takes the lookup half and no HTTP stack.

## Design considerations

### Download checks

Up to seven checks run in order before the rename. They catch a broken file, never a well-formed wrong one. A check with nothing to test clears: no published digest, no declared length, or the floor or probe turned off.

```mermaid
flowchart TB
    accTitle: L4 Detail -- Download checks
    accDescr: Three checks run on the downloaded body, the body ceiling, the promised length and the published digest. Four run on the staged file, the format marker, the volume against the copy on disk, a known address and the table rows. A file that passes all of them is renamed into place, and any failure leaves the old file serving.

    subgraph checks["Checks, in order"]
        direction TB
        subgraph transfer["1 On the downloaded body"]
            direction LR
            ceiling["4 GiB<br/>ceiling"] --> length["Promised<br/>length"] --> digest["Published<br/>digest"]
        end
        subgraph staged["2 On the staged file"]
            direction LR
            marker["Format<br/>marker"] --> volume["Volume against<br/>the copy on disk"] --> probe["Answers a<br/>known address"] --> rows["Rows parse,<br/>for a table"]
        end
        transfer --> staged
    end

    rename(["Atomic rename"])
    previous(["Old file stays"])

    checks -->|all pass| rename
    checks -.->|any fails| previous

    classDef default fill:#F8FAFC,stroke:#64748B,stroke-width:1px,color:#0F172A
    classDef error fill:#FBE3D6,stroke:#C2410C,stroke-width:1px,color:#4A1A05
    classDef group fill:none,stroke:#64748B,stroke-width:1px,stroke-dasharray:2 4
    class previous error
    class checks,transfer,staged group
```

*Figure 2. L4 Detail -- Download checks.* Up: [L3 Components -- factbook](architecture.md).

A declared length past the body ceiling is rejected before a byte lands. It also bounds what a gzip body or a tar member writes as it unpacks. A provider database is probed for a known address, and a table is loaded as its source describes it.

A short body is the one failure that keeps its bytes. The next run continues from them with a `Range` request when a published digest or a gzip checksum can check the result. A raw body with no digest starts again.

### Retries

A rejected or rate-limited download writes a `.retry` stamp, the time before which that file isn't asked for again. A 429 waits the seconds `Retry-After` gives, or an hour without one. Any other rejection waits an hour. No wait passes a day. A download that clears every check removes the stamp.

A network failure starts no wait. A rejected credential or a missing entitlement is held back in memory until the request's configuration changes, a day goes by or the service restarts.

### Shared data directories

A transfer holds an advisory lock on a `.lock` file beside the destination, and the kernel releases it when the process dies. A process that finds it held makes no request and reads what is on disk. Without lock support the transfer logs a warning and runs.

### Memory

A database larger than `resident_max_bytes` is mapped and still served. A table source is rejected when its read crosses the same ceiling.

```mermaid
flowchart LR
    accTitle: L4 Detail -- Database and table backing
    accDescr: A database that fits under the ceiling is read onto the heap and a larger one is mapped. A table source that fits is held in memory and a larger one is rejected.

    subgraph database["A database"]
        direction LR
        dbfile[("Database")]
        dbfile -->|fits| resident["Resident"]
        dbfile -->|larger| mapped["Mapped"]
    end

    subgraph table["A table source"]
        direction LR
        tfile[("Table source")]
        tfile -->|fits| held["Held"]
        tfile -.->|larger| refused["Rejected at load"]
    end

    database ~~~ table

    classDef default fill:#F8FAFC,stroke:#64748B,stroke-width:1px,color:#0F172A
    classDef store fill:#DDF3EC,stroke:#00785A,stroke-width:1px,color:#0B3327
    classDef error fill:#FBE3D6,stroke:#C2410C,stroke-width:1px,color:#4A1A05
    classDef group fill:none,stroke:#64748B,stroke-width:1px,stroke-dasharray:2 4
    class dbfile,tfile store
    class refused error
    class database,table group
```

*Figure 3. L4 Detail -- Database and table backing. Both database backings answer through the cache.* Up: [L3 Components -- factbook](architecture.md).

A table has to be parsed to be used, so it can't be mapped, and its rows and index cost several times the file. The read stops at the ceiling and releases what it took.

### Cache

- The key is an `IpAddr`, so `::1` and its long form are one entry.
- A hit returns an `Arc`, not a copy of the record.
- An address the databases don't hold is cached too, so scan traffic stays off the database.
- Private and reserved ranges have no answer, so they never reach the cache.

## Why it's built this way

- A download is renamed into place, never written over the old file. A mapped reader keeps its old inode, and a reader opened midway never sees half of each build.
- Checks run on the staged file and never at the destination. A bad file there would have a fresh modification time, and the freshness check would then keep it.
- A cache sits in front of the database because a hit takes about 300 ns and a database read about 6 us (`benches/geoip_lookup.rs`, x86_64).
- factbook starts no timer or thread. The schedule for `ensure_databases` and `refresh_if_changed` is your service's to set.
- The reader picks its decoder from the schema named in the database's metadata. A pre-seeded file reads the same as a downloaded one, and every schema lands on the same flat record.
- Fields the record has no type for land in `record.extra`, up to 512 fields and 64 KiB a record. A provider's extra fields arrive with no change to factbook, at the cost of a second decode on each cache miss. `CacheConfig::collect_extra_fields` turns that off.
- The metrics features split on cost. Acquisition metrics run once per database per refresh, so they are on by default. Lookup metrics cost several times a cache hit, so you opt in.

## Diagram map

- Figure 1, L3 Components -- factbook
  - Figure 2, [L4 Detail -- Download checks](#download-checks)
  - Figure 3, [L4 Detail -- Database and table backing](#memory)

## What's next

- [Configuration](configuration.md): every key and its default
- [Metrics](metrics.md): what to watch and alert on
- [Contributing](../CONTRIBUTING.md#context): how to work in the repository
