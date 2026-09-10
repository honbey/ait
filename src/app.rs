use std::net::IpAddr;

use axum::{
    Json,
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode},
};

use crate::config::ConfigApp;
use crate::db::Database;
use crate::db::logger::LogManager;
use crate::db::{ApiKeyInfo, Model, Provider};
use crate::dlp::DlpScanner;
use crate::error::{AitError, AppInitError, internal_error, service_unavailable};
use crate::middleware::CACHE_TTL;
use crate::providers::UpstreamProvider;
use chrono::{DateTime, Utc};
use dashmap::DashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

// The provider is shared, not cloned: it carries the upstream API key, and
// every cache hit on the proxy hot path would otherwise copy that credential.
pub(crate) type ModelCacheEntry = ((Model, Arc<Provider>), Instant);
type ProviderCacheEntry = (Arc<dyn UpstreamProvider>, Instant);

/// Cache entries that know when they were written.
///
/// `insert_capped` is generic over the value type, so it cannot reach a
/// timestamp on its own; the caches that go through it expose theirs here.
pub(crate) trait TimestampedEntry {
    fn inserted_at(&self) -> Instant;
}

/// Relayed when `proxy.forward_response_headers` is left empty.
///
/// What the client can act on: the correlation id and the rate-limit counters,
/// plus `retry-after` because upstreams set it on 429s.
const DEFAULT_FORWARDED_HEADERS: &[&str] = &["retry-after", "x-request-id", "x-ratelimit-*"];

