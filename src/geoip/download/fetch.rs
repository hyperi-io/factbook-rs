// Project:   factbook
// File:      src/geoip/download/fetch.rs
// Purpose:   Streaming download + decompression for GeoIP database files
// Language:  Rust
//
// License:   Apache-2.0
// Copyright: (c) 2026 HYPERI PTY LIMITED

//! Transfer plumbing behind [`ensure_databases`](super::ensure_databases).
//!
//! The body streams to a sibling temp file rather than into memory: a city
//! database is hundreds of megabytes, and a memory-capped pod cannot afford to
//! hold the compressed and decompressed copies at once.
//!
//! Decompression and tar extraction run on
//! [`spawn_blocking`](tokio::task::spawn_blocking) -- both are synchronous
//! CPU-plus-disk work and would otherwise stall a runtime worker for the length
//! of the file.
//!
//! The free tiers these databases come from are rate limited, so a transfer is
//! assumed to be slow rather than quick: it resumes from the part file with a
//! `Range` request, reports progress while it runs, and is bounded by an idle
//! timeout rather than a total one.

use std::fs;
use std::hash::{Hash, Hasher};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use flate2::read::MultiGzDecoder;
use reqwest::{Client, RequestBuilder, StatusCode};
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

use super::verify::Guard;
use super::{DatabaseFormat, GeoIpDownloadError};
use crate::Secret;

/// Extension of the in-flight transfer file, a sibling of the destination so
/// the final rename stays on one filesystem and is therefore atomic.
const PART_EXT: &str = "part";

/// Extension of the fully-materialised file awaiting its rename.
const STAGE_EXT: &str = "staged";

/// Extension of the file the transfer's advisory lock is held on.
///
/// Its own file because the part file is unlinked and recreated mid-transfer,
/// and a lock follows the inode rather than the name.
const LOCK_EXT: &str = "lock";

/// How often a transfer in flight reports progress.
///
/// A half-hour transfer that says nothing is indistinguishable from a hang, and
/// someone kills it.
const PROGRESS_INTERVAL: Duration = Duration::from_secs(30);

/// How long a part file stays worth resuming from.
///
/// Providers that date their URLs publish a different file each month, so an
/// old prefix is discarded rather than continued into the wrong body.
const RESUME_WINDOW_SECS: u64 = 24 * 60 * 60;

/// Marker that opens the metadata section of a MaxMind DB file.
const MMDB_MARKER: &[u8] = b"\xab\xcd\xefMaxMind.com";

/// How much of a file's tail is searched for the metadata marker. The format
/// bounds the metadata section to the last 128 KiB.
const METADATA_TAIL_BYTES: u64 = 128 * 1024;

/// Length of a SHA-256 digest written as hex.
const SHA256_HEX_LEN: usize = 64;

/// Ceiling on a digest body. `sha256sum` output is one short line, so anything
/// past this is not a digest and is refused rather than buffered.
const CHECKSUM_BODY_LIMIT: usize = 4 * 1024;

/// Bytes gathered before a write is handed to the blocking pool.
///
/// Large enough that a transfer costs a few hundred hops to the pool rather than
/// one per chunk, small enough that the two batches a writer holds stay cheap.
const WRITE_BATCH_BYTES: usize = 1024 * 1024;

/// What replaces a query value in a URL that is about to be logged.
const REDACTED: &str = "<redacted>";

/// A URL safe to log or put in an error, with the userinfo and every query value
/// removed.
///
/// This crate never formats its own credentials into a URL, but a table source
/// is a string an operator wrote, and an authenticated one carries its secret in
/// the userinfo or the query. Parameter names are kept because they say which
/// endpoint shape was used and carry nothing secret.
pub(crate) fn loggable(url: &str) -> String {
    // Parsed the way the client will read it, so a spelling the parser
    // normalises into an authenticated URL (`https:user:pw@host`) is cleaned
    // with the canonical one.
    let (mut safe, query) = match reqwest::Url::parse(url) {
        Ok(mut parsed) => {
            let query = parsed.query().map(str::to_owned);
            parsed.set_query(None);
            parsed.set_fragment(None);
            let _ = parsed.set_username("");
            let _ = parsed.set_password(None);
            (parsed.to_string(), query)
        }
        Err(_) => unparsed(url),
    };
    let Some(query) = query else {
        return safe;
    };

    for (position, pair) in query.split('&').enumerate() {
        safe.push(if position == 0 { '?' } else { '&' });
        safe.push_str(pair.split_once('=').map_or(pair, |(name, _)| name));
        safe.push('=');
        safe.push_str(REDACTED);
    }

    safe
}

/// The base and query of a string the URL parser refused, with any userinfo
/// dropped.
///
/// Whatever precedes the last `@` of the authority is removed, and where there
/// is no `://` to find an authority by, whatever precedes the last `@` at all.
fn unparsed(url: &str) -> (String, Option<String>) {
    let (base, query) = match url.split_once('?') {
        Some((base, query)) => (base, Some(query.to_string())),
        None => (url, None),
    };

    let safe = match base.split_once("://") {
        Some((scheme, rest)) => {
            let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
            let host = authority
                .rsplit_once('@')
                .map_or(authority, |(_, host)| host);
            format!("{scheme}://{host}{path}")
        }
        None => base
            .rsplit_once('@')
            .map_or(base, |(_, tail)| tail)
            .to_string(),
    };

    (safe, query)
}

/// Read size while digesting a file, which runs to tens of megabytes.
const DIGEST_BUFFER_BYTES: usize = 64 * 1024;

/// Ceiling on what one compressed body may expand to.
///
/// A gzip header states nothing about the expanded size, so without a ceiling a
/// small hostile body writes until the filesystem fills -- and `data_dir`
/// defaults under `/var`, which is usually the root filesystem. Set far above
/// any real reference dataset: the largest database modelled here is under
/// 200 MB.
const MAX_EXPANDED_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Ceiling on the bytes one response body may write to its part file.
///
/// A body that keeps arriving would otherwise fill the data filesystem before
/// the expansion ceiling is ever reached, and a raw body never meets that one at
/// all. A compressed body is no larger than what it expands to, so the one
/// figure bounds both.
const MAX_BODY_BYTES: u64 = MAX_EXPANDED_BYTES;

/// Openers of a markup document, lowercase, for a payload that should be text.
const MARKUP_OPENERS: [&[u8]; 3] = [b"<!doctype", b"<html", b"<?xml"];

/// How much of a text payload is read to look for a markup opener.
const MARKUP_HEAD_BYTES: usize = 64;

