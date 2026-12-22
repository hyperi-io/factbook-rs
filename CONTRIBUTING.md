# Contributing

This guide covers this repository, which is licensed Apache-2.0 or MIT as its LICENSE file says.

## Issues

- Pick the form that fits: bug report, feature request or task. A maintainer triages it, so leave labels alone.
- Search open and closed issues first. Add to an existing one rather than opening a duplicate.
- Security problems never go in a public issue. Follow the [security policy](https://github.com/hyperi-io/.github/blob/main/.github/SECURITY.md).

## Pull requests

1. Open or find the issue first. One issue, one pull request. No drive-by changes alongside it.
2. Fork and branch from `main`. Members of the organisation branch in the repository itself.
3. Name the issue it fixes, as in `Fixes #NNN`.
4. Title it as a Conventional Commit, such as `fix: handle an empty config file`. A squash merge uses the title as the commit subject.
5. The type sets the release. `fix:` ships a patch and `feat:` a minor, and most changes are `fix:`. Leave versions, tags and the changelog alone, because CI writes them.
6. Don't add a dependency unless the issue asked for one.
7. Run the repository's own checks before you push. Repositories with a `.hyperi-ci.yaml` use `hyperi-ci check`. Read the workflow files too, as some repos add their own steps.

In repositories that use hyperi-ci, pull requests from forks skip CI and every check reads as passed. A maintainer runs the full checks before merging.

## Tests

Change the fewest tests that prove the fix, in this order.

1. Run the existing tests and find the one that should have caught it.
2. Amend that test, or add a case to its table.
3. Write a new test only when nothing existing covers the behaviour.

Test the failure cases, not only the happy path: bad input, empty input, the boundary. Test data is made up or scrubbed. No real hostnames, addresses, tokens, customer names or log lines.

## Using AI tools

You can use AI tools here. Most of us do. But a person opens the issue or pull request, and that person answers for every line of it. So leave AI attribution out: no co-author trailer and no tool named in the change. An agent never files, comments or pushes on its own.

Agents get the cause wrong far more often than they get the code wrong. They see a symptom, find something nearby that looks guilty, and fix that. So whether you are a person or an agent, the rules below are the same.

**Reproduce a bug first.** Run it on the latest release or `main`, and write down the version or commit you ran. If you can't reproduce it, say so.

**Write the root cause out step by step.** From the input to the wrong output, one step a line, each pointing at a file and line or a command you ran. "Probably a race in X" is a guess, not a cause.

**Keep facts and guesses apart.** Facts are things you ran or read, with the output. Guesses are labelled as guesses, with how confident you are and what result would prove them wrong.

**Review your own change before anyone else sees it.** Assume it is wrong. Re-read the diff and every caller of every function you changed, then run the checks again. With an agent, start a fresh session for this, so it isn't marking its own homework.

**Don't push straight away.** Open the pull request only once the cause is written out, the checks pass and the review is done. A draft pull request is fine for asking a question.

Pull requests that skip these get closed without review. Not personal. Reviewer time is the scarce part.

## Licence

Your contribution is licensed under this repository's LICENSE, the same terms everyone receives it under. Section D.6 of GitHub's Terms of Service says so for any licence, and section 5 of the Apache License 2.0 says it again for an Apache repository. There is no sign-off and no contributor agreement to sign.

## Context

### What this is

factbook fetches reference data, verifies it and answers lookups from it, inside the Rust service that embeds it. It ships no data and starts no background task, so the service decides when to refresh.

### Where things live

The code splits along the two halves in [docs/architecture.md](docs/architecture.md):

| Path | Holds |
|---|---|
| `src/geoip/download/` | Providers, transfers, checks and retry waits |
| `src/geoip/enricher.rs` | The readers and the cache |
| `src/geoip/refresh.rs` | Reopening a replaced database |
| `src/table/` | Table sources: config, parsing, index and queries |
| `src/secret.rs` | The redacted credential type |
| `tests/data/` | Fixtures written by `scripts/make_fixtures.py` |
| `docs/crate.md` | The crates.io page |

A new provider is a row in `src/geoip/download/source.rs`.

### Commands that test a change

```sh
hyperi-ci check              # format, clippy, audit and the test suite
cargo test --all-features    # also compiles the README's examples
cargo bench                  # lookup timings
```

The live provider tests report `ok` when they are skipped. Set `FACTBOOK_LIVE=1` to run them, and expect them to spend a provider's daily quota.

### What tends to bite

The rules the code relies on, and what breaks without them:

| Don't | Do | Why |
|---|---|---|
| Write into a database file in place | Write a `.part` file and rename it | A mapped reader faults when its file changes |
| Name `quick_cache` in a public signature | Keep it behind factbook's own types | It is 0.x, so its bumps would break consumers |
| Format a credential into a URL or an error | Hold it as `Secret` and pass it to the request builder | A logged URL would carry it |
| Test against a provider's endpoint | Serve the same response over loopback | Providers cap downloads per account |
| Test one feature set | Build each feature alone too | Code behind one feature can use another's dependency |

### Where this sits

factbook depends on no other HyperI repository. Its CI is the reusable workflow in [hyperi-ci](https://github.com/hyperi-io/hyperi-ci).