/// Never relayed, whatever is configured - not even by `["*"]`.
///
/// These are Ait's to set because Ait builds the response it sends. Three
/// groups:
///
/// - The connection-specific headers an intermediary has to strip (RFC 9110
///   §7.6.1 defines the `Connection` mechanism that designates them) and the
///   body framing: hyper writes these itself, and `transform_response`
///   re-serializes the body, so the upstream's `content-length` describes bytes
///   the client will never receive. Relaying either truncates the response or
///   hangs the client.
/// - `content-type`: the proxy sets it per path (JSON or `text/event-stream`)
///   and an upstream value would override that.
/// - `authorization` and `set-cookie`: the request carried the provider's
///   credential, and a `set-cookie` from upstream would be written against
///   Ait's own origin - the one the console and any SSO cookie in front of it
///   live on.
const NEVER_FORWARDED_HEADERS: &[&str] = &[
    "authorization",
    "connection",
    "content-encoding",
    "content-length",
    "content-type",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "set-cookie",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

/// Upstream response headers relayed to the client.
///
/// An upstream answers a request Ait authenticated with the provider's own key,
/// and nothing it says about itself is owed to the client: `x-envoy-*` and
/// `x-amz-*` leak internal topology and versions, and a response-shaping header
/// such as `x-content-type-options` would change how the client's browser reads
/// what Ait served. So the default is a short list, and
/// `proxy.forward_response_headers` widens it.
///
/// Parsed once at startup: the alternative is a string comparison per header
/// per response, and this is on the completion hot path.
#[derive(Clone, Debug)]
pub struct ForwardedHeaders {
    exact: Vec<String>,
    prefixes: Vec<String>,
}

impl ForwardedHeaders {
    /// Parse the configured list.
    ///
    /// A trailing `*` makes an entry a prefix, so `["*"]` relays every header
    /// except [`NEVER_FORWARDED_HEADERS`]. `[]` is not the same as leaving the
    /// key out: it is an explicit "relay nothing". Anything unmatched stays
    /// Ait's own header.
    pub fn new(configured: &[String]) -> Self {
        let mut exact = Vec::new();
        let mut prefixes = Vec::new();
        for entry in configured {
            let entry = entry.to_ascii_lowercase();
            match entry.strip_suffix('*') {
                // `"*"` leaves an empty prefix, which matches every name.
                Some(prefix) => prefixes.push(prefix.to_string()),
                None => exact.push(entry),
            }
        }
        Self { exact, prefixes }
    }

    pub(crate) fn allows(&self, name: &HeaderName) -> bool {
        // `HeaderName` is normalized to lowercase, so `as_str` can be matched
        // directly.
        let name = name.as_str();
        if NEVER_FORWARDED_HEADERS.contains(&name) {
            return false;
        }
        self.exact.iter().any(|e| e == name) || self.prefixes.iter().any(|p| name.starts_with(p))
    }
}

impl Default for ForwardedHeaders {
    /// What leaving `proxy.forward_response_headers` out of the config yields.
    ///
    /// `ConfigApp` defaults the key to these same values, so both routes agree;
    /// an explicit `[]` is a different thing and goes through [`Self::new`].
    fn default() -> Self {
        Self::new(
            &DEFAULT_FORWARDED_HEADERS
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>(),
        )
    }
}

/// The relayed headers from an upstream response.
pub(crate) fn collect_forwarded_headers(
    forwarded: &ForwardedHeaders,
    headers: &HeaderMap,
) -> Vec<(HeaderName, HeaderValue)> {
    headers
        .iter()
        .filter(|(name, _)| forwarded.allows(name))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

impl TimestampedEntry for Instant {
    fn inserted_at(&self) -> Instant {
        *self
    }
}

impl<T> TimestampedEntry for (T, Instant) {
    fn inserted_at(&self) -> Instant {
        self.1
    }
}

/// The rendered `/v1/models` payload, reused until a provider or model changes.
///
/// That endpoint is the only one on the proxy path that reads SQLite on every
/// call, so without this every client poll costs a blocking-pool slot and two
/// queries for an answer that only changes when an admin edits something.
#[derive(Clone)]
pub struct ModelListCache {
    built_at: Instant,
    data: Arc<Vec<serde_json::Value>>,
}

/// Share of a full cache dropped in one eviction pass.
///
/// Shedding a batch amortises the eviction over this many insertions instead
/// of paying for it on every single one.
const EVICTION_BATCH_DIVISOR: usize = 16;

/// Upper bound on how many entries one eviction pass looks at.
///
/// Keeps the cost off the caller's thread; see [`evict_oldest`]. Larger than
/// any cache that holds useful entries, so in practice the sample is the
/// whole map.
const EVICTION_SAMPLE: usize = 64;

/// Insert into a cache, evicting the oldest entries once the cap is reached.
///
/// Dropping the new entry instead would stop caching altogether: hot entries
/// slide their timestamp on every hit (see `resolve_model_and_provider`), so
/// they never age out during cleanup and the cache stays pinned at the cap
/// forever.
///
/// `DashMap::len` is approximate under concurrency, so a cache stays bounded
/// within a small multiple of `cache_max_entries`.
///
/// Shared by the api key cache, the model cache and the negative model cache
/// (keys come from request bodies and are therefore attacker-controlled), the
/// provider cache and the pinned SSRF client cache, so all five enforce the
/// cap.
pub(crate) fn insert_capped<V: TimestampedEntry>(
    map: &DashMap<String, V>,
    key: &str,
    entry: V,
    max_entries: usize,
) {
    if max_entries == 0 {
        return;
    }
    // Refreshing an existing key must not count against the cap.
    if map.contains_key(key) {
        map.insert(key.to_string(), entry);
        return;
    }
    if map.len() >= max_entries {
        // Leave one entry behind - emptying the map would throw away the
        // cache a caller is trying to populate - unless the cap is one, where
        // the incoming entry has to replace the only one there and keeping
        // one back is what would break the cap.
        let keep = usize::from(max_entries > 1);
        evict_oldest(map, (max_entries / EVICTION_BATCH_DIVISOR).max(1), keep);
    }
    map.insert(key.to_string(), entry);
}

/// Drop the `count` oldest entries of `map`.
///
/// `select_nth_unstable` partitions in linear time rather than sorting the
/// whole map. The key list is collected and the iterator dropped before any
/// `remove`: `DashMap`'s shard locks are not reentrant, so removing while an
/// iterator guard is alive would deadlock.
/// `keep` is how many entries must survive the pass: one for any cap worth
/// having, and zero when the cap is one (see [`insert_capped`]).
fn evict_oldest<V: TimestampedEntry>(map: &DashMap<String, V>, count: usize, keep: usize) {
    // A bounded sample rather than the whole map: this runs synchronously on
    // whichever thread called `insert_capped`, and on the proxy hot path that
    // is a tokio worker, not the blocking pool. Walking every entry would put
    // an O(n) scan there, growing with the very cap that is meant to bound
    // the cache.
    //
    // Which entries land in the sample follows DashMap's iteration order, so
    // this sheds old-ish entries rather than the oldest. Eviction is a
    // heuristic either way, and below `EVICTION_SAMPLE` entries the sample is
    // the whole map and the choice is exact.
    let mut sample: Vec<(Instant, String)> = map
        .iter()
        .take(EVICTION_SAMPLE)
        .map(|e| (e.value().inserted_at(), e.key().clone()))
        .collect();
    if sample.is_empty() {
        return;
    }
    let count = count.min(sample.len().saturating_sub(keep));
    if count == 0 {
        return;
    }
    // `select_nth_unstable` partitions in linear time rather than sorting.
    // The key list is collected and the iterator dropped before any `remove`:
    // `DashMap`'s shard locks are not reentrant, so removing while an
    // iterator guard is alive would deadlock.
    sample.select_nth_unstable(count - 1);
    sample.truncate(count);
    for (_, key) in sample {
        map.remove(&key);
    }
}

/// Negative-cache entries (unknown models and invalid API keys) expire fast
/// and never slide, so spraying bogus names or tokens cannot grow the caches
/// that hold useful entries.
pub(crate) const NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(30);

/// Share of the blocking pool that each of the two proxy gates may occupy.
///
/// The pool is shared: the auth gate, the model gate, the admin gate, and
/// whatever is left for `tokio::fs` reads of the static bundle and for
/// `lookup_host`'s DNS resolution. A gate wider than its share buys no
/// concurrency - the excess waits in `spawn_blocking`'s queue, and
/// `run_blocking` starts its 30s deadline when a call joins that queue, so
/// extra width turns queueing into 500s rather than into backpressure.
const PROXY_GATE_POOL_DIVISOR: usize = 4;

/// How far a gate may exceed the connections that serve it.
///
/// Some queueing absorbs a burst. Past this, the extra callers are only
/// parking a blocking thread on a `Mutex<Connection>` - which is the thing
/// sizing the pool was meant to avoid - so widening further costs a thread
/// and buys nothing.
const GATE_CONNECTION_SLACK: usize = 2;

/// The admin gate is half a proxy gate.
///
/// It serves a person at a console, where a little queueing is invisible,
/// while the proxy path is on the critical path for every completion.
const ADMIN_GATE_DIVISOR: usize = 2;

/// Connections a DB call can end up waiting on: the reader pool plus the
/// single writer.
///
/// Named because both `AppState::new` and the test state derive gate widths
/// from it, and a `Database` with more than one writer would have to change
/// both.
pub(crate) fn sqlite_conns(config: &ConfigApp) -> usize {
    config.database.reader_pool_size + 1
}

/// Widths of the admin and proxy gates, as `(proxy, admin)`.
///
/// Derived rather than fixed: both inputs are what actually bounds a DB call -
/// the blocking thread that carries it and the SQLite connection it waits on -
/// so the gates follow a deployment that changes either.
pub(crate) fn gate_widths(blocking_pool: usize, sqlite_conns: usize) -> (usize, usize) {
    let proxy = (blocking_pool / PROXY_GATE_POOL_DIVISOR)
        .min(sqlite_conns.saturating_mul(GATE_CONNECTION_SLACK))
        .max(1);
    let admin = (proxy / ADMIN_GATE_DIVISOR).max(1);
    (proxy, admin)
}

/// How long a caller waits for a gate before being told to retry.
///
/// A permit is only ever held across a `run_blocking` call, which its own 30s
/// deadline bounds. Waiting longer than this therefore means the gate is
/// saturated, and a caller that waited 30s for a slot only to spend another
/// 30s inside it is worse off than one told to retry now.
pub(crate) const GATE_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(5);

/// Take a gate permit, giving up rather than queueing indefinitely.
pub(crate) async fn acquire_gate(
    gate: &Arc<tokio::sync::Semaphore>,
) -> Result<tokio::sync::OwnedSemaphorePermit, (StatusCode, Json<AitError>)> {
    match tokio::time::timeout(GATE_ACQUIRE_TIMEOUT, gate.clone().acquire_owned()).await {
        Ok(Ok(permit)) => Ok(permit),
        // A closed semaphore is a bug, not load: the gates live in AppState
        // and are never closed.
        Ok(Err(_)) => Err(internal_error("gate closed")),
        Err(_) => Err(service_unavailable("server busy, retry shortly")),
    }
}

#[derive(Clone)]
pub struct AppState {
    /// `Arc` because the axum `State` extractor clones `AppState` on every
    /// request — and the proxy path clones it up to four times (two
    /// middlewares, the handler, and `proxy_non_streamed`). `ConfigApp` carries
    /// four `Vec`s, a `HashMap` and a dozen `String`s that would otherwise be
    /// reallocated in full on each of those clones.
    pub config: Arc<ConfigApp>,
    pub db: Arc<Database>,
    pub http_client: reqwest::Client,
    pub log_manager: LogManager,
    pub start_time: DateTime<Utc>,
    pub shutdown_token: CancellationToken,
    pub api_key_cache: Arc<DashMap<String, (ApiKeyInfo, Instant)>>,
    /// Hashes of tokens known to be invalid. Attacker-controlled, so it gets
    /// its own bounded map: sharing `api_key_cache` let a flood of distinct
    /// bogus tokens fill the entry cap, after which neither negatives nor
    /// legitimate keys were cached and every request fell through to the
    /// single SQLite connection.
    pub negative_key_cache: Arc<DashMap<String, Instant>>,
    /// Bounds concurrent uncached key lookups; see [`gate_widths`].
    pub auth_lookup_permits: Arc<tokio::sync::Semaphore>,
    pub model_cache: Arc<DashMap<String, ModelCacheEntry>>,
    /// Model names known to be unresolvable. Attacker-controlled and kept
    /// separate for the same reason as `negative_key_cache`: sharing
    /// `model_cache` let a flood of bogus model names fill the entry cap, after
    /// which valid models were no longer cached either and every proxy request
    /// fell through to a `spawn_blocking` DB lookup.
    pub negative_model_cache: Arc<DashMap<String, Instant>>,
    /// Bounds concurrent uncached model lookups; see [`gate_widths`].
    pub model_lookup_permits: Arc<tokio::sync::Semaphore>,
    /// Separate gate for `/v1/models`, which reads SQLite on every request and
    /// has no negative cache to fall back on. Same width as
    /// `model_lookup_permits`, but a distinct one: sharing let a burst of list
    /// calls consume the gate that per-completion model resolution needs.
    pub model_list_permits: Arc<tokio::sync::Semaphore>,
    /// Bounds concurrent admin DB calls; see [`gate_widths`].
    pub admin_db_permits: Arc<tokio::sync::Semaphore>,
    pub provider_cache: Arc<DashMap<String, ProviderCacheEntry>>,
    /// Rendered `/v1/models` response; see [`ModelListCache`]. Guarded by a
    /// plain `Mutex` because the critical section is a clone or an assignment
    /// — it never waits on IO, so it cannot stall a worker thread.
    pub model_list_cache: Arc<std::sync::Mutex<Option<ModelListCache>>>,
    /// Cached /health database probe as (taken_at, db_ok). A plain Mutex is
    /// enough: the critical section reads or writes two words and never waits
    /// on IO.
    pub health_probe: Arc<std::sync::Mutex<Option<(Instant, bool)>>>,
    /// Serializes the probe behind [`Self::health_probe`], and bounds how long
    /// a caller waits to be the one that runs it.
    ///
    /// Not the same lock: that one guards two words, this one is held across a
    /// database round trip, so it has to be async. Waiting is bounded by
    /// `HEALTH_PROBE_WAIT` - see `db_is_reachable`.
    ///
    /// It bounds waiting, nothing else: it is released when `run_blocking`
    /// gives up, and that stops the caller waiting, not the task. What outlives
    /// it is tracked by [`Self::health_probe_inflight`].
    pub health_probe_lock: Arc<tokio::sync::Mutex<()>>,
    /// Whether a probe is still running on its blocking thread.
    ///
    /// Distinct from holding [`Self::health_probe_lock`] because that is
    /// released when `run_blocking`'s deadline expires while the task keeps
    /// running, and a hung read of the database file is not bounded by
    /// `busy_timeout` - that thread does not come back. Nor is the thread the
    /// expensive part: `count_providers` holds a reader's `Mutex<Connection>`
    /// for the duration, so a probe that never returns takes that reader out
    /// of the pool permanently, and `reader_pool_size` defaults to four.
    /// Cleared by the task itself, on its way out.
    pub health_probe_inflight: Arc<AtomicBool>,
    /// Whether the stranding behind [`Self::health_probe_inflight`] has been
    /// reported in the log yet.
    ///
    /// Separate from that flag because they answer different questions: this
    /// one exists purely to keep a permanently degraded `/health` from being
    /// silent. Set when the stranded probe first turns a caller away, cleared
    /// alongside the other when the task finally returns - so one stranding is
    /// reported once, and the next one is reported again. Never cleared while
    /// the thread is still gone.
    pub health_probe_stranded: Arc<AtomicBool>,
    pub ssrf_dns_cache: Arc<DashMap<String, (Vec<IpAddr>, Instant)>>,
    /// Per `host:port` clients whose DNS is pinned to SSRF-verified IPs
    /// (see `ssrf::pinned_client`). Bounded by the configured provider hosts.
    pub pinned_clients: Arc<DashMap<String, (reqwest::Client, Instant)>>,
    /// Bumped every time an API key row changes. An auth lookup that began
    /// before the bump read a row that may no longer be current, so it must
    /// not cache what it found - see `auth_middleware`.
    pub key_revision: Arc<AtomicU64>,
    /// `Arc` for the same reason as `config`: `DlpScanner` owns an
    /// `AhoCorasick` automaton whose deep copy per request would dwarf every
    /// other field combined.
    pub dlp: Arc<DlpScanner>,
    /// Which upstream response headers reach the client; see
    /// [`ForwardedHeaders`].
    ///
    /// `Arc` for the same reason as `config`: `AppState` is cloned up to four
    /// times per proxy request, and this owns two `Vec`s.
    pub forwarded_headers: Arc<ForwardedHeaders>,
}

impl AppState {
    /// The cached `/v1/models` payload, when one was built recently enough.
    pub fn cached_model_list(&self) -> Option<Arc<Vec<serde_json::Value>>> {
        let guard = self
            .model_list_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard
            .as_ref()
            .filter(|c| c.built_at.elapsed() < CACHE_TTL)
            .map(|c| c.data.clone())
    }

    pub fn cache_model_list(&self, data: Arc<Vec<serde_json::Value>>) {
        if let Ok(mut guard) = self.model_list_cache.lock() {
            *guard = Some(ModelListCache {
                built_at: Instant::now(),
                data,
            });
        }
    }

    /// Drop the cached `/v1/models` payload.
    ///
    /// Every handler that creates, updates or deletes a provider or a model
    /// calls this: the list is derived from both tables, so any of those edits
    /// can change what the endpoint has to return.
    pub fn invalidate_model_list(&self) {
        if let Ok(mut guard) = self.model_list_cache.lock() {
            *guard = None;
        }
    }

    /// Build the state.
    ///
    /// `blocking_pool` is the size the runtime was built with: every gate is
    /// capped at its share of that pool, so the gates and the pool cannot
    /// disagree about how much concurrency exists. See [`GATE_POOL_DIVISOR`].
    pub fn new(config: ConfigApp, blocking_pool: usize) -> Result<Self, AppInitError> {
        if !config.auth.enabled {
            tracing::warn!(
                "Authentication is disabled — proxy requests will have full access. \
                 Set [auth].enabled = true in config to enable authentication."
            );
        }
        tracing::info!(
            "Admin API (/api/*) is not authenticated by Ait — \
             deploy a reverse proxy (e.g. nginx + Authelia) to protect it."
        );

        // `*` is scoped to /v1 only (see `admin_cors_layer` in main): /api and
        // /health deny every cross-origin request instead, so a console served
        // from a different origin stops working with no server-side symptom.
        if config
            .security
            .cors_allowed_origins
            .iter()
            .any(|o| o == "*")
        {
            tracing::warn!(
                "cors_allowed_origins contains '*': /api and /health will deny all \
                 cross-origin requests. List the console origin explicitly instead."
            );
        }

        // The cleanup cutoff is `now - retention_days`, so 0 expires every row
        // and the next pass empties the log table. Left valid rather than
        // rejected - wiping the logs is a legitimate setting - but a config
        // that loses all history is far more likely to be a typo.
        if config.log.retention_days == 0 {
            tracing::warn!(
                "log.retention_days is 0: every cleanup pass deletes the whole log \
                 table. Set a positive value unless that is intended."
            );
        }

        // Created up front so every background task can subscribe to it; the
        // same instance ends up in AppState at the end.
        let shutdown_token = CancellationToken::new();

        // What every DB call ultimately waits on. Passed to `gate_widths` so a
        // deployment that widens either this or the pool widens its gates.
        let (proxy_gate, admin_gate) = gate_widths(blocking_pool, sqlite_conns(&config));

        let db = Arc::new(
            Database::new(&config.database.path, config.database.reader_pool_size)
                .map_err(AppInitError::Database)?,
        );

        let http_client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(std::time::Duration::from_secs(
                config.proxy.connect_timeout_secs,
            ))
            .tcp_keepalive(Some(std::time::Duration::from_secs(60)))
            .build()
            .map_err(AppInitError::HttpClient)?;

        // All fallible initialisation must complete before the first
        // `tokio::spawn` — if anything above returns `Err`, the caller
        // will exit immediately without orphaned background tasks.
        let log_manager = LogManager::new(&config.log).map_err(AppInitError::LogManager)?;

        let api_key_cache: Arc<DashMap<String, (ApiKeyInfo, Instant)>> = Arc::new(DashMap::new());
        let negative_key_cache: Arc<DashMap<String, Instant>> = Arc::new(DashMap::new());
        let model_cache: Arc<DashMap<String, ModelCacheEntry>> = Arc::new(DashMap::new());
        let negative_model_cache: Arc<DashMap<String, Instant>> = Arc::new(DashMap::new());
        let provider_cache: Arc<DashMap<String, ProviderCacheEntry>> = Arc::new(DashMap::new());
        let ssrf_dns_cache: Arc<DashMap<String, (Vec<IpAddr>, Instant)>> = Arc::new(DashMap::new());
        let pinned_clients: Arc<DashMap<String, (reqwest::Client, Instant)>> =
            Arc::new(DashMap::new());
        let model_list_cache = Arc::new(std::sync::Mutex::new(None));
        let health_probe = Arc::new(std::sync::Mutex::new(None));
        let health_probe_lock = Arc::new(tokio::sync::Mutex::new(()));
        let health_probe_inflight = Arc::new(AtomicBool::new(false));
        let health_probe_stranded = Arc::new(AtomicBool::new(false));
        let dlp = DlpScanner::new(&config.security.dlp).map_err(AppInitError::Dlp)?;
        let forwarded_headers = Arc::new(ForwardedHeaders::new(
            &config.proxy.forward_response_headers,
        ));
        spawn_caches_cleanup(
            CacheSet {
                api_key: api_key_cache.clone(),
                negative_key: negative_key_cache.clone(),
                model: model_cache.clone(),
                negative_model: negative_model_cache.clone(),
                provider: provider_cache.clone(),
                ssrf_dns: ssrf_dns_cache.clone(),
                pinned_clients: pinned_clients.clone(),
            },
            shutdown_token.clone(),
            config.server.cache_cleanup_interval_secs,
            config.server.cache_max_entries as usize,
        );

        Ok(Self {
            config: Arc::new(config),
            db,
            http_client,
            log_manager,
            start_time: Utc::now(),
            shutdown_token,
            api_key_cache,
            negative_key_cache,
            auth_lookup_permits: Arc::new(tokio::sync::Semaphore::new(proxy_gate)),
            model_lookup_permits: Arc::new(tokio::sync::Semaphore::new(proxy_gate)),
            model_list_permits: Arc::new(tokio::sync::Semaphore::new(proxy_gate)),
            admin_db_permits: Arc::new(tokio::sync::Semaphore::new(admin_gate)),
            model_cache,
            negative_model_cache,
            provider_cache,
            model_list_cache,
            health_probe,
            health_probe_lock,
            health_probe_inflight,
            health_probe_stranded,
            ssrf_dns_cache,
            pinned_clients,
            key_revision: Arc::new(AtomicU64::new(0)),
            dlp: Arc::new(dlp),
            forwarded_headers,
        })
    }
}

/// Evict expired in-memory cache entries at a configurable interval.
/// Applies a shorter TTL when a cache exceeds 90% of max_entries.
/// Covers api_key, model, provider, and SSRF DNS caches in one task.
/// Note: `max_entries` is only a soft threshold here; the model cache also
/// enforces it as a hard cap at insertion time (see insert_model_cache).
/// Every bounded in-memory cache, in one place so the cleanup task does not
/// carry eleven positional arguments.
struct CacheSet {
    api_key: Arc<DashMap<String, (ApiKeyInfo, Instant)>>,
    negative_key: Arc<DashMap<String, Instant>>,
    model: Arc<DashMap<String, ModelCacheEntry>>,
    negative_model: Arc<DashMap<String, Instant>>,
    provider: Arc<DashMap<String, ProviderCacheEntry>>,
    ssrf_dns: Arc<DashMap<String, (Vec<IpAddr>, Instant)>>,
    pinned_clients: Arc<DashMap<String, (reqwest::Client, Instant)>>,
}

fn spawn_caches_cleanup(
    caches: CacheSet,
    shutdown: CancellationToken,
    interval_secs: u64,
    max_entries: usize,
) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(interval_secs));
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = interval.tick() => {
                    let swept = CacheSet {
                        api_key: caches.api_key.clone(),
                        negative_key: caches.negative_key.clone(),
                        model: caches.model.clone(),
                        negative_model: caches.negative_model.clone(),
                        provider: caches.provider.clone(),
                        ssrf_dns: caches.ssrf_dns.clone(),
                        pinned_clients: caches.pinned_clients.clone(),
                    };
                    // Every sweep runs on the blocking pool, the retaining ones
                    // included: `retain` drops what it removes, and dropping a
                    // pinned SSRF client closes its connection pool. Doing that
                    // on a tokio worker would stall in-flight proxy streams.
                    if let Err(e) = crate::run_blocking(move || {
                        cleanup_caches(
                            &swept.api_key,
                            &swept.model,
                            &swept.provider,
                            &swept.ssrf_dns,
                            max_entries,
                        );
                        // Negative key entries are bounded and short-lived; the
                        // short TTL is what keeps a token flood from pinning
                        // hashes long after the token stops being offered.
                        swept
                            .negative_key
                            .retain(|_, v| v.elapsed() < NEGATIVE_CACHE_TTL);
                        // Same for unknown model names: the short TTL bounds
                        // how long a spray of bogus names occupies a slot.
                        swept
                            .negative_model
                            .retain(|_, v| v.elapsed() < NEGATIVE_CACHE_TTL);
                        // Drop pinned SSRF clients past TTL so deleted providers
                        // and changed DNS release their pooled connections.
                        swept
                            .pinned_clients
                            .retain(|_, v| v.1.elapsed() < CACHE_TTL);
                    }).await {
                        tracing::warn!("Cache cleanup error: {e}");
                    }
                }
            }
        }
    });
}