/// How the downloaded bytes are packaged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Archive {
    /// The body is the database file itself.
    Raw,
    /// The body is a gzip stream wrapping the database file.
    Gzip,
    /// The body is a gzip-compressed tar carrying `member` somewhere inside.
    TarGz { member: &'static str },
}

/// Credential attached to the request.
///
/// `Debug` is hand-written: a derived one would print the secret into any error
/// report or trace that formats a request plan.
#[derive(Clone)]
pub(crate) enum Credential {
    /// Anonymous download.
    None,
    /// HTTP basic auth (MaxMind account id + licence key).
    Basic {
        username: Secret,
        password: Secret,
        /// Config fields it came from, for the message a rejection produces.
        fields: &'static str,
    },
    /// Token carried as a query parameter (IPinfo).
    QueryToken {
        name: &'static str,
        value: Secret,
        /// Config field it came from.
        fields: &'static str,
    },
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = match self {
            Self::None => "None",
            Self::Basic { .. } => "Basic(***REDACTED***)",
            Self::QueryToken { .. } => "QueryToken(***REDACTED***)",
        };
        f.write_str(kind)
    }
}

impl Credential {
    /// Attach the credential to a request.
    ///
    /// The token goes on as a query parameter here rather than being formatted
    /// into the URL string, so the URL the caller logs never carries it.
    fn apply(&self, request: RequestBuilder) -> RequestBuilder {
        match self {
            Self::None => request,
            Self::Basic {
                username, password, ..
            } => request.basic_auth(username.expose(), Some(password.expose())),
            Self::QueryToken { name, value, .. } => request.query(&[(*name, value.expose())]),
        }
    }

    /// Feed what this credential sends into `state`.
    fn identify(&self, state: &mut impl Hasher) {
        match self {
            Self::None => state.write_u8(0),
            Self::Basic {
                username, password, ..
            } => {
                state.write_u8(1);
                username.expose().hash(state);
                password.expose().hash(state);
            }
            Self::QueryToken { name, value, .. } => {
                state.write_u8(2);
                name.hash(state);
                value.expose().hash(state);
            }
        }
    }

    /// Config fields this credential was read from, when there is one.
    const fn fields(&self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Basic { fields, .. } | Self::QueryToken { fields, .. } => Some(fields),
        }
    }
}

/// Client for a transfer: the caller's when one was injected, else a default.
///
/// Cloning an injected client is cheap -- it is a handle over a shared
/// connection pool -- and it keeps the caller's proxy, root store and timeouts.
pub(crate) fn client(
    injected: Option<&Client>,
    connect_timeout: Duration,
    read_timeout: Duration,
) -> Result<Client, GeoIpDownloadError> {
    if let Some(client) = injected {
        return Ok(client.clone());
    }

    Ok(Client::builder()
        .tls_backend_rustls()
        .user_agent(format!("factbook/{}", crate::VERSION))
        // Off because a credential can ride in the query string, and reqwest's
        // referer keeps the query: it strips only user, password and fragment.
        // A provider that answers 302 -- the sapics sources always do, GitHub
        // releases redirect to a CDN -- would hand the token to the next host.
        .referer(false)
        .connect_timeout(connect_timeout)
        // An idle timeout, and deliberately no whole-request one: a database
        // body is hundreds of megabytes, so a total-time limit caps the link
        // speed a deployment is allowed to have. This fails a connection that
        // has stopped delivering, and lets a slow one finish.
        .read_timeout(read_timeout)
        .build()?)
}

/// One database transfer: where from, where to, and how it is packaged.
#[derive(Debug)]
pub(crate) struct Transfer {
    pub(crate) url: String,
    /// URL tried when `url` returns 404, for a provider that dates its files
    /// and has not published the current one yet.
    pub(crate) fallback_url: Option<String>,
    /// URL of the digest the provider publishes beside the file, where it
    /// publishes one.
    pub(crate) checksum_url: Option<String>,
    pub(crate) dest: PathBuf,
    pub(crate) archive: Archive,
    /// Format of the file this transfer produces, which decides how its
    /// contents are checked.
    pub(crate) format: DatabaseFormat,
    pub(crate) credential: Credential,
}

impl Transfer {
    /// Feed everything this transfer sends, and where it writes, into `state`.
    pub(crate) fn identify(&self, state: &mut impl Hasher) {
        self.url.hash(state);
        self.fallback_url.hash(state);
        self.checksum_url.hash(state);
        self.dest.hash(state);
        self.credential.identify(state);
    }

    /// The same transfer with nothing checked beyond the format and the digest.
    ///
    /// This is the shape the transport, archive and status cases are asserted
    /// against, where the bodies are stand-ins rather than databases.
    #[cfg(test)]
    pub(crate) async fn run(self, client: &Client) -> Result<PathBuf, GeoIpDownloadError> {
        self.run_guarded(client, Guard::OFF).await
    }

    /// The same, refusing a body past `limit` bytes, so a test reaches the
    /// refusal without transferring four gigabytes.
    #[cfg(test)]
    pub(crate) async fn run_within(
        self,
        client: &Client,
        limit: u64,
    ) -> Result<PathBuf, GeoIpDownloadError> {
        self.fetch(client, Guard::OFF, limit).await
    }

    /// Fetch, materialise and atomically move the database into place, refusing
    /// a staged file the guard will not admit.
    ///
    /// Returns the destination path on success.
    pub(crate) async fn run_guarded(
        self,
        client: &Client,
        guard: Guard,
    ) -> Result<PathBuf, GeoIpDownloadError> {
        self.fetch(client, guard, MAX_BODY_BYTES).await
    }

    /// [`Self::run_guarded`], refusing a body past `limit` bytes.
    async fn fetch(
        self,
        client: &Client,
        guard: Guard,
        limit: u64,
    ) -> Result<PathBuf, GeoIpDownloadError> {
        if let Some(parent) = self.dest.parent() {
            fs::create_dir_all(parent)?;
        }

        let part = with_extension(&self.dest, PART_EXT);

        // Two processes sharing a data directory would otherwise interleave
        // writes into one part file. The kernel drops this lock when the
        // process holding it dies, so a crash cannot leave it held.
        //
        // The lock lives on its own file, never on the part file: a lock is
        // held on an inode rather than a path, and the transfer unlinks and
        // recreates the part file on the fallback and on every refusal. A
        // second process opening the fresh inode would then take a lock nobody
        // was holding and write alongside the first.
        let lock_path = with_extension(&self.dest, LOCK_EXT);
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => {
                return Err(GeoIpDownloadError::Busy {
                    path: self.dest.display().to_string(),
                });
            }
            // A filesystem with no lock support must not stop a lone process
            // from downloading. At warn because it silently removes the only
            // thing stopping two replicas sharing a volume from interleaving
            // their writes into one staged file.
            Err(fs::TryLockError::Error(e)) => {
                warn!(
                    dest = %self.dest.display(),
                    error = %e,
                    "file locking unavailable, so a concurrent writer cannot be detected"
                );
            }
        }

