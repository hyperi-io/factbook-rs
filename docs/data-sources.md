<!-- Project:   factbook -->
<!-- File:      docs/data-sources.md -->
<!-- Purpose:   Which source to configure, and what each one answers -->
<!-- License:   Apache-2.0 -->
<!-- Copyright: (c) 2026 HYPERI PTY LIMITED -->

# Data sources

Reference for choosing what factbook fetches. Every source below is modelled as a row in the source table, so selecting one is config rather than code.

## The default source needs no account

An unconfigured deployment gets **DB-IP Lite** for location and **sapics `origin-asn`** for networks.

The share of 200,000 uniformly drawn routable IPv4 addresses each free database answered for, on the builds published when it was measured:

| Source | ASN [%] | Country [%] |
|---|---:|---:|
| sapics `origin-asn` | 94.8 | - |
| IPinfo Lite | 84.5 | 99.8 |
| sapics `iptoasn-asn` | 84.3 | - |
| MaxMind GeoLite2 | 84.2 | 99.5 |
| DB-IP Lite | 83.7 | 99.9 |

`origin-asn` reaches ten points more of the address space than anything else in that field, MaxMind included, and DB-IP edges out both comparators on country. Neither asks for a signup.

Where a source and MaxMind both answer, they give the same autonomous system number 98.8% to 99.7% of the time. `origin-asn` sits at the bottom of that band and the top of the coverage one. Some of the disagreement is method rather than error: it reports the origin seen in BGP where MaxMind reports a registry view, and the two differ legitimately on a prefix announced by more than one network.

Uniform draws are not weighted by traffic, and live traffic concentrates in allocated space where every source does better. Coverage across the whole space is the number that matters for a default, because it measures where a deployment would be left blind.

Reproduce it with `scripts/coverage-bakeoff.py`, pointed at a directory of downloaded databases. The sample is drawn from a fixed seed, so a re-run gives the same addresses.

## What each source publishes

The record fields each provider fills, which can be fewer than its product sells:

| Provider | Location | Network | Credential |
|---|---|---|---|
| `db_ip` | Country, continent, city, region, coordinates | ASN, operator name blank | - |
| `sapics_origin_asn` | - | ASN, operator | - |
| `sapics_ip_to_asn` | - | ASN, registry handle | - |
| `ip_info` | Country, continent | ASN, operator, domain | Token |
| `max_mind` | As `db_ip`, and timezone | ASN, operator | Account ID and licence key |
| `custom` | Your file | Your file | - |

`max_mind` has a free and a paid tier, and both fill the same typed fields. The paid one adds the fields below. Every other provider is free.

**Don't name `db_ip` for the network half.** Its free ASN database is valid and matches addresses, but its operator-name column is blank on every row. factbook rejects a download that resolves nothing for the field it exists to hold, so with `provider: db_ip` across both halves no ASN download lands. Name each half, `city: db_ip` and `asn: sapics_origin_asn`, which is the default. Without the lookup half or with `verify_content` off, that check can't run and every operator name reads empty.

`sapics_origin_asn` names operators by their legal name, "Google LLC". `sapics_ip_to_asn` uses the registry handle, "GOOGLE", which suits matching against registry data.

IPinfo publishes one file carrying both halves, so one selection for location fills the network fields from the same file.

The paid MaxMind line downloads GeoIP2-ISP for the network half. Its distinguishing fields -- the ISP and organisation names, which differ from the network's registered operator, and the mobile country and network codes -- have no typed field on `GeoIpRecord`, so they arrive in `record.extra` under the names the database writes: `isp`, `organization`, `mobile_country_code`, `mobile_network_code`. The same holds for anything else a source has that the typed fields do not cover, free builds included -- geoname ids, confidence scores, `traits`, and names in languages other than English.

`custom` downloads nothing. Set `city_db_path` and `asn_db_path` and factbook reads the files there.

factbook verifies a published digest before a download may replace what is on disk, where the provider publishes one. sapics publishes a `.sha256` for each file under a separate `checksum` release tag, and MaxMind serves a digest of the archive at the same endpoint, gated on the same account. DB-IP and IPinfo publish none, so the volume floor and the content checks stand in.

That gap is one reason the ASN default is `origin-asn` rather than DB-IP: of the sources needing no account, the two sapics sets alone can be checked against a digest from their publisher, and the location half has no such option at all. The blank operator column above is the second reason.

## Selecting a source

Each half is chosen separately, because no single provider does both well:

```yaml
geoip:
  provider:
    city: db_ip
    asn: sapics_origin_asn
```

Naming one provider applies it to both halves:

```yaml
geoip:
  provider: max_mind
```

A paid line is stated, never inferred from a credential being present:

```yaml
geoip:
  provider:
    city:
      provider: max_mind
      tier: paid
    asn: sapics_origin_asn
```

`factbook::geoip::validate` checks the selection when config loads, so a missing credential or an unmodelled tier is reported by name rather than as a rejected request on the first fetch.

factbook ships no data and fetches at runtime from whatever a deployment configures. Each publisher sets and states the terms for its data, and `SOURCES.md` in the repository root points at where. `factbook::geoip::source_terms` returns the same pointers for whatever a config actually selects.

Anything factbook has no row for becomes a table source instead -- a URL, a file name, an encoding and the key that reaches a row. See [getting-started.md](getting-started.md).