/// Evict expired in-memory cache entries. Extracted from the cleanup task so
/// tests can exercise the retain patterns without a running background task.
/// Note: `max_entries` is only a soft threshold here; every cache also
/// enforces it as a hard cap at insertion time (see `insert_capped`).
pub(crate) fn cleanup_caches(
    api_key_cache: &DashMap<String, (ApiKeyInfo, Instant)>,
    model_cache: &DashMap<String, ModelCacheEntry>,
    provider_cache: &DashMap<String, ProviderCacheEntry>,
    ssrf_dns_cache: &DashMap<String, (Vec<IpAddr>, Instant)>,
    max_entries: usize,
) {
    let threshold = max_entries.saturating_mul(9) / 10;
    let aggressive = |len: usize| {
        if len > threshold {
            CACHE_TTL / 2
        } else {
            CACHE_TTL
        }
    };
    let ttl = aggressive(api_key_cache.len());
    // Only valid keys live here now; invalid ones are tracked by
    // `negative_key_cache` and reaped above on the short negative TTL.
    api_key_cache.retain(|_, v| v.1.elapsed() < ttl);
    let ttl = aggressive(model_cache.len());
    // compute before retain: calling len() inside the retain
    // closure would take a read lock while holding the write
    // lock and deadlock (parking_lot is not reentrant)
    model_cache.retain(|_, v| v.1.elapsed() < ttl);
    let ttl = aggressive(provider_cache.len());
    provider_cache.retain(|_, v| v.1.elapsed() < ttl);
    let ttl = aggressive(ssrf_dns_cache.len());
    ssrf_dns_cache.retain(|_, v| v.1.elapsed() < ttl);
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── DashMap deadlock prevention tests ──
    //
    // parking_lot RwLock is not reentrant: holding a Ref/RefMut and calling
    // insert/retain/remove on the same map deadlocks, including sneaky cases
    // where match scrutinee temporaries keep the guard alive. These tests
    // exercise the production access patterns and detect regressions via
    // assert_no_deadlock (separate thread + recv_timeout).

    use crate::test_utils::{assert_no_deadlock, create_test_model, create_test_provider};

    struct MockProvider {
        core: crate::providers::ProviderCore,
    }

    impl UpstreamProvider for MockProvider {
        fn core(&self) -> &crate::providers::ProviderCore {
            &self.core
        }
    }

    fn mock_provider() -> Arc<MockProvider> {
        Arc::new(MockProvider {
            core: crate::test_utils::test_provider_core(),
        })
    }

    fn test_api_key_info() -> ApiKeyInfo {
        ApiKeyInfo {
            id: "key-1".to_string(),
            name: "test-key".to_string(),
            enabled: true,
            expires_at: None,
            created_at: chrono::Utc::now(),
        }
    }

    fn new_api_key_cache() -> Arc<DashMap<String, (ApiKeyInfo, Instant)>> {
        Arc::new(DashMap::new())
    }

    fn new_model_cache() -> Arc<DashMap<String, ModelCacheEntry>> {
        Arc::new(DashMap::new())
    }

    fn new_provider_cache() -> Arc<DashMap<String, ProviderCacheEntry>> {
        Arc::new(DashMap::new())
    }

    fn new_ssrf_cache() -> Arc<DashMap<String, (Vec<IpAddr>, Instant)>> {
        Arc::new(DashMap::new())
    }

    fn stale() -> Instant {
        Instant::now() - Duration::from_secs(3600)
    }

    fn fresh() -> Instant {
        Instant::now()
    }

    fn test_entry() -> (Model, Arc<Provider>) {
        (
            create_test_model("m", "p"),
            Arc::new(create_test_provider(
                "p",
                crate::db::ProviderType::OpenAICompat,
                "http://127.0.0.1:8080",
            )),
        )
    }

    #[test]
    fn handler_cache_patterns_insert_remove_retain() {
        // Mirrors handlers/providers.rs update/delete: provider_cache.remove
        // and model_cache.retain on a populated map.
        let model_cache = new_model_cache();
        let provider_cache = new_provider_cache();
        let ssrf_cache = new_ssrf_cache();
        let provider = create_test_provider(
            "p1",
            crate::db::ProviderType::OpenAICompat,
            "http://127.0.0.1:8080",
        );
        let model = create_test_model("m1", "p1");
        model_cache.insert("m1".to_string(), ((model, Arc::new(provider)), fresh()));
        provider_cache.insert("p1".to_string(), (mock_provider(), fresh()));
        ssrf_cache.insert(
            "host1".to_string(),
            (vec!["1.2.3.4".parse().unwrap()], fresh()),
        );

        assert_no_deadlock(Duration::from_secs(5), {
            let model_cache = model_cache.clone();
            let provider_cache = provider_cache.clone();
            let ssrf_cache = ssrf_cache.clone();
            move || {
                provider_cache.remove("p1");
                model_cache.retain(|_, v| v.0.1.id != "p1");
                ssrf_cache.retain(|_, v| v.1.elapsed() < Duration::from_secs(300));
            }
        });

        assert!(model_cache.is_empty());
        assert!(provider_cache.is_empty());
        assert!(!ssrf_cache.is_empty());
    }

    #[test]
    fn gate_widths_follow_the_tighter_of_pool_and_connections() {
        // Default deployment: pool 64, four readers plus the writer. The
        // connection bound (10) is tighter than the pool share (16).
        assert_eq!(gate_widths(64, 5), (10, 5));
        // A wider reader pool lifts that bound until the pool share takes
        // over - so raising `reader_pool_size` really does widen the gates.
        assert_eq!(gate_widths(64, 33), (16, 8));
        // Degenerate inputs still admit one caller.
        assert_eq!(gate_widths(0, 0), (1, 1));
    }

    #[tokio::test]
    async fn saturated_gate_returns_503_instead_of_hanging() {
        // The one externally visible behaviour: a saturated gate used to queue
        // until run_blocking's 30s deadline fired, which reads as a hung
        // request rather than a retryable one.
        let gate = Arc::new(tokio::sync::Semaphore::new(1));
        let held = gate.clone().acquire_owned().await.unwrap();

        let start = Instant::now();
        let err = acquire_gate(&gate).await.unwrap_err();
        assert_eq!(err.0, StatusCode::SERVICE_UNAVAILABLE);
        assert!(start.elapsed() < GATE_ACQUIRE_TIMEOUT + Duration::from_secs(1));

        drop(held);
    }

    #[test]
    fn forwarded_headers_default_is_the_built_in_set() {
        // What leaving the config key out yields - `ConfigApp` defaults it to
        // the same three names, so both routes agree.
        let forwarded = ForwardedHeaders::default();
        let mut headers = HeaderMap::new();
        headers.insert("x-request-id", "abc".parse().unwrap());
        headers.insert("x-ratelimit-remaining-tokens", "9".parse().unwrap());
        headers.insert("retry-after", "60".parse().unwrap());
        headers.insert("content-type", "application/json".parse().unwrap());
        headers.insert("x-envoy-upstream", "internal".parse().unwrap());

        let names = forwarded_names(&forwarded, &headers);
        assert_eq!(
            names,
            vec![
                "retry-after",
                "x-ratelimit-remaining-tokens",
                "x-request-id"
            ]
        );
    }

    #[test]
    fn forwarded_headers_wildcard_relays_everything_but_the_never_list() {
        // `["*"]` is the pass-through setting: the upstream's response reaches
        // the client as it was sent, vendor and credential headers included.
        // Only the headers Ait has to set itself are withheld.
        let forwarded = ForwardedHeaders::new(&["*".to_string()]);
        let mut headers = HeaderMap::new();
        headers.insert("x-envoy-upstream", "internal".parse().unwrap());
        headers.insert("x-api-key", "sk-upstream".parse().unwrap());
        headers.insert("x-amz-request-id", "abc".parse().unwrap());
        // Withheld: framing, the content type, and the two that would be
        // written against Ait's own origin or carry its provider's credential.
        headers.insert("content-length", "42".parse().unwrap());
        headers.insert("transfer-encoding", "chunked".parse().unwrap());
        headers.insert("connection", "keep-alive".parse().unwrap());
        headers.insert("content-type", "text/plain".parse().unwrap());
        headers.insert("set-cookie", "session=x".parse().unwrap());
        headers.insert("authorization", "Bearer sk-upstream".parse().unwrap());

        assert_eq!(
            forwarded_names(&forwarded, &headers),
            vec!["x-amz-request-id", "x-api-key", "x-envoy-upstream"]
        );
    }

    #[test]
    fn forwarded_headers_refuse_the_never_list_even_when_named() {
        // Reachable only by configuring them on purpose. These are withheld
        // because relaying them breaks the response, not because they leak
        // anything - `x-api-key` next to them is relayed without complaint.
        let forwarded = ForwardedHeaders::new(
            &[
                "content-length",
                "content-type",
                "set-cookie",
                "authorization",
                "x-request-id",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>(),
        );
        let mut headers = HeaderMap::new();
        headers.insert("content-length", "42".parse().unwrap());
        headers.insert("content-type", "text/plain".parse().unwrap());
        headers.insert("set-cookie", "session=x".parse().unwrap());
        headers.insert("authorization", "Bearer sk-upstream".parse().unwrap());
        headers.insert("x-request-id", "abc".parse().unwrap());

        assert_eq!(forwarded_names(&forwarded, &headers), vec!["x-request-id"]);
    }

    #[test]
    fn forwarded_headers_explicit_empty_list_relays_nothing() {
        // `[]` is a decision, not the same as leaving the config key out: the
        // key defaults to the three built-ins, an explicit empty list to none.
        let forwarded = ForwardedHeaders::new(&[]);
        let mut headers = HeaderMap::new();
        headers.insert("x-request-id", "abc".parse().unwrap());
        headers.insert("retry-after", "60".parse().unwrap());
        assert!(forwarded_names(&forwarded, &headers).is_empty());
    }

    #[test]
    fn forwarded_headers_prefix_matches_every_variant() {
        let forwarded = ForwardedHeaders::new(&["x-ratelimit-*".to_string()]);
        let mut headers = HeaderMap::new();
        headers.insert("x-ratelimit-remaining-tokens", "9".parse().unwrap());
        headers.insert("x-ratelimit-reset-requests", "1s".parse().unwrap());
        headers.insert("x-request-id", "abc".parse().unwrap());

        let names = forwarded_names(&forwarded, &headers);
        assert_eq!(
            names,
            vec!["x-ratelimit-remaining-tokens", "x-ratelimit-reset-requests"]
        );
    }

    #[test]
    fn forwarded_headers_entries_are_case_insensitive() {
        // Header names are normalized to lowercase before comparison, so a
        // configured entry must not have to be.
        let forwarded = ForwardedHeaders::new(&["X-Request-ID".to_string()]);
        let mut headers = HeaderMap::new();
        headers.insert("x-request-id", "abc".parse().unwrap());
        assert_eq!(forwarded_names(&forwarded, &headers), vec!["x-request-id"]);
    }

    /// Sorted names of `headers` that [`ForwardedHeaders`] would relay.
    fn forwarded_names(forwarded: &ForwardedHeaders, headers: &HeaderMap) -> Vec<String> {
        let mut names: Vec<String> = collect_forwarded_headers(forwarded, headers)
            .iter()
            .map(|(n, _)| n.as_str().to_string())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn insert_capped_holds_a_cap_of_one() {
        // With nowhere to keep an entry, the incoming one has to replace the
        // only one there - otherwise the map settles at two and the cap means
        // nothing.
        let map: DashMap<String, Instant> = DashMap::new();
        let start = Instant::now();
        for i in 0..4 {
            insert_capped(
                &map,
                &format!("m{i}"),
                start + Duration::from_secs(i as u64),
                1,
            );
        }
        assert_eq!(map.len(), 1, "a cap of one leaves nothing to keep");
    }

    #[test]
    fn eviction_holds_the_cap_past_the_sample_size() {
        // The sample bounds the work, not the effect: with a cap above
        // `EVICTION_SAMPLE` an eviction pass only sees part of the map, and
        // the cache must still stay under its cap.
        let map: DashMap<String, Instant> = DashMap::new();
        let start = Instant::now();
        for i in 0..512 {
            insert_capped(
                &map,
                &format!("m{i}"),
                start + Duration::from_secs(i as u64),
                128,
            );
        }
        assert!(map.len() <= 128, "cache grew past its cap: {}", map.len());
    }

    #[test]
    fn cleanup_caches_evicts_expired_keeps_fresh() {
        let api_key_cache = new_api_key_cache();
        let model_cache = new_model_cache();
        let provider_cache = new_provider_cache();
        let ssrf_cache = new_ssrf_cache();

        api_key_cache.insert("k-old".to_string(), (test_api_key_info(), stale()));
        api_key_cache.insert("k-new".to_string(), (test_api_key_info(), fresh()));
        model_cache.insert(
            "pos-old".to_string(),
            (
                (
                    create_test_model("m", "p"),
                    Arc::new(create_test_provider(
                        "p",
                        crate::db::ProviderType::OpenAICompat,
                        "http://127.0.0.1:8080",
                    )),
                ),
                stale(),
            ),
        );
        model_cache.insert(
            "pos-new".to_string(),
            (
                (
                    create_test_model("m2", "p"),
                    Arc::new(create_test_provider(
                        "p",
                        crate::db::ProviderType::OpenAICompat,
                        "http://127.0.0.1:8080",
                    )),
                ),
                fresh(),
            ),
        );
        provider_cache.insert("p-old".to_string(), (mock_provider(), stale()));
        provider_cache.insert("p-new".to_string(), (mock_provider(), fresh()));
        ssrf_cache.insert(
            "d-old".to_string(),
            (vec!["1.2.3.4".parse().unwrap()], stale()),
        );
        ssrf_cache.insert(
            "d-new".to_string(),
            (vec!["1.2.3.4".parse().unwrap()], fresh()),
        );

        assert_no_deadlock(Duration::from_secs(5), {
            let api_key_cache = api_key_cache.clone();
            let model_cache = model_cache.clone();
            let provider_cache = provider_cache.clone();
            let ssrf_cache = ssrf_cache.clone();
            move || {
                cleanup_caches(
                    &api_key_cache,
                    &model_cache,
                    &provider_cache,
                    &ssrf_cache,
                    1000,
                );
            }
        });

        assert_eq!(api_key_cache.len(), 1);
        assert!(api_key_cache.contains_key("k-new"));
        assert_eq!(model_cache.len(), 1);
        assert!(model_cache.contains_key("pos-new"));
        assert_eq!(provider_cache.len(), 1);
        assert!(provider_cache.contains_key("p-new"));
        assert_eq!(ssrf_cache.len(), 1);
        assert!(ssrf_cache.contains_key("d-new"));
    }

    #[test]
    fn cleanup_caches_uses_aggressive_ttl_over_threshold() {
        let api_key_cache = new_api_key_cache();
        let model_cache = new_model_cache();
        let provider_cache = new_provider_cache();
        let ssrf_cache = new_ssrf_cache();

        // 200s-old entries survive the normal 300s TTL but not the aggressive
        // 150s TTL triggered when len() > 90% of max_entries.
        let mid_old = Instant::now() - Duration::from_secs(200);

        // Insert 10 entries in api_key_cache so len() > threshold (9),
        // triggering aggressive TTL = CACHE_TTL/2 = 150s for that cache.
        for i in 0..10 {
            api_key_cache.insert(format!("k{i}"), (test_api_key_info(), mid_old));
        }
        // Other caches have only 1 entry each -- normal 300s TTL applies.
        model_cache.insert(
            "m0".to_string(),
            (
                (
                    create_test_model("m", "p"),
                    Arc::new(create_test_provider(
                        "p",
                        crate::db::ProviderType::OpenAICompat,
                        "http://127.0.0.1:8080",
                    )),
                ),
                mid_old,
            ),
        );
        provider_cache.insert("p0".to_string(), (mock_provider(), mid_old));
        ssrf_cache.insert(
            "d0".to_string(),
            (vec!["1.2.3.4".parse().unwrap()], mid_old),
        );

        assert_no_deadlock(Duration::from_secs(5), {
            let api_key_cache = api_key_cache.clone();
            let model_cache = model_cache.clone();
            let provider_cache = provider_cache.clone();
            let ssrf_cache = ssrf_cache.clone();
            move || {
                cleanup_caches(
                    &api_key_cache,
                    &model_cache,
                    &provider_cache,
                    &ssrf_cache,
                    10,
                );
            }
        });

        // api_key_cache: len was 10 > threshold 9 -> aggressive TTL 150s ->
        // all 200s-old entries evicted.
        assert!(api_key_cache.is_empty());
        // model_cache: len=1, normal 300s TTL, 200s < 300s -> survives.
        assert_eq!(model_cache.len(), 1);
        // provider_cache: len=1, normal 300s TTL, 200s < 300s -> survives.
        assert_eq!(provider_cache.len(), 1);
        // ssrf_cache: len=1, normal 300s TTL, 200s < 300s -> survives.
        assert_eq!(ssrf_cache.len(), 1);
    }

    #[test]
    fn cleanup_caches_with_concurrent_writers_no_deadlock() {
        let api_key_cache = new_api_key_cache();
        let model_cache = new_model_cache();
        let provider_cache = new_provider_cache();
        let ssrf_cache = new_ssrf_cache();
        // Seed entries so the cleanup task has something to walk.
        for i in 0..50 {
            api_key_cache.insert(format!("k{i}"), (test_api_key_info(), fresh()));
        }

        let cleanup_api = api_key_cache.clone();
        let cleanup_model = model_cache.clone();
        let cleanup_provider = provider_cache.clone();
        let cleanup_ssrf = ssrf_cache.clone();

        assert_no_deadlock(Duration::from_secs(10), move || {
            let mut handles = Vec::new();
            // One thread running the periodic cleanup (retain on all caches).
            handles.push(std::thread::spawn(move || {
                for _ in 0..100 {
                    cleanup_caches(
                        &cleanup_api,
                        &cleanup_model,
                        &cleanup_provider,
                        &cleanup_ssrf,
                        1000,
                    );
                }
            }));
            // Four writers inserting/removing concurrently with the cleanup.
            for _ in 0..4 {
                let api_key_cache = api_key_cache.clone();
                let model_cache = model_cache.clone();
                let provider_cache = provider_cache.clone();
                let ssrf_cache = ssrf_cache.clone();
                handles.push(std::thread::spawn(move || {
                    for i in 0..200 {
                        let key = format!("w{i}");
                        api_key_cache.insert(key.clone(), (test_api_key_info(), fresh()));
                        model_cache.insert(key.clone(), (test_entry(), fresh()));
                        provider_cache.insert(key.clone(), (mock_provider(), fresh()));
                        ssrf_cache.insert(key.clone(), (vec!["1.2.3.4".parse().unwrap()], fresh()));
                        api_key_cache.remove(&key);
                    }
                }));
            }
            for handle in handles {
                handle.join().unwrap();
            }
        });
    }

    #[test]
    fn concurrent_mixed_operations_no_deadlock() {
        // 4 threads hammering a shared cache with the full mix of operations
        // used across the codebase: get, get_mut (guard dropped), insert,
        // remove, retain.
        let cache: Arc<DashMap<String, (i64, Instant)>> = Arc::new(DashMap::new());
        for i in 0..20 {
            cache.insert(format!("k{i}"), (i, fresh()));
        }

        let mut handles = Vec::new();
        for t in 0..4 {
            let cache = cache.clone();
            handles.push(std::thread::spawn(move || {
                for i in 0..500 {
                    let key = format!("k{}", (i + t) % 24);
                    let _ = cache.get(&key);
                    if let Some(mut entry) = cache.get_mut(&key) {
                        entry.1 = Instant::now();
                    }
                    cache.insert(format!("t{t}-{i}"), (i, fresh()));
                    if i % 3 == 0 {
                        cache.remove(&key);
                    }
                    if i % 7 == 0 {
                        cache.retain(|_, v| v.1.elapsed() < Duration::from_secs(300));
                    }
                }
            }));
        }
        assert_no_deadlock(Duration::from_secs(10), move || {
            for handle in handles {
                handle.join().unwrap();
            }
        });
    }

    #[test]
    fn positive_control_detects_held_guard_deadlock() {
        // Deliberately reproduce the banned pattern (insert while a RefMut is
        // still alive) to prove assert_no_deadlock can detect a deadlock.
        // The stuck thread leaks until process exit; that is the point.
        let cache: Arc<DashMap<String, i64>> = Arc::new(DashMap::new());
        cache.insert("k".to_string(), 0);
        let cache_clone = cache.clone();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            assert_no_deadlock(Duration::from_millis(500), move || {
                let mut entry = cache_clone.get_mut("k").unwrap();
                *entry = 1;
                // Deadlock: insert on the same key while the RefMut guard is
                // alive re-enters the same shard's write lock.
                cache_clone.insert("k".to_string(), 2);
            });
        }));
        assert!(
            result.is_err(),
            "assert_no_deadlock must report the held-guard deadlock"
        );
    }

    /// Collects the formatted log output of a block, so a startup warning can
    /// be asserted rather than only read in a terminal.
    #[derive(Clone, Default)]
    struct CapturedLog(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for CapturedLog {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLog {
        type Writer = Self;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    fn capture_startup_warnings(config: ConfigApp) -> String {
        let sink = CapturedLog::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(sink.clone())
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .without_time()
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            let state = AppState::new(config, 64).unwrap();
            state.shutdown_token.cancel();
        });
        String::from_utf8(sink.0.lock().unwrap().clone()).unwrap()
    }

    /// Returns the `TempDir` too: dropping it removes the DB files the config
    /// points at.
    fn startup_config(retention_days: u64) -> (ConfigApp, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::test_utils::test_config(
            dir.path().join("test.db").to_str().unwrap(),
            dir.path().join("test.duckdb").to_str().unwrap(),
        );
        config.log.retention_days = retention_days;
        (config, dir)
    }

    #[tokio::test]
    async fn zero_retention_days_warns_instead_of_failing() {
        // 0 stays valid - wiping the logs on every pass is a real setting - but
        // it has to be said, because the alternative is discovering it from an
        // empty log table.
        let (config, _dir) = startup_config(0);
        let logs = capture_startup_warnings(config);
        assert!(logs.contains("retention_days"), "{logs}");

        let (config, _dir) = startup_config(30);
        let logs = capture_startup_warnings(config);
        assert!(!logs.contains("retention_days"), "{logs}");
    }

    #[tokio::test]
    async fn app_state_new_initializes_all_fields() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let log_path = dir.path().join("test.duckdb");
        let config =
            crate::test_utils::test_config(db_path.to_str().unwrap(), log_path.to_str().unwrap());
        // 64 is the pool in `main`, 4 readers + 1 writer the connections:
        // the gates are what this asserts.
        let state = AppState::new(config, 64).unwrap();
        assert_eq!(state.auth_lookup_permits.available_permits(), 10);
        assert_eq!(state.model_lookup_permits.available_permits(), 10);
        assert_eq!(state.admin_db_permits.available_permits(), 5);
        assert!(state.config.auth.enabled);
        assert!(state.api_key_cache.is_empty());
        assert!(state.negative_key_cache.is_empty());
        assert!(state.model_cache.is_empty());
        assert!(state.negative_model_cache.is_empty());
        assert!(state.provider_cache.is_empty());
        assert!(state.ssrf_dns_cache.is_empty());
        assert!(state.pinned_clients.is_empty());
        state.shutdown_token.cancel();
    }
}