        info!(
            url = %loggable(&self.url),
            dest = %self.dest.display(),
            archive = ?self.archive,
            "downloading GeoIP database"
        );

        // Shared with every write handed to the blocking pool, so a cancelled
        // transfer keeps the lock until its last write has landed.
        let lock = Arc::new(lock);

        // A failure keeps the part file: what it holds is a valid prefix of the
        // body, and the next run resumes from it rather than re-fetching tens of
        // megabytes. Only materialise writes the destination, so a part file is
        // never mistaken for a database.
        let bytes = match self.stream_with_fallback(client, &part, &lock, limit).await {
            Ok(bytes) => bytes,
            Err(e) => {
                // A transfer that wrote nothing leaves no part file behind, so
                // taking the lock does not litter the data directory.
                if fs::metadata(&part).is_ok_and(|meta| meta.len() == 0) {
                    let _ = fs::remove_file(&part);
                }
                return Err(e);
            }
        };

        if let Some(checksum_url) = self.checksum_url.clone() {
            let expected = fetch_checksum(client, &checksum_url, &self.credential).await?;
            let checked = part.clone();
            let actual = tokio::task::spawn_blocking(move || sha256_of(&checked)).await??;
            if actual != expected {
                // The bytes are known bad, so they are not kept for a resume.
                let _ = fs::remove_file(&part);
                return Err(self.rejected(GeoIpDownloadError::ChecksumMismatch {
                    url: loggable(&checksum_url),
                    expected,
                    actual,
                }));
            }
        }

        let dest = self.dest.clone();
        let archive = self.archive;
        let format = self.format;
        let staged = with_extension(&dest, STAGE_EXT);
        // The lock moves into the blocking step, because a cancelled caller
        // drops this future and not that step: it is released only once the
        // part and staged files are renamed or removed.
        let final_size = tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            super::testkit::checkpoint(&dest);
            let result = materialise_guarded(&part, &staged, &dest, archive, format, &guard);
            let _ = fs::remove_file(&part);
            if result.is_err() {
                let _ = fs::remove_file(&staged);
            }
            drop(lock);
            result
        })
        .await?
        .map_err(|e| self.rejected(e))?;

        info!(
            dest = %self.dest.display(),
            downloaded_bytes = bytes,
            database_bytes = final_size,
            "GeoIP database ready"
        );
        Ok(self.dest)
    }

    /// Report a download that arrived but was not usable.
    ///
    /// Logged at error because the copy already on disk is now the one being
    /// served, and it will keep being served until a later download passes.
    fn rejected(&self, error: GeoIpDownloadError) -> GeoIpDownloadError {
        error!(
            url = %loggable(&self.url),
            dest = %self.dest.display(),
            reason = %error,
            "rejected a GeoIP download, keeping the file already on disk"
        );
        error
    }

    /// Stream the primary URL, retrying the fallback on a 404 alone.
    ///
    /// Any other status is the provider's answer about this request and is
    /// reported as it stands; only a missing file is worth asking twice for.
    async fn stream_with_fallback(
        &self,
        client: &Client,
        part: &Path,
        lock: &Arc<fs::File>,
        limit: u64,
    ) -> Result<u64, GeoIpDownloadError> {
        let primary = self.stream_to(client, &self.url, part, lock, limit).await;

        let Some(fallback) = self.fallback_url.as_deref() else {
            return primary;
        };
        if !matches!(
            primary,
            Err(GeoIpDownloadError::UnexpectedStatus { status: 404, .. })
        ) {
            return primary;
        }

        warn!(
            url = %loggable(&self.url),
            fallback = %loggable(fallback),
            "GeoIP database not published at that URL, trying the previous one"
        );
        // The fallback is a different file, so anything already transferred
        // belongs to the other URL and cannot be resumed into this one.
        let _ = fs::remove_file(part);
        self.stream_to(client, fallback, part, lock, limit).await
    }

    /// Stream the response body of `url` to `part`, returning the total bytes
    /// the part file now holds.
    async fn stream_to(
        &self,
        client: &Client,
        url: &str,
        part: &Path,
        lock: &Arc<fs::File>,
        limit: u64,
    ) -> Result<u64, GeoIpDownloadError> {
        // Called either way: it also drops a part file past the resume window,
        // which has to happen whether or not the offset is usable.
        let offset = resumable_offset(part);
        let resume_from = if resume_is_checkable(self.archive, self.checksum_url.is_some()) {
            offset
        } else {
            0
        };

        match self
            .stream_from(client, url, part, lock, resume_from, limit)
            .await
        {
            // A part file already as long as the body makes the range start at
            // its end, which a server answers with 416.
            Err(GeoIpDownloadError::UnexpectedStatus { status: 416, .. }) if resume_from > 0 => {
                let _ = fs::remove_file(part);
                self.stream_from(client, url, part, lock, 0, limit).await
            }
            other => other,
        }
    }

    /// Stream `url` to `part`, continuing from byte `resume_from` when it is
    /// above zero, and refusing a body that would leave the part file past
    /// `limit` bytes.
    async fn stream_from(
        &self,
        client: &Client,
        url: &str,
        part: &Path,
        lock: &Arc<fs::File>,
        resume_from: u64,
        limit: u64,
    ) -> Result<u64, GeoIpDownloadError> {
        let mut request = self.credential.apply(client.get(url));
        if resume_from > 0 {
            request = request.header(reqwest::header::RANGE, format!("bytes={resume_from}-"));
        }

        // One attempt per call. A failure leaves the part file for the next run
        // to continue from, so a retry layer would only repeat inside a process
        // what the freshness check already does across runs.
        //
        // The URL is stripped from any transport error because the request URL
        // carries the IPinfo token as a query parameter and the error is logged
        // verbatim by the non-fatal path above.
        let mut response = request.send().await.map_err(reqwest::Error::without_url)?;
        let status = response.status();

        // reqwest reports a 4xx or 5xx as a completed round trip, so the status
        // check is ours to make.
        if !status.is_success() {
            return Err(refused(url, status, response.headers(), &self.credential));
        }

        // Only a 206 is the server agreeing to continue. Any other success is
        // the whole body, so the prefix is discarded rather than appended to --
        // appending it would silently build a corrupt file.
        let resuming = resume_from > 0 && status == StatusCode::PARTIAL_CONTENT;
        let mut written = if resuming { resume_from } else { 0 };
        // What the part file already held. A range the server ignored leaves
        // `resume_from` set while nothing was kept, so the rate has to measure
        // against this rather than against `resume_from`.
        let carried = written;
        let expected = response
            .content_length()
            .map(|length| length.saturating_add(written));

        // A declared length past the ceiling is refused before a byte lands,
        // and any prefix kept for it goes too: it belongs to a body that can
        // never be admitted.
        if expected.is_some_and(|expected| expected > limit) {
            let _ = fs::remove_file(part);
            return Err(GeoIpDownloadError::TooLarge {
                url: loggable(url),
                limit,
            });
        }

        let file = if resuming {
            fs::OpenOptions::new().append(true).open(part)?
        } else {
            fs::File::create(part)?
        };
        let mut writer = PartWriter::new(file, part, lock);

        if resume_from > 0 {
            info!(
                url = %loggable(url),
                resumed_from = resume_from,
                honoured = resuming,
                "continuing an interrupted GeoIP download"
            );
        }

        let started = Instant::now();
        let mut reported = Instant::now();
        loop {
            let chunk = match response.chunk().await {
                Ok(Some(chunk)) => chunk,
                Ok(None) => break,
                // What arrived is a valid prefix, so it is landed for the next
                // run to resume from.
                Err(e) => {
                    if writer.finish().await.is_err() {
                        let _ = fs::remove_file(part);
                    }
                    return Err(e.without_url().into());
                }
            };

            // An undeclared or understated length is caught here, before the
            // chunk that would cross the ceiling is written.
            if written.saturating_add(chunk.len() as u64) > limit {
                drop(writer);
                let _ = fs::remove_file(part);
                return Err(GeoIpDownloadError::TooLarge {
                    url: loggable(url),
                    limit,
                });
            }

            // A write that fails leaves the part file in a state this process
            // cannot describe -- a full disk truncates it silently -- so it goes
            // rather than being resumed from.
            if let Err(e) = writer.write(&chunk).await {
                drop(writer);
                let _ = fs::remove_file(part);
                return Err(e.into());
            }
            written += chunk.len() as u64;

            if reported.elapsed() >= PROGRESS_INTERVAL {
                info!(
                    url = %loggable(url),
                    downloaded_bytes = written,
                    expected_bytes = expected,
                    rate_kib_per_sec = rate_kib_per_sec(written - carried, started.elapsed()),
                    "downloading GeoIP database"
                );
                reported = Instant::now();
            }
        }

        if let Err(e) = writer.finish().await {
            let _ = fs::remove_file(part);
            return Err(e.into());
        }

        // A body that ends early is otherwise indistinguishable from a small
        // database. The HTTP layer rejects an incomplete body first; this is the
        // guard for a response that ends cleanly and short anyway. What arrived
        // is kept: it is a valid prefix to resume from.
        if let Some(expected) = expected
            && written != expected
        {
            return Err(GeoIpDownloadError::Truncated {
                url: loggable(url),
                expected,
                actual: written,
            });
        }

        Ok(written)
    }
}

/// A part file written on the blocking pool, one batch in flight at a time.
///
/// Holds at most two batches: the one gathering and the one being written.
struct PartWriter {
    /// The file, while no write holds it.
    file: Option<fs::File>,

    /// The write in flight, which hands back the file, its emptied buffer and
    /// how the write went.
    pending: Option<JoinHandle<(fs::File, Vec<u8>, io::Result<()>)>>,

    /// Bytes gathered for the next write.
    gathered: Vec<u8>,

    /// A buffer a finished write handed back, reused for the next batch.
    spare: Vec<u8>,

    /// The transfer's lock, held by every write in flight.
    lock: Arc<fs::File>,

    /// The part file's path, for the test checkpoint.
    #[cfg(test)]
    path: PathBuf,
}

impl PartWriter {
    /// A writer over `file`, the part file open at `path`.
    fn new(file: fs::File, path: &Path, lock: &Arc<fs::File>) -> Self {
        #[cfg(not(test))]
        let _ = path;
        Self {
            file: Some(file),
            pending: None,
            gathered: Vec::with_capacity(WRITE_BATCH_BYTES),
            spare: Vec::new(),
            lock: Arc::clone(lock),
            #[cfg(test)]
            path: path.to_path_buf(),
        }
    }

    /// Gather `chunk`, handing a full batch to the blocking pool.
    ///
    /// A failed write is reported by a later call, once it has landed.
    async fn write(&mut self, chunk: &[u8]) -> io::Result<()> {
        self.gathered.extend_from_slice(chunk);
        if self.gathered.len() >= WRITE_BATCH_BYTES {
            self.send().await?;
        }
        Ok(())
    }

    /// Write whatever is gathered, wait for every write to land, and flush.
    async fn finish(mut self) -> io::Result<()> {
        if !self.gathered.is_empty() {
            self.send().await?;
        }
        self.settle().await?;
        match self.file.take() {
            Some(mut file) => io::Write::flush(&mut file),
            None => Err(lost()),
        }
    }

    /// Hand the gathered bytes to the blocking pool once the last write lands.
    async fn send(&mut self) -> io::Result<()> {
        self.settle().await?;
        let mut file = self.file.take().ok_or_else(lost)?;
        let mut batch = std::mem::replace(&mut self.gathered, std::mem::take(&mut self.spare));
        let lock = Arc::clone(&self.lock);
        #[cfg(test)]
        let path = self.path.clone();

        self.pending = Some(tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            super::testkit::checkpoint(&path);
            let written = io::Write::write_all(&mut file, &batch);
            drop(lock);
            batch.clear();
            (file, batch, written)
        }));
        Ok(())
    }

    /// Wait for the write in flight, taking the file back.
    async fn settle(&mut self) -> io::Result<()> {
        let Some(write) = self.pending.take() else {
            return Ok(());
        };
        let (file, spare, written) = write.await.map_err(io::Error::from)?;
        self.file = Some(file);
        self.spare = spare;
        written
    }
}

/// The error for a writer whose file went with a write that never returned.
fn lost() -> io::Error {
    io::Error::other("the part file was lost to a write that did not complete")
}

/// Turn a refusing response into the error that describes it.
///
/// The distinction that matters is permanent against transient: a rejected
/// credential is a config fault and retrying it burns quota, while a 429 or a
/// 5xx is worth coming back to.
fn refused(
    url: &str,
    status: StatusCode,
    headers: &reqwest::header::HeaderMap,
    credential: &Credential,
) -> GeoIpDownloadError {
    if status == StatusCode::TOO_MANY_REQUESTS {
        return GeoIpDownloadError::RateLimited {
            url: loggable(url),
            // Providers ban a client that ignores this, so the delay is carried
            // to the caller rather than being retried inside the transfer.
            retry_after_secs: headers
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().parse().ok()),
        };
    }

    // A provider that authenticated the request and then refused this database
    // is answering a different question from one that refused the credential.
    // MaxMind separates them: 401 for a bad licence key, 403 for a valid
    // account with no entitlement to the edition asked for.
    if let Some(fields) = credential.fields() {
        if status == StatusCode::UNAUTHORIZED {
            return GeoIpDownloadError::CredentialRejected {
                url: loggable(url),
                status: status.as_u16(),
                fields,
            };
        }
        if status == StatusCode::FORBIDDEN {
            return GeoIpDownloadError::NotEntitled { url: loggable(url) };
        }
    }

    GeoIpDownloadError::UnexpectedStatus {
        url: loggable(url),
        status: status.as_u16(),
    }
}

/// Whether continuing a part file can be checked afterwards.
///
/// Nothing binds a resumed range to the bytes it resumed from -- no `If-Range`,
/// and a server may answer 206 from a rebuilt file -- so a prefix from one build
/// can be spliced onto the tail of the next. The splice has to be caught after
/// the fact, and only two things catch it: a digest the publisher signs the
/// whole file with, or a compressed container whose own integrity check fails on
/// a seam. A raw body with no digest has neither, so it starts again.
const fn resume_is_checkable(archive: Archive, has_digest: bool) -> bool {
    has_digest || !matches!(archive, Archive::Raw)
}

/// Bytes already transferred that are worth continuing from.
///
/// A part file past the resume window is removed rather than continued: it may
/// belong to a URL the provider has since replaced.
fn resumable_offset(part: &Path) -> u64 {
    let Ok(metadata) = fs::metadata(part) else {
        return 0;
    };

    let age = metadata
        .modified()
        .ok()
        .and_then(|modified| SystemTime::now().duration_since(modified).ok());
    if age.is_some_and(|age| age.as_secs() < RESUME_WINDOW_SECS) {
        metadata.len()
    } else {
        let _ = fs::remove_file(part);
        0
    }
}

/// Observed transfer rate, for the progress line.
///
/// Elapsed time is floored at a second so a fast first interval does not divide
/// by zero.
const fn rate_kib_per_sec(written: u64, elapsed: Duration) -> u64 {
    let seconds = elapsed.as_secs();
    written / 1024 / if seconds == 0 { 1 } else { seconds }
}

/// The digest a provider publishes beside a file.
///
/// The body is `sha256sum` output -- the digest, then the file name -- so only
/// the first field is read.
///
/// The credential is applied here too: MaxMind gates its digest behind the same
/// account as the database.
async fn fetch_checksum(
    client: &Client,
    url: &str,
    credential: &Credential,
) -> Result<String, GeoIpDownloadError> {
    let mut response = credential
        .apply(client.get(url))
        .send()
        .await
        .map_err(reqwest::Error::without_url)?;
    let status = response.status();
    if !status.is_success() {
        return Err(GeoIpDownloadError::UnexpectedStatus {
            url: loggable(url),
            status: status.as_u16(),
        });
    }

    // Read a bounded prefix rather than the whole body: a digest endpoint that
    // answers with gigabytes would otherwise be buffered whole before the
    // length check below ever runs.
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)?
    {
        bytes.extend_from_slice(&chunk);
        if bytes.len() > CHECKSUM_BODY_LIMIT {
            return Err(GeoIpDownloadError::MalformedChecksum { url: loggable(url) });
        }
    }

    let body = String::from_utf8_lossy(&bytes);
    let digest = body.split_whitespace().next().unwrap_or_default();
    if digest.len() != SHA256_HEX_LEN || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(GeoIpDownloadError::MalformedChecksum { url: loggable(url) });
    }

    Ok(digest.to_ascii_lowercase())
}

/// SHA-256 of a file, as lowercase hex. Blocking: it reads the whole file.
fn sha256_of(path: &Path) -> Result<String, GeoIpDownloadError> {
    use sha2::Digest;

    let mut file = fs::File::open(path)?;
    let mut hasher = sha2::Sha256::new();
    let mut buffer = vec![0u8; DIGEST_BUFFER_BYTES];

    loop {
        let read = io::Read::read(&mut file, &mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }

    let mut hex = String::with_capacity(SHA256_HEX_LEN);
    for byte in hasher.finalize() {
        use std::fmt::Write;
        let _ = write!(hex, "{byte:02x}");
    }
    Ok(hex)
}

/// Whether the file holds what its declared format requires.
///
/// Providers answer 200 with a login page or an error page often enough that a
/// status check is not evidence of a database, and a rename would then wedge
/// that page in place of the last good copy: its mtime is fresh, so nothing
/// re-downloads it.
fn holds_a_database(path: &Path, format: DatabaseFormat) -> Result<bool, io::Error> {
    match format {
        // The format requires the marker, and the spec bounds the metadata
        // section to the tail, so only the tail is read.
        DatabaseFormat::Mmdb => {
            let mut file = fs::File::open(path)?;
            let length = file.metadata()?.len();
            io::Seek::seek(
                &mut file,
                io::SeekFrom::Start(length.saturating_sub(METADATA_TAIL_BYTES)),
            )?;

            let mut tail = Vec::new();
            io::Read::read_to_end(&mut file, &mut tail)?;
            Ok(tail
                .windows(MMDB_MARKER.len())
                .any(|window| window == MMDB_MARKER))
        }

        // Text has no marker to require, so the check is the other way round:
        // reject the markup an error or login page opens with.
        DatabaseFormat::Csv | DatabaseFormat::Json => {
            let mut head = vec![0u8; MARKUP_HEAD_BYTES];
            let read = io::Read::read(&mut fs::File::open(path)?, &mut head)?;
            let head = head[..read].to_ascii_lowercase();
            Ok(!MARKUP_OPENERS.iter().any(|opener| head.starts_with(opener)))
        }
    }
}

/// Turn the transferred bytes into the destination file, with nothing checked
/// beyond the format.
///
/// This is the shape the archive and format cases are asserted against.
#[cfg(test)]
fn materialise(
    part: &Path,
    staged: &Path,
    dest: &Path,
    archive: Archive,
    format: DatabaseFormat,
) -> Result<u64, GeoIpDownloadError> {
    materialise_guarded(part, staged, dest, archive, format, &Guard::OFF)
}

/// Turn the transferred bytes into the destination file. Blocking: gzip and tar
/// decode are synchronous and this runs on the blocking pool.
fn materialise_guarded(
    part: &Path,
    staged: &Path,
    dest: &Path,
    archive: Archive,
    format: DatabaseFormat,
    guard: &Guard,
) -> Result<u64, GeoIpDownloadError> {
    let source = fs::File::open(part)?;

    match archive {
        Archive::Raw => {
            fs::rename(part, staged)?;
        }
        Archive::Gzip => {
            let decoder = MultiGzDecoder::new(io::BufReader::new(source));
            let mut out = io::BufWriter::new(fs::File::create(staged)?);
            copy_bounded(decoder, &mut out, dest, MAX_EXPANDED_BYTES)?;
        }
        Archive::TarGz { member } => {
            extract_member(source, staged, member, dest)?;
        }
    }

    // Checked before the rename, so a body that is not a database leaves the
    // copy already at the destination exactly as it is.
    if !holds_a_database(staged, format)? {
        return Err(GeoIpDownloadError::NotADatabase {
            url: dest.display().to_string(),
            expected: format.name(),
        });
    }

    // What the format cannot state: whether the file answers anything, and
    // whether it is the size of a database. Also before the rename, for the same
    // reason.
    guard.admit(staged, dest, format)?;

    let size = fs::metadata(staged)?.len();

    // A rename is atomic against another process but says nothing about the
    // bytes reaching disk. Without this, a crash in the window leaves a torn
    // file carrying a fresh mtime, which the freshness check then refuses to
    // replace for the whole of `max_age_days`.
    fs::OpenOptions::new()
        .write(true)
        .open(staged)?
        .sync_all()?;
    fs::rename(staged, dest)?;
    // Best effort: makes the rename itself durable, and not every filesystem
    // allows a directory to be synced.
    if let Some(parent) = dest.parent() {
        let _ = fs::File::open(parent).and_then(|dir| dir.sync_all());
    }

    Ok(size)
}

/// Copy a decompressed stream, refusing one that runs past the ceiling.
///
/// Reads one byte past the limit so a body sitting exactly on it is admitted
/// rather than reported as an overrun.
/// The limit is a parameter rather than read from the constant, so a test can
/// reach the refusal without expanding four gigabytes.
fn copy_bounded(
    source: impl io::Read,
    out: &mut impl io::Write,
    dest: &Path,
    limit: u64,
) -> Result<(), GeoIpDownloadError> {
    let written = io::copy(&mut source.take(limit + 1), out)?;
    io::Write::flush(out)?;

    if written > limit {
        return Err(GeoIpDownloadError::TooLarge {
            url: dest.display().to_string(),
            limit,
        });
    }

    Ok(())
}

/// Extract a single named member from a gzip-compressed tar.
///
/// The archives carry the file under a dated directory
/// (`GeoLite2-City_20241231/GeoLite2-City.mmdb`), so the match is on the file
/// name rather than the full path.
fn extract_member(
    source: fs::File,
    staged: &Path,
    member: &'static str,
    dest: &Path,
) -> Result<(), GeoIpDownloadError> {
    let decoder = MultiGzDecoder::new(io::BufReader::new(source));
    let mut archive = tar::Archive::new(decoder);
    let mut found = false;

    for entry in archive.entries()? {
        let mut entry = entry?;
        // A directory entry can carry the member's name and copies zero bytes,
        // which would stage an empty file rather than report the member absent.
        let is_file = entry.header().entry_type().is_file();
        let is_match = is_file && entry.path()?.file_name().is_some_and(|name| name == member);
        if is_match {
            let mut out = io::BufWriter::new(fs::File::create(staged)?);
            copy_bounded(&mut entry, &mut out, dest, MAX_EXPANDED_BYTES)?;
            found = true;
            break;
        }
    }

    if !found {
        return Err(GeoIpDownloadError::ArchiveMemberMissing { member });
    }

    // The gzip trailer's CRC is checked only when the decoder reaches the end of
    // the stream, so read on past the member. A part file resumed from a prefix
    // of another build fails here when it has no digest to fail against.
    copy_bounded(
        archive.into_inner(),
        &mut io::sink(),
        dest,
        MAX_EXPANDED_BYTES,
    )
}

/// Append an extension rather than replacing one: `foo.mmdb` becomes
/// `foo.mmdb.part`, so two providers writing different databases into the same
/// directory never collide on a temp name.
fn with_extension(path: &Path, extension: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".");
    name.push(extension);
    PathBuf::from(name)
}

#[cfg(test)]
mod tests {
    use tar::EntryType;

    use super::*;
    use crate::geoip::download::testkit::{gzip, mmdb_body, tar_gz, tar_gz_of};

    #[test]
    fn temp_names_append_rather_than_replace() {
        let dest = Path::new("/var/lib/geoip/dbip-city-lite.mmdb");
        assert_eq!(
            with_extension(dest, PART_EXT),
            PathBuf::from("/var/lib/geoip/dbip-city-lite.mmdb.part")
        );
        assert_eq!(
            with_extension(dest, STAGE_EXT),
            PathBuf::from("/var/lib/geoip/dbip-city-lite.mmdb.staged")
        );
    }

    #[test]
    fn credential_debug_never_shows_the_secret() {
        let basic = Credential::Basic {
            username: "account-1234".into(),
            password: "licence-abcd".into(),
            fields: "auto_download.maxmind_account_id",
        };
        let token = Credential::QueryToken {
            name: "token",
            value: "token-wxyz".into(),
            fields: "auto_download.ipinfo_token",
        };
        assert_eq!(format!("{basic:?}"), "Basic(***REDACTED***)");
        assert_eq!(format!("{token:?}"), "QueryToken(***REDACTED***)");
        assert_eq!(format!("{:?}", Credential::None), "None");

        // The field name is config, not a secret, so it survives the redaction.
        assert_eq!(basic.fields(), Some("auto_download.maxmind_account_id"));
        assert_eq!(Credential::None.fields(), None);
    }

    #[test]
    fn transfer_debug_never_shows_the_secret() {
        let transfer = Transfer {
            url: "https://example.invalid/db.mmdb".into(),
            fallback_url: None,
            checksum_url: None,
            dest: PathBuf::from("/tmp/db.mmdb"),
            archive: Archive::Raw,
            format: DatabaseFormat::Mmdb,
            credential: Credential::QueryToken {
                name: "token",
                value: "token-wxyz".into(),
                fields: "auto_download.ipinfo_token",
            },
        };
        let rendered = format!("{transfer:?}");
        assert!(!rendered.contains("token-wxyz"), "{rendered}");
        assert!(rendered.contains("REDACTED"), "{rendered}");
    }

    #[test]
    fn a_body_that_expands_past_the_ceiling_is_refused() {
        // A gzip header states nothing about the expanded size, so the ceiling
        // is the only thing standing between a hostile body and a full disk.
        let dest = Path::new("/tmp/db.mmdb");
        let mut out = Vec::new();

        // Exactly on the limit is admitted.
        copy_bounded(&b"12345678"[..], &mut out, dest, 8).unwrap();
        assert_eq!(out, b"12345678");

        let mut out = Vec::new();
        let err = copy_bounded(&b"123456789"[..], &mut out, dest, 8).unwrap_err();
        assert!(
            matches!(err, GeoIpDownloadError::TooLarge { limit: 8, .. }),
            "{err:?}"
        );
    }

    #[test]
    fn a_logged_url_keeps_its_parameter_names_and_drops_their_values() {
        // A table source is a string an operator wrote, and an authenticated
        // one has nowhere to carry its token but the query.
        assert_eq!(
            loggable("https://internal.example/feed.csv?api_key=AKIAsecret"),
            "https://internal.example/feed.csv?api_key=<redacted>"
        );
        assert_eq!(
            loggable("https://example.invalid/db?suffix=tar.gz&token=abc"),
            "https://example.invalid/db?suffix=<redacted>&token=<redacted>"
        );

        // A parameter with no value still loses nothing, and a URL with no
        // query is left exactly as it was.
        assert_eq!(
            loggable("https://example.invalid/db?bare"),
            "https://example.invalid/db?bare=<redacted>"
        );
        assert_eq!(
            loggable("https://example.invalid/db.mmdb"),
            "https://example.invalid/db.mmdb"
        );
    }

    #[test]
    fn a_logged_url_drops_the_userinfo_basic_auth_is_sent_from() {
        for (url, shown) in [
            (
                "https://user:pw@internal.example/feed.csv",
                "https://internal.example/feed.csv",
            ),
            (
                "https://token@internal.example:8443/feed.csv?key=abc",
                "https://internal.example:8443/feed.csv?key=<redacted>",
            ),
            // An `@` after the authority belongs to the path.
            (
                "https://example.invalid/feed@2.csv",
                "https://example.invalid/feed@2.csv",
            ),
            // Spellings the parser normalises into the same authenticated URL.
            (
                "https:user:sekrit@example.net/feed.csv",
                "https://example.net/feed.csv",
            ),
            (
                "https:///user:sekrit@example.net/feed.csv",
                "https://example.net/feed.csv",
            ),
            (
                "https:\\\\user:sekrit@example.net\\feed.csv#sekrit",
                "https://example.net/feed.csv",
            ),
            // Refused by the parser, so only the fallback can clean them.
            (
                "https://user:sekrit@exa mple.net/x.csv",
                "https://exa mple.net/x.csv",
            ),
            ("https:user:sekrit@exa mple.net/x.csv", "exa mple.net/x.csv"),
            ("not a url", "not a url"),
        ] {
            assert_eq!(loggable(url), shown, "{url}");
        }
    }

    #[test]
    fn the_default_client_builds() {
        // The default arm sets a TLS backend, a user agent and two timeouts, any
        // of which can fail the build at runtime rather than at compile time.
        let built = client(None, Duration::from_secs(30), Duration::from_secs(60));
        assert!(built.is_ok());
    }

    #[test]
    fn an_injected_client_is_used_as_it_stands() {
        let injected = Client::new();
        let built = client(
            Some(&injected),
            Duration::from_secs(30),
            Duration::from_secs(60),
        );
        assert!(built.is_ok());
    }

    #[test]
    fn the_progress_rate_survives_a_sub_second_interval() {
        // A first report can land inside the first second, and dividing by a
        // zero elapsed time would panic.
        assert_eq!(rate_kib_per_sec(4096, Duration::from_millis(10)), 4);
        assert_eq!(rate_kib_per_sec(0, Duration::ZERO), 0);
        assert_eq!(
            rate_kib_per_sec(10 * 1024 * 30, Duration::from_secs(30)),
            10
        );
    }

    #[test]
    fn an_absent_part_file_resumes_from_zero() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(resumable_offset(&dir.path().join("absent.part")), 0);
    }

    #[test]
    fn a_recent_part_file_offers_its_length() {
        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join("db.mmdb.part");
        fs::write(&part, b"twelve bytes").unwrap();

        assert_eq!(resumable_offset(&part), 12);
        assert!(part.exists(), "a resumable part file is kept");
    }

    #[test]
    fn materialise_gzip_writes_the_decompressed_file() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("db.mmdb");
        let part = with_extension(&dest, PART_EXT);
        let staged = with_extension(&dest, STAGE_EXT);

        let payload = mmdb_body(b"a body that round-trips");
        fs::write(&part, gzip(&payload)).unwrap();

        let size = materialise(&part, &staged, &dest, Archive::Gzip, DatabaseFormat::Mmdb).unwrap();
        assert_eq!(usize::try_from(size).unwrap(), payload.len());
        assert_eq!(fs::read(&dest).unwrap(), payload);
        assert!(!staged.exists(), "staged file must be renamed away");
    }

    #[test]
    fn materialise_raw_renames_the_body_into_place() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("db.mmdb");
        let part = with_extension(&dest, PART_EXT);
        let staged = with_extension(&dest, STAGE_EXT);

        let payload = mmdb_body(b"raw body");
        fs::write(&part, &payload).unwrap();
        let size = materialise(&part, &staged, &dest, Archive::Raw, DatabaseFormat::Mmdb).unwrap();

        assert_eq!(usize::try_from(size).unwrap(), payload.len());
        assert_eq!(fs::read(&dest).unwrap(), payload);
    }

    #[test]
    fn materialise_rejects_a_body_that_is_not_a_database() {
        // A provider answering 200 with a page reaches here looking like a
        // successful transfer.
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("db.mmdb");
        let part = with_extension(&dest, PART_EXT);
        let staged = with_extension(&dest, STAGE_EXT);

        fs::write(&part, b"<html><title>Log in</title></html>").unwrap();
        let err =
            materialise(&part, &staged, &dest, Archive::Raw, DatabaseFormat::Mmdb).unwrap_err();

        assert!(
            matches!(err, GeoIpDownloadError::NotADatabase { .. }),
            "{err:?}"
        );
        assert!(!dest.exists());
    }

    #[test]
    fn materialise_tar_gz_extracts_the_named_member() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("GeoLite2-City.mmdb");
        let part = with_extension(&dest, PART_EXT);
        let staged = with_extension(&dest, STAGE_EXT);

        // Mirror the real layout: the member sits under a dated directory.
        let payload = mmdb_body(b"city database bytes");
        fs::write(&part, tar_gz("GeoLite2-City.mmdb", &payload)).unwrap();

        let size = materialise(
            &part,
            &staged,
            &dest,
            Archive::TarGz {
                member: "GeoLite2-City.mmdb",
            },
            DatabaseFormat::Mmdb,
        )
        .unwrap();

        assert_eq!(usize::try_from(size).unwrap(), payload.len());
        assert_eq!(fs::read(&dest).unwrap(), payload);
    }

    #[test]
    fn materialise_tar_gz_reports_a_missing_member() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("GeoLite2-ASN.mmdb");
        let part = with_extension(&dest, PART_EXT);
        let staged = with_extension(&dest, STAGE_EXT);

        fs::write(&part, tar_gz_of(&[])).unwrap();

        let err = materialise(
            &part,
            &staged,
            &dest,
            Archive::TarGz {
                member: "GeoLite2-ASN.mmdb",
            },
            DatabaseFormat::Mmdb,
        )
        .unwrap_err();

        assert!(
            matches!(err, GeoIpDownloadError::ArchiveMemberMissing { member } if member == "GeoLite2-ASN.mmdb"),
            "{err:?}"
        );
        assert!(!dest.exists());
    }

    /// Extract `member` from `archive`, reporting what landed at the
    /// destination.
    fn extract(
        archive: &[u8],
        member: &'static str,
    ) -> (tempfile::TempDir, PathBuf, Result<u64, GeoIpDownloadError>) {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join(member);
        let part = with_extension(&dest, PART_EXT);
        let staged = with_extension(&dest, STAGE_EXT);
        fs::write(&part, archive).unwrap();

        let result = materialise(
            &part,
            &staged,
            &dest,
            Archive::TarGz { member },
            DatabaseFormat::Mmdb,
        );
        (dir, dest, result)
    }

    #[test]
    fn materialise_tar_gz_takes_the_first_member_carrying_the_name() {
        // A rebuilt archive can carry the name twice, and taking the later one
        // would make which copy lands depend on an order no publisher states.
        let first = mmdb_body(b"the copy the extraction stops at");
        let second = mmdb_body(b"a second copy filed under the same name");
        let archive = tar_gz_of(&[
            (
                "GeoLite2-City_20241231/GeoLite2-City.mmdb",
                EntryType::Regular,
                &first,
            ),
            (
                "GeoLite2-City_20250131/GeoLite2-City.mmdb",
                EntryType::Regular,
                &second,
            ),
        ]);

        let (_dir, dest, result) = extract(&archive, "GeoLite2-City.mmdb");

        assert_eq!(usize::try_from(result.unwrap()).unwrap(), first.len());
        assert_eq!(fs::read(&dest).unwrap(), first);
    }

    #[test]
    fn materialise_tar_gz_does_not_take_a_directory_for_the_member() {
        // A directory entry can carry the member's name and copies zero bytes,
        // so matching it would stage an empty file rather than report the
        // member absent.
        let archive = tar_gz_of(&[("GeoLite2-City.mmdb", EntryType::Directory, &[][..])]);

        let (dir, dest, result) = extract(&archive, "GeoLite2-City.mmdb");
        let err = result.unwrap_err();

        assert!(
            matches!(err, GeoIpDownloadError::ArchiveMemberMissing { member } if member == "GeoLite2-City.mmdb"),
            "{err:?}"
        );
        assert!(!dest.exists());
        assert!(!with_extension(&dest, STAGE_EXT).exists());
        // The part file is the caller's to clean up, so only it is left.
        assert_eq!(
            fs::read_dir(dir.path()).unwrap().count(),
            1,
            "nothing was staged"
        );
    }

    #[test]
    fn materialise_tar_gz_reaches_a_member_behind_unrelated_entries() {
        // The published archives lead with a directory entry, a licence and a
        // readme, so the scan has to walk past them rather than stop at the
        // first thing it reads.
        let payload = mmdb_body(b"city database bytes");
        let archive = tar_gz_of(&[
            ("GeoLite2-City_20241231/", EntryType::Directory, &[][..]),
            (
                "GeoLite2-City_20241231/COPYRIGHT.txt",
                EntryType::Regular,
                b"(c) MaxMind",
            ),
            (
                "GeoLite2-City_20241231/LICENSE.txt",
                EntryType::Regular,
                b"terms",
            ),
            (
                "GeoLite2-City_20241231/GeoLite2-City-Blocks-IPv4.csv",
                EntryType::Regular,
                b"network,geoname_id\n",
            ),
            (
                "GeoLite2-City_20241231/GeoLite2-City.mmdb",
                EntryType::Regular,
                &payload,
            ),
        ]);

        let (_dir, dest, result) = extract(&archive, "GeoLite2-City.mmdb");

        assert_eq!(usize::try_from(result.unwrap()).unwrap(), payload.len());
        assert_eq!(fs::read(&dest).unwrap(), payload);
    }

    #[test]
    fn materialise_tar_gz_rejects_a_damaged_gzip_trailer() {
        // The member sits ahead of the trailer, so reading only as far as the
        // member would land a body whose CRC or length does not match.
        let payload = mmdb_body(b"city database bytes");
        let intact = tar_gz("GeoLite2-City.mmdb", &payload);

        let mut bad_crc = intact.clone();
        let crc_at = bad_crc.len() - 8;
        bad_crc[crc_at] ^= 0xff;
        let truncated = intact[..intact.len() - 8].to_vec();

        for (name, archive) in [("bad crc", bad_crc), ("missing trailer", truncated)] {
            let (_dir, dest, result) = extract(&archive, "GeoLite2-City.mmdb");

            assert!(result.is_err(), "{name}: the damaged archive was admitted");
            assert!(!dest.exists(), "{name}: nothing may reach the destination");
        }
    }

    #[test]
    fn a_digest_is_lowercase_hex_of_the_whole_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("body");
        // The digest of the empty input is a published constant of SHA-256.
        fs::write(&file, b"").unwrap();

        assert_eq!(
            sha256_of(&file).unwrap(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }
}
