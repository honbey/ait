use config::{Config, ConfigError, Environment, File, FileFormat};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::net::IpAddr;

/// A trusted reverse proxy: an exact address or a CIDR block.
///
/// A bare address is not enough in practice: an ingress on another host, or
/// one rescheduled inside a subnet, cannot be listed without a CIDR or a
/// config change on every move.
#[derive(Debug, Clone)]
pub enum TrustedProxy {
    Ip(IpAddr),
    Cidr(IpAddr, u8),
}

/// Only ever needed to enumerate the setting paths a config knows, not to
/// round-trip one, so this writes the same `addr` / `addr/prefix` form
/// [`TrustedProxy::parse`] reads. Kept manual so the derived `Deserialize`
/// side - which is what actually matters - is left untouched.
impl serde::Serialize for TrustedProxy {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            TrustedProxy::Ip(ip) => serializer.serialize_str(&ip.to_string()),
            TrustedProxy::Cidr(ip, len) => serializer.serialize_str(&format!("{ip}/{len}")),
        }
    }
}

impl TrustedProxy {
    /// Parse `addr` or `addr/prefix`.
    ///
    /// Used by [`Config`] deserialization, so an unusable entry fails at
    /// startup instead of silently never matching anything.
    pub(crate) fn parse(entry: &str) -> Result<Self, String> {
        let Some((addr, prefix)) = entry.split_once('/') else {
            return entry
                .parse()
                .map(TrustedProxy::Ip)
                .map_err(|_| format!("'{entry}' is not an IP address or CIDR block"));
        };
        let addr: IpAddr = addr
            .parse()
            .map_err(|_| format!("'{entry}' is not an IP address or CIDR block"))?;
        // The bound follows the entry's own address family, matching
        // `ssrf::ip_in_cidr`; a wider default would over-match.
        let family_max = match addr {
            IpAddr::V4(_) => 32u8,
            IpAddr::V6(_) => 128u8,
        };
        let len: u8 = prefix
            .parse()
            .map_err(|_| format!("'{entry}' has a prefix that is not a number"))?;
        if len > family_max {
            return Err(format!("'{entry}' prefix must be <= {family_max}"));
        }
        Ok(TrustedProxy::Cidr(addr, len))
    }

    /// Whether `ip` comes from this proxy.
    pub fn contains(&self, ip: IpAddr) -> bool {
        let (prefix, len) = match *self {
            TrustedProxy::Ip(addr) => (addr, if addr.is_ipv4() { 32 } else { 128 }),
            TrustedProxy::Cidr(addr, len) => (addr, len),
        };
        // Canonicalize both sides, so an IPv4-mapped peer matches an IPv4
        // entry; a full-length prefix is then an exact match.
        crate::ssrf::ip_in_prefix(&ip, &prefix, len)
    }
}

impl<'de> Deserialize<'de> for TrustedProxy {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let entry = String::deserialize(deserializer)?;
        TrustedProxy::parse(&entry).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct ConfigApp {
    pub server: ServerConfig,
    pub auth: AuthConfig,
    pub database: DatabaseConfig,
    pub log: LogConfig,
    pub proxy: ProxyConfig,
    pub security: SecurityConfig,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct ServerConfig {
    pub host: String,
    pub port: u16,
    pub health_detail: bool,
    /// How long a detailed /health answer reuses its database probe before
    /// probing again. The probe takes a blocking thread, and an orchestrator
    /// polling every few seconds would otherwise keep one busy whenever
    /// SQLite is slow.
    pub health_cache_secs: u64,
    pub cache_cleanup_interval_secs: u64,
    pub cache_max_entries: u64,
    /// How long a client may take to send a complete request head. `0` never
    /// gives up. Without a bound here a single connection that dribbles a few
    /// bytes of headers at a time holds a connection slot forever (Slowloris),
    /// and enough of them make the listener useless. It says nothing about how
    /// long a response may take: streaming and long upstream calls are
    /// unaffected.
    pub header_read_timeout_secs: u64,
    pub graceful_timeout_secs: u64,
    /// Reverse proxies allowed to set `X-Forwarded-For` / `Remote-User`.
    /// Each entry is an IP address or a CIDR block; an unusable entry is
    /// rejected at startup. Empty means no header is trusted.
    pub trusted_proxies: Vec<TrustedProxy>,
    /// Number of trusted reverse proxies in front of Ait. X-Forwarded-For is
    /// read `hops` entries from the right: the nearest trusted proxy appends
    /// the peer it saw, so leftmost entries are client-controlled and can be
    /// freely spoofed. `0` ignores the header entirely.
    pub trusted_proxy_hops: usize,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct AuthConfig {
    pub enabled: bool,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct DatabaseConfig {
    pub path: String,
    /// Read-only connections opened alongside the single writer. WAL lets them
    /// serve reads concurrently with the writer and with each other, so this
    /// caps how many lookups run at once - including the two on the proxy hot
    /// path, model resolution and API key verification. Each connection keeps
    /// its own page cache, a few MB.
    pub reader_pool_size: usize,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct LogConfig {
    pub path: String,
    pub retention_days: u64,
    pub flush_interval_secs: u64,
    pub flush_batch: u64,
    pub channel_cap: u64,
    pub retention_every: u64,
    pub level: String,
    pub axum: String,
    pub tower_http_trace: String,
    pub analytics_timeout_secs: u64,
    /// Deadline for one `/api/data/proxy-log` page, in seconds. The list query
    /// counts and sorts over the filtered table, so it needs a longer leash
    /// than the fixed aggregates covered by `analytics_timeout_secs`.
    pub proxy_log_timeout_secs: u64,
    /// Workers draining the analytics queue. Each owns a DuckDB connection, so
    /// this caps concurrent analytics queries; the queue in front of them is
    /// bounded too, and a request arriving with no room is refused with 503
    /// rather than waiting for a worker to free up.
    pub analytics_workers: usize,
    /// Memory ceiling for the log/analytics database, in MiB. DuckDB otherwise
    /// sizes itself from the memory it can see, which inside a container is the
    /// host rather than the cgroup limit - enough to get the process
    /// OOM-killed part way through a large scan.
    pub duckdb_memory_limit_mb: u64,
    /// DuckDB threads per query.
    pub duckdb_threads: u64,
    /// Wall-clock ceiling for a single DuckDB operation on a log or analytics
    /// worker, in seconds; past it the query is interrupted. `0` disables the
    /// watchdog. Measured costs are tiny (aggregates over 2M rows ~10ms, a
    /// retention DELETE ~90ms), so this only ever fires on a pathological
    /// scan - where it is the difference between a slow request and a worker
    /// that can never be joined at shutdown.
    pub duckdb_query_timeout_secs: u64,
    #[serde(default)]
    pub jsonl: JsonlConfig,
}

#[derive(Debug, Default, Deserialize, Serialize, Clone)]
pub struct JsonlConfig {
    #[serde(default)]
    pub enabled: bool,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct ProxyConfig {
    pub timeout_secs: u64,
    pub stream: bool,
    pub sse_idle_timeout_secs: u64,
    /// Hard cap on the total lifetime of a streaming response. Without it an
    /// upstream that trickles a byte before each idle deadline keeps the
    /// connection open indefinitely.
    pub sse_max_duration_secs: u64,
    pub connect_timeout_secs: u64,
    pub max_response_body_bytes: u64,
    pub max_request_body_bytes: u64,
    /// Divisor for the rough prompt-token estimate used until the upstream
    /// reports usage: tokens ~= request body bytes / divisor. Larger values
    /// estimate fewer tokens. Must be 1-5; 0 would panic on division.
    pub prompt_token_divisor: u64,
    /// Upstream response headers relayed to the client.
    ///
    /// A trailing `*` makes an entry a prefix, so `["x-ratelimit-*"]` covers
    /// every variant a vendor ships and `["*"]` relays all of them. An empty
    /// list falls back to a short default set - see
    /// [`ForwardedHeaders`](crate::app::ForwardedHeaders).
    pub forward_response_headers: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize, Clone, Default)]
pub struct DlpConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub sensitive_values: Vec<String>,
    /// Scan JSON number literals as well, not only string values. Only a
    /// purely numeric rule can ever appear as a number, so this is off by
    /// default: enabling it costs an extra allocation per number leaf.
    #[serde(default)]
    pub scan_numbers: bool,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct SecurityConfig {
    pub ssrf_allowed_cidrs: Vec<String>,
    pub cors_allowed_origins: Vec<String>,
    pub cors_allow_credentials: bool,
    #[serde(default)]
    pub dlp: DlpConfig,
}

/// Upper bound for `log.retention_days`: 100 years. The value is cast to i64
/// in two places (the analytics range bound and the cleanup cutoff), and
/// anything larger would wrap or panic inside `Duration::days`.
const MAX_RETENTION_DAYS: u64 = 36_500;

/// Upper bound for `log.channel_cap`. The log worker allocates the whole
/// bounded channel up front, so an unbounded value is an unbounded startup
/// allocation.
const MAX_CHANNEL_CAP: u64 = 100_000;

/// Upper bound for `log.flush_batch`. The worker pre-sizes its batch buffer to
/// this, and it is also the granularity at which events become durable, so
/// past this point a larger value costs memory without buying throughput.
const MAX_FLUSH_BATCH: u64 = 10_000;

/// Upper bounds that are not `u64::MAX`, named so [`RANGES`] reads as a table.
///
/// `MAX_ANALYTICS_WORKERS` matches the clamp in `Analytics::new`, which keeps
/// the worker count bounded even for a config that bypassed this check.
const MAX_READER_POOL: u64 = 32;
const MAX_ANALYTICS_WORKERS: u64 = 8;
const MAX_PROMPT_DIVISOR: u64 = 5;

/// Numeric bounds enforced at startup, as `(key, accessor, min, max)`.
///
/// Every entry is a value the process cannot run with: a zero that every
/// consumer reads as "do not wait" (`interval(0)` panics, `recv_timeout(0)`
/// spins, a zero HTTP timeout fails each request as it is issued), or a size
/// large enough to be an unbounded allocation.
///
/// `u64::MAX` means no upper bound; [`bounds_message`] leaves it out of the
/// error rather than printing an eighteen-digit number.
///
/// Settings whose zero form is a documented "off" are deliberately absent:
/// `proxy.sse_max_duration_secs`, `proxy.max_request_body_bytes`,
/// `proxy.max_response_body_bytes` and `log.duckdb_query_timeout_secs` all read
/// 0 as "no cap" / "no watchdog". `log.retention_days` accepts 0 too, and
/// `AppState::new` warns about it: the cutoff is `now`, so the next cleanup
/// drops every row - valid, but almost never what was meant.
type Range = (&'static str, fn(&ConfigApp) -> u64, u64, u64);

const RANGES: &[Range] = &[
    (
        "log.retention_every",
        |c| c.log.retention_every,
        1,
        u64::MAX,
    ),
    (
        "server.cache_cleanup_interval_secs",
        |c| c.server.cache_cleanup_interval_secs,
        1,
        u64::MAX,
    ),
    // Below 5s the cache stops absorbing a typical probe interval, which is
    // the only thing it is there to prevent.
    (
        "server.health_cache_secs",
        |c| c.server.health_cache_secs,
        5,
        u64::MAX,
    ),
    // Zero would let the shutdown watcher force an exit before in-flight
    // requests finish, so graceful shutdown silently stops being graceful.
    (
        "server.graceful_timeout_secs",
        |c| c.server.graceful_timeout_secs,
        1,
        u64::MAX,
    ),
    // Zero disables every bounded cache, and `pinned_client` then builds a new
    // `reqwest::Client` - with its own connection pool - for every request.
    (
        "server.cache_max_entries",
        |c| c.server.cache_max_entries,
        1,
        u64::MAX,
    ),
    (
        "log.flush_interval_secs",
        |c| c.log.flush_interval_secs,
        1,
        u64::MAX,
    ),
    ("log.channel_cap", |c| c.log.channel_cap, 1, MAX_CHANNEL_CAP),
    ("log.flush_batch", |c| c.log.flush_batch, 1, MAX_FLUSH_BATCH),
    (
        "log.analytics_timeout_secs",
        |c| c.log.analytics_timeout_secs,
        1,
        u64::MAX,
    ),
    (
        "log.proxy_log_timeout_secs",
        |c| c.log.proxy_log_timeout_secs,
        1,
        u64::MAX,
    ),
    (
        "log.duckdb_memory_limit_mb",
        |c| c.log.duckdb_memory_limit_mb,
        1,
        u64::MAX,
    ),
    ("log.duckdb_threads", |c| c.log.duckdb_threads, 1, u64::MAX),
    (
        "log.analytics_workers",
        |c| c.log.analytics_workers as u64,
        1,
        MAX_ANALYTICS_WORKERS,
    ),
    (
        "log.retention_days",
        |c| c.log.retention_days,
        0,
        MAX_RETENTION_DAYS,
    ),
    (
        "database.reader_pool_size",
        |c| c.database.reader_pool_size as u64,
        1,
        MAX_READER_POOL,
    ),
    ("proxy.timeout_secs", |c| c.proxy.timeout_secs, 1, u64::MAX),
    (
        "proxy.sse_idle_timeout_secs",
        |c| c.proxy.sse_idle_timeout_secs,
        1,
        u64::MAX,
    ),
    (
        "proxy.connect_timeout_secs",
        |c| c.proxy.connect_timeout_secs,
        1,
        u64::MAX,
    ),
    (
        "proxy.prompt_token_divisor",
        |c| c.proxy.prompt_token_divisor,
        1,
        MAX_PROMPT_DIVISOR,
    ),
];

/// Checks that are not a numeric bound.
///
/// Kept apart from [`RANGES`] because each one reads more than one field, or
/// rejects a shape rather than a magnitude.
type CrossFieldCheck = fn(&ConfigApp) -> Result<(), String>;

const CROSS_FIELD_CHECKS: &[CrossFieldCheck] = &[
    check_cors_origins,
    check_bind_host,
    check_forward_response_headers,
    check_admin_timeout_headroom,
];

fn bounds_message(key: &str, min: u64, max: u64) -> String {
    if max == u64::MAX {
        format!("{key} must be >= {min}")
    } else {
        format!("{key} must be between {min} and {max}")
    }
}

/// An origin is compared against the request's `Origin` header verbatim, so a
/// bare host name silently never matches, and an entry carrying a control
/// character would panic when `main` parses it into a `HeaderValue`. Reflecting
/// any origin while allowing credentials would let any site read authenticated
/// responses.
fn check_cors_origins(config: &ConfigApp) -> Result<(), String> {
    let origins = &config.security.cors_allowed_origins;
    if config.security.cors_allow_credentials && origins.iter().any(|o| o == "*") {
        return Err(
            "security.cors_allowed_origins = [\"*\"] cannot be combined with \
             security.cors_allow_credentials = true: it reflects any Origin \
             while allowing credentials. List explicit origins instead."
                .to_string(),
        );
    }
    for origin in origins {
        let usable = origin == "*"
            || reqwest::Url::parse(origin)
                .map(|u| matches!(u.scheme(), "http" | "https"))
                .unwrap_or(false);
        if !usable {
            return Err(format!(
                "security.cors_allowed_origins contains '{origin}', which is not a \
                 valid origin; use '*' or an absolute http(s) URL such as \
                 'https://app.example.com'"
            ));
        }
    }
    Ok(())
}

/// `main` builds the bind address by concatenating host and port into a
/// `SocketAddr`, which only accepts a literal IP - a host name would panic
/// there, after the config was accepted.
fn check_bind_host(config: &ConfigApp) -> Result<(), String> {
    if config.server.host.parse::<std::net::IpAddr>().is_err() {
        return Err(format!(
            "server.host must be an IP address, got '{}'",
            config.server.host
        ));
    }
    Ok(())
}

/// Ceiling on an admin request.
///
/// Every admin path is bounded underneath - `run_blocking` gives up after 30s,
/// the configured DuckDB deadlines below - so this only fires when something is
/// stuck despite those. Without it the request would wait for the client to
/// give up instead of answering.
///
/// Below the `proxy_read_timeout` the reference deployment in
/// docs/auth-proxy.md puts on `/api` (60s), and above
/// [`crate::blocking::BLOCKING_TIMEOUT`] plus the gate wait: reached before the
/// reverse proxy's own cap expires, a 504 answers first and says nothing, so
/// the transparent abort this layer exists to prevent would simply move one
/// hop upstream. Changing it means changing that timeout too.
/// The lower bound is pinned by `admin_timeout_clears_the_steps_under_it`.
///
/// It lives here rather than beside the layer it configures because
/// [`check_admin_timeout_headroom`] validates against it, and validation sits
/// below the composition root. [`crate::app::GATE_ACQUIRE_TIMEOUT`] and
/// [`crate::blocking::BLOCKING_TIMEOUT`] are placed the same way.
pub(crate) const ADMIN_TIMEOUT_SECS: u64 = 45;

/// Keep the deadlines a request can sit waiting on clear of the admin ceiling.
///
/// The other pieces of that budget are fixed - the gate wait and
/// `run_blocking`'s own bound - and a unit test beside the constant pins them.
/// These two are settable, and one set at or above the ceiling means a request
/// the operator has licensed to run for 90s is answered 408 from the inside at
/// the ceiling, on every slow analytics page, with the config looking correct
/// and the timeout layer looking like the fault.
///
/// Deliberately not `log.duckdb_query_timeout_secs` (60s by default, so it
/// would fail this check as written): that one arms the DuckDB watchdog at
/// `db/watchdog.rs`, and a query runs under `min(it, caller deadline)` - so it
/// is an upper bound no request reaches, and keeping the two below it here is
/// what guarantees that. It is the interval at which the watchdog looks, not
/// a wait any client is doing.
fn check_admin_timeout_headroom(config: &ConfigApp) -> Result<(), String> {
    let ceiling = ADMIN_TIMEOUT_SECS;
    for (key, secs) in [
        (
            "log.proxy_log_timeout_secs",
            config.log.proxy_log_timeout_secs,
        ),
        (
            "log.analytics_timeout_secs",
            config.log.analytics_timeout_secs,
        ),
    ] {
        if secs >= ceiling {
            return Err(format!(
                "{key} is {secs}s but /api requests are cut off at {ceiling}s: \
                 every request slow enough to reach that deadline answers 408 \
                 before it can finish. Set {key} below {ceiling}."
            ));
        }
    }
    Ok(())
}

/// `"*"` is the pass-through value: it relays every header except the framing
/// ones Ait has to set itself. Anything else that cannot match - a `*` anywhere
/// but the end, or an empty name - is a typo that would quietly forward
/// nothing, so it fails at startup instead.
/// Prefix every environment override has to carry.
const ENV_PREFIX: &str = "AIT";

/// Separator between the prefix and the setting path.
const ENV_PREFIX_SEPARATOR: &str = "_";

/// Separator between the sections of a setting path.
///
/// Two underscores rather than one, so the nesting boundary cannot be confused
/// with the underscores inside a setting's own name. With one separator for
/// both, `AIT_SERVER_CACHE_MAX_ENTRIES` was read as `server.cache.max.entries`
/// and silently ignored - only settings whose name is a single word could be
/// overridden at all.
const ENV_SEPARATOR: &str = "__";

/// Separator between the elements of a list setting.
const ENV_LIST_SEPARATOR: &str = ",";

/// Every setting whose type is a list, as the lower-cased dotted path the
/// environment source builds.
///
/// The source has to be told which keys these are: with `try_parsing` on, any
/// value that is not a bool or a number is split on [`ENV_LIST_SEPARATOR`]
/// unless the key is named here, which turned every `String` setting into a
/// one-element array. Adding a list setting means adding it here too - the
/// [`env_overrides_every_setting_type`] test covers one of each type, so a
/// missing entry shows up as a startup failure rather than a silent one.
const LIST_SETTINGS: &[&str] = &[
    "server.trusted_proxies",
    "proxy.forward_response_headers",
    "security.ssrf_allowed_cidrs",
    "security.cors_allowed_origins",
    "security.dlp.sensitive_values",
];

/// The environment source, optionally reading from `overrides` instead of the
/// process environment.
fn env_source(overrides: Option<HashMap<String, String>>) -> Environment {
    // Comma-separated, so list settings are settable too. `try_parsing` is what
    // makes that possible, and it comes with a trap: a value that parses as
    // neither bool, i64 nor f64 is split into an array, so without
    // `list_parse_keys` every String setting failed to deserialize
    // (`AIT_SERVER__HOST=0.0.0.0` -> "invalid type: sequence, expected a
    // string"). Naming the list keys is what keeps plain strings intact.
    let mut source = Environment::with_prefix(ENV_PREFIX)
        .prefix_separator(ENV_PREFIX_SEPARATOR)
        .separator(ENV_SEPARATOR)
        .list_separator(ENV_LIST_SEPARATOR)
        .try_parsing(true)
        // An empty value means "not set", not "set to the empty string": the
        // latter is split into a one-element array and fails to deserialize.
        .ignore_empty(true);
    for key in LIST_SETTINGS {
        source = source.with_list_parse_key(key);
    }
    source.source(overrides)
}

/// The dotted setting path an `AIT_*` variable names, or `None` if the
/// variable is not one of ours.
///
/// Mirrors what [`env_source`] does to the name: lowercase, drop the prefix,
/// then turn the separator into dots.
fn env_override_path(name: &str) -> Option<String> {
    let prefix = format!("{}{}", ENV_PREFIX.to_lowercase(), ENV_PREFIX_SEPARATOR);
    let key = name.to_lowercase();
    let rest = key.strip_prefix(&prefix)?;
    Some(rest.replace(ENV_SEPARATOR, "."))
}

/// Every setting path `app` knows, as `server.port` style dotted keys.
///
/// Derived from the value itself rather than from a hand-maintained list, so it
/// cannot drift from the structs.
///
/// This serializes the whole config, secrets included.
/// The result is paths and nothing else, but the intermediate value is not:
/// never log it, return it in a response, or put it anywhere else a secret
/// should not reach.
fn setting_paths(app: &ConfigApp) -> HashSet<String> {
    let mut paths = HashSet::new();
    let Ok(value) = serde_json::to_value(app) else {
        return paths;
    };
    collect_paths(String::new(), &value, &mut paths);
    paths
}

fn collect_paths(prefix: String, value: &serde_json::Value, out: &mut HashSet<String>) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, child) in map {
                let path = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                collect_paths(path, child, out);
            }
        }
        // Arrays are leaves: their elements are values, not settings.
        _ => {
            if !prefix.is_empty() {
                out.insert(prefix);
            }
        }
    }
}

/// Warn about `AIT_*` variables that will never reach a setting.
///
/// The double underscore is easy to get wrong, and the single-underscore form
/// was the previous syntax, so a deployment left on the old names would
/// otherwise start with the file's values while looking configured.
pub(crate) fn warn_unused_env_overrides(app: &ConfigApp) {
    let known = setting_paths(app);
    // `vars_os`, not `vars`: the latter panics on any environment entry that is
    // not valid Unicode, so an unrelated variable in the container image would
    // keep the process from starting. Lossy conversion is fine here - the name
    // only has to be recognizable in a warning, and a name that is not ASCII
    // cannot name a setting anyway.
    for (name, _) in std::env::vars_os() {
        let name = name.to_string_lossy();
        let Some(path) = env_override_path(&name) else {
            continue;
        };
        if !known.contains(&path) {
            tracing::warn!(
                "environment variable {name} matches no setting; use \
                 {ENV_PREFIX}_<SECTION>{ENV_SEPARATOR}<KEY>, e.g. {ENV_PREFIX}_SERVER{ENV_SEPARATOR}PORT"
            );
        }
    }
}

fn check_forward_response_headers(config: &ConfigApp) -> Result<(), String> {
    for entry in &config.proxy.forward_response_headers {
        if entry == "*" {
            continue;
        }
        if entry.contains('*') && !entry.ends_with('*') {
            return Err(format!(
                "proxy.forward_response_headers entry '{entry}' has a '*' that is not at the \
                 end; it is only a trailing wildcard, as in 'x-ratelimit-*'"
            ));
        }
        let name = entry.trim_end_matches('*');
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        {
            return Err(format!(
                "proxy.forward_response_headers entry '{entry}' is not a header name; use a \
                 lowercase name such as 'x-request-id' or a prefix such as 'x-ratelimit-*'"
            ));
        }
    }
    Ok(())
}

impl ConfigApp {
    /// Load configuration. `config_path` specifies the config file path (without extension),
    /// defaults to `config/ait` when `None`.
    pub fn new(config_path: Option<&str>) -> Result<Self, ConfigError> {
        Self::build(config_path, None)
    }

    /// Build with `overrides` in place of the process environment.
    ///
    /// Tests cannot set real environment variables: they are process-wide, so a
    /// test that set one would race every other test building a config.
    #[cfg(test)]
    fn with_env(overrides: HashMap<String, String>) -> Result<Self, ConfigError> {
        Self::build(None, Some(overrides))
    }

    fn build(
        config_path: Option<&str>,
        env: Option<HashMap<String, String>>,
    ) -> Result<Self, ConfigError> {
        let config_file = config_path.unwrap_or("config/ait");
        let app: Self = Config::builder()
            .set_default("server.host", "127.0.0.1")?
            .set_default("server.port", 8000u16)?
            .set_default("server.health_detail", false)?
            .set_default("server.health_cache_secs", 30u64)?
            .set_default("server.cache_cleanup_interval_secs", 300u64)?
            .set_default("server.cache_max_entries", 1000u64)?
            .set_default("server.header_read_timeout_secs", 30u64)?
            .set_default("server.graceful_timeout_secs", 10u64)?
            .set_default("server.trusted_proxies", vec!["127.0.0.1", "::1"])?
            .set_default("server.trusted_proxy_hops", 1u64)?
            .set_default("auth.enabled", true)?
            .set_default("database.path", "./data/ait.db")?
            .set_default("database.reader_pool_size", 4u64)?
            .set_default("log.path", "./data/ait-logs.duckdb")?
            .set_default("log.retention_days", 30u64)?
            .set_default("log.flush_interval_secs", 10u64)?
            .set_default("log.flush_batch", 100u64)?
            .set_default("log.channel_cap", 10000u64)?
            .set_default("log.retention_every", 100u64)?
            .set_default("log.level", "info")?
            .set_default("log.axum", "info")?
            .set_default("log.tower_http_trace", "info")?
            .set_default("log.analytics_timeout_secs", 10u64)?
            .set_default("log.proxy_log_timeout_secs", 30u64)?
            .set_default("log.analytics_workers", 2u64)?
            .set_default("log.duckdb_memory_limit_mb", 512u64)?
            .set_default("log.duckdb_threads", 2u64)?
            .set_default("log.duckdb_query_timeout_secs", 60u64)?
            .set_default("proxy.timeout_secs", 300u64)?
            .set_default("proxy.stream", true)?
            .set_default("proxy.sse_idle_timeout_secs", 60u64)?
            .set_default("proxy.sse_max_duration_secs", 1800u64)?
            .set_default("proxy.connect_timeout_secs", 30u64)?
            .set_default("proxy.max_response_body_bytes", 8u64 * 1024 * 1024)?
            .set_default("proxy.max_request_body_bytes", 8u64 * 1024 * 1024)?
            .set_default("proxy.prompt_token_divisor", 3u64)?
            .set_default(
                "proxy.forward_response_headers",
                vec!["retry-after", "x-request-id", "x-ratelimit-*"],
            )?
            .set_default("security.ssrf_allowed_cidrs", Vec::<String>::new())?
            .set_default("security.cors_allowed_origins", Vec::<String>::new())?
            .set_default("security.cors_allow_credentials", false)?
            .set_default("security.dlp.enabled", false)?
            .set_default("security.dlp.sensitive_values", Vec::<String>::new())?
            .set_default("security.dlp.scan_numbers", false)?
            .add_source(File::new(config_file, FileFormat::Toml).required(false))
            .add_source(env_source(env))
            .build()?
            .try_deserialize()?;

        app.validate()?;
        Ok(app)
    }

    /// Reject values the process cannot run with.
    ///
    /// Every bound is an entry in [`RANGES`] and every remaining rule an entry
    /// in [`CROSS_FIELD_CHECKS`], so the full set reads as two flat lists and
    /// adding a setting means adding one line rather than slotting another
    /// `if` into a chain where an earlier arm can short-circuit it.
    fn validate(&self) -> Result<(), ConfigError> {
        for &(key, read, min, max) in RANGES {
            let value = read(self);
            if value < min || value > max {
                return Err(ConfigError::Message(bounds_message(key, min, max)));
            }
        }
        for check in CROSS_FIELD_CHECKS {
            check(self).map_err(ConfigError::Message)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_toml(content: &str) -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test_config.toml");
        std::fs::write(&path, content).unwrap();
        let stem = dir.path().join("test_config");
        (dir, stem.to_str().unwrap().to_string())
    }

    #[test]
    fn test_default_config() {
        let config = ConfigApp::new(Some("config/ait.toml.example")).unwrap();
        assert_eq!(config.server.host, "127.0.0.1");
        assert_eq!(config.server.port, 8000);
        assert_eq!(config.server.trusted_proxy_hops, 1);
        assert_eq!(config.server.health_cache_secs, 30);
        assert!(config.auth.enabled);
        assert_eq!(config.database.path, "./data/ait.db");
        assert_eq!(config.log.path, "./data/ait-logs.duckdb");
        assert_eq!(config.log.retention_days, 30);
        assert_eq!(config.log.flush_interval_secs, 10);
        assert_eq!(config.log.flush_batch, 100);
        assert_eq!(config.log.channel_cap, 10000);
        assert_eq!(config.log.retention_every, 100);
        assert_eq!(config.log.level, "info");
        assert_eq!(config.log.axum, "info");
        assert_eq!(config.log.tower_http_trace, "info");
        assert_eq!(config.log.analytics_timeout_secs, 10);
        assert_eq!(config.proxy.prompt_token_divisor, 3);
    }

    #[test]
    fn config_toml_override() {
        let (_dir, path) = write_toml(
            r#"
[server]
port = 9090
health_detail = true
"#,
        );
        let config = ConfigApp::new(Some(&path)).unwrap();

        // overridden
        assert_eq!(config.server.port, 9090);
        assert!(config.server.health_detail);

        // still defaults
        assert_eq!(config.server.host, "127.0.0.1");
        assert_eq!(config.database.path, "./data/ait.db");
        assert_eq!(config.proxy.timeout_secs, 300);
        assert!(config.proxy.stream);
        assert_eq!(config.proxy.max_response_body_bytes, 8 * 1024 * 1024);
    }

    #[test]
    fn health_cache_secs_below_five_is_rejected() {
        for bad in [0, 4] {
            let (_dir, path) = write_toml(&format!("[server]\nhealth_cache_secs = {bad}\n"));
            let err = ConfigApp::new(Some(&path)).unwrap_err();
            assert!(
                err.to_string().contains("health_cache_secs"),
                "health_cache_secs = {bad} must be rejected: {err}"
            );
        }
    }

    #[test]
    fn health_cache_secs_at_the_minimum_is_accepted() {
        let (_dir, path) = write_toml("[server]\nhealth_cache_secs = 5\n");
        let config = ConfigApp::new(Some(&path)).unwrap();
        assert_eq!(config.server.health_cache_secs, 5);
    }

    #[test]
    fn wildcard_cors_origin_with_credentials_is_rejected() {
        let (_dir, path) = write_toml(
            r#"
[security]
cors_allowed_origins = ["*"]
cors_allow_credentials = true
"#,
        );
        let err = ConfigApp::new(Some(&path)).unwrap_err();
        assert!(
            err.to_string().contains("cors_allow_credentials"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn wildcard_cors_origin_without_credentials_is_accepted() {
        let (_dir, path) = write_toml(
            r#"
[security]
cors_allowed_origins = ["*"]
"#,
        );
        let config = ConfigApp::new(Some(&path)).unwrap();
        assert_eq!(config.security.cors_allowed_origins, vec!["*".to_string()]);
        assert!(!config.security.cors_allow_credentials);
    }

    #[test]
    fn sse_max_duration_secs_has_default() {
        let config = ConfigApp::new(Some("config/ait.toml.example")).unwrap();
        assert_eq!(config.proxy.sse_max_duration_secs, 1800);
    }

    #[test]
    fn test_missing_file() {
        let config = ConfigApp::new(Some("/nonexistent/path/that/does/not/exist")).unwrap();
        assert_eq!(config.server.port, 8000);
        assert_eq!(config.server.host, "127.0.0.1");
        assert_eq!(config.log.retention_days, 30);
        assert_eq!(config.log.analytics_timeout_secs, 10);
        assert_eq!(config.proxy.max_response_body_bytes, 8 * 1024 * 1024);
        assert!(config.security.ssrf_allowed_cidrs.is_empty());
        assert!(config.security.cors_allowed_origins.is_empty());
        assert!(!config.security.cors_allow_credentials);
    }

    #[test]
    fn cors_allow_credentials_override() {
        let (_dir, path) = write_toml(
            r#"
[security]
cors_allow_credentials = true
cors_allowed_origins = ["https://app.example.com"]
"#,
        );
        let config = ConfigApp::new(Some(&path)).unwrap();
        assert!(config.security.cors_allow_credentials);
        assert_eq!(
            config.security.cors_allowed_origins,
            vec!["https://app.example.com"]
        );
    }

    #[test]
    fn non_ip_host_is_rejected() {
        let (_dir, path) = write_toml("[server]\nhost = \"localhost\"\n");
        let err = ConfigApp::new(Some(&path)).unwrap_err();
        assert!(
            err.to_string().contains("server.host"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn retention_every_zero_rejected() {
        let (_dir, path) = write_toml(
            r#"
[log]
retention_every = 0
"#,
        );
        let err = ConfigApp::new(Some(&path)).unwrap_err();
        assert!(err.to_string().contains("retention_every"));
    }

    #[test]
    fn retention_days_beyond_bound_rejected() {
        let (_dir, path) = write_toml(
            r#"
[log]
retention_days = 99999999999999999
"#,
        );
        let err = ConfigApp::new(Some(&path)).unwrap_err();
        assert!(
            err.to_string().contains("retention_days"),
            "unexpected error: {err}"
        );
    }

    /// Both sit under the admin ceiling with room to spare by default, so what
    /// has to be pinned is that raising either one is what fails.
    #[test]
    fn duckdb_deadline_at_the_admin_ceiling_rejected() {
        let (_dir, path) = write_toml(&format!(
            r#"
[log]
proxy_log_timeout_secs = {}
"#,
            ADMIN_TIMEOUT_SECS
        ));
        let err = ConfigApp::new(Some(&path)).unwrap_err();
        assert!(
            err.to_string().contains("proxy_log_timeout_secs"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn analytics_deadline_beyond_the_admin_ceiling_rejected() {
        let (_dir, path) = write_toml(&format!(
            r#"
[log]
analytics_timeout_secs = {}
"#,
            ADMIN_TIMEOUT_SECS + 30
        ));
        let err = ConfigApp::new(Some(&path)).unwrap_err();
        assert!(
            err.to_string().contains("analytics_timeout_secs"),
            "unexpected error: {err}"
        );
    }

    /// The accepting side of the same boundary: without it, loosening that
    /// `>=` to `>` would ship silently - both rejection tests above pass
    /// either way.
    #[test]
    fn duckdb_deadline_just_under_the_admin_ceiling_is_accepted() {
        let deadline = ADMIN_TIMEOUT_SECS - 1;
        let (_dir, path) = write_toml(&format!(
            r#"
[log]
proxy_log_timeout_secs = {deadline}
analytics_timeout_secs = {deadline}
"#
        ));
        let config = ConfigApp::new(Some(&path)).expect("must load");
        assert_eq!(config.log.proxy_log_timeout_secs, deadline);
        assert_eq!(config.log.analytics_timeout_secs, deadline);
    }

    /// The defaults are what every deployment runs, so the checks above mean
    /// nothing if one of them trips on its own.
    #[test]
    fn default_duckdb_deadlines_fit_under_the_admin_ceiling() {
        // Nothing here touches `[log]`, so both deadlines are whatever
        // `set_default` supplies - i.e. what every deployment gets.
        let (_dir, path) = write_toml("[server]\nport = 8000\n");
        let config = ConfigApp::new(Some(&path)).expect("defaults must load");
        for (key, secs) in [
            (
                "log.proxy_log_timeout_secs",
                config.log.proxy_log_timeout_secs,
            ),
            (
                "log.analytics_timeout_secs",
                config.log.analytics_timeout_secs,
            ),
        ] {
            assert!(
                secs < ADMIN_TIMEOUT_SECS,
                "the default {key} of {secs}s leaves no headroom under the \
                 admin ceiling"
            );
        }
    }

    #[test]
    fn analytics_timeout_zero_rejected() {
        let (_dir, path) = write_toml(
            r#"
[log]
analytics_timeout_secs = 0
"#,
        );
        let err = ConfigApp::new(Some(&path)).unwrap_err();
        assert!(
            err.to_string().contains("analytics_timeout_secs"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn proxy_log_timeout_zero_rejected() {
        let (_dir, path) = write_toml(
            r#"
[log]
proxy_log_timeout_secs = 0
"#,
        );
        let err = ConfigApp::new(Some(&path)).unwrap_err();
        assert!(
            err.to_string().contains("proxy_log_timeout_secs"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn prompt_token_divisor_out_of_range_rejected() {
        for bad in [0, 6] {
            let (_dir, path) = write_toml(&format!(
                r#"
[proxy]
prompt_token_divisor = {bad}
"#
            ));
            let err = ConfigApp::new(Some(&path)).unwrap_err();
            assert!(
                err.to_string().contains("prompt_token_divisor"),
                "unexpected error: {err}"
            );
        }
    }

    #[test]
    fn zero_durations_and_channel_cap_rejected() {
        // Each of these silently breaks a loop or the proxy path: interval(0)
        // panics, recv_timeout(0) spins, a zero HTTP timeout fails every
        // request on arrival, and channel_cap 0 drops every log event.
        for (section, key) in [
            ("server", "cache_cleanup_interval_secs"),
            ("server", "graceful_timeout_secs"),
            ("server", "cache_max_entries"),
            ("log", "flush_interval_secs"),
            ("log", "channel_cap"),
            ("log", "flush_batch"),
            ("proxy", "timeout_secs"),
            ("proxy", "sse_idle_timeout_secs"),
            ("proxy", "connect_timeout_secs"),
        ] {
            let (_dir, path) = write_toml(&format!("[{section}]\n{key} = 0\n"));
            let err = ConfigApp::new(Some(&path)).unwrap_err();
            assert!(err.to_string().contains(key), "unexpected error: {err}");
        }
    }

    #[test]
    fn log_buffer_sizes_are_bounded() {
        // The worker allocates both up front, so an unbounded value is an
        // unbounded startup allocation rather than a slow config.
        for (key, value) in [
            ("channel_cap", MAX_CHANNEL_CAP + 1),
            ("flush_batch", MAX_FLUSH_BATCH + 1),
        ] {
            let (_dir, path) = write_toml(&format!("[log]\n{key} = {value}\n"));
            let err = ConfigApp::new(Some(&path)).unwrap_err();
            assert!(err.to_string().contains(key), "unexpected error: {err}");
        }
    }

    #[test]
    fn range_table_has_no_duplicate_entries() {
        // The bounds are data now, so a copy-pasted row is the realistic
        // failure mode: it would silently override the entry above it.
        let mut seen = std::collections::HashSet::new();
        for &(key, _, min, max) in RANGES {
            assert!(seen.insert(key), "duplicate range entry for {key}");
            assert!(min <= max, "{key} has min {min} above max {max}");
        }
    }

    #[test]
    fn invalid_cors_origin_rejected() {
        let (_dir, path) = write_toml(
            r#"
[security]
cors_allowed_origins = ["app.example.com"]
"#,
        );
        let err = ConfigApp::new(Some(&path)).unwrap_err();
        assert!(
            err.to_string().contains("cors_allowed_origins"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn trusted_proxy_hops_override() {
        let (_dir, path) = write_toml(
            r#"
[server]
trusted_proxy_hops = 3
"#,
        );
        let config = ConfigApp::new(Some(&path)).unwrap();
        assert_eq!(config.server.trusted_proxy_hops, 3);
    }

    #[test]
    fn trusted_proxy_entries_accept_ip_and_cidr() {
        let (_dir, path) = write_toml(
            r#"
[server]
trusted_proxies = ["127.0.0.1", "::1", "10.0.0.0/8", "2001:db8::/32"]
"#,
        );
        let config = ConfigApp::new(Some(&path)).unwrap();
        let trusted = &config.server.trusted_proxies;
        assert_eq!(trusted.len(), 4);

        // Exact addresses stay exact.
        assert!(trusted[0].contains("127.0.0.1".parse().unwrap()));
        assert!(!trusted[0].contains("127.0.0.2".parse().unwrap()));
        // CIDR blocks cover their range and nothing outside it.
        assert!(trusted[2].contains("10.9.9.9".parse().unwrap()));
        assert!(!trusted[2].contains("11.0.0.1".parse().unwrap()));
        assert!(trusted[3].contains("2001:db8::1".parse().unwrap()));
        assert!(!trusted[3].contains("2001:db9::1".parse().unwrap()));
    }

    #[test]
    fn trusted_proxy_matches_ipv4_mapped_peer() {
        let (_dir, path) = write_toml(
            r#"
[server]
trusted_proxies = ["127.0.0.1"]
"#,
        );
        let config = ConfigApp::new(Some(&path)).unwrap();
        // A peer seen over IPv6 as an IPv4-mapped address is the same host.
        assert!(config.server.trusted_proxies[0].contains("::ffff:127.0.0.1".parse().unwrap()));
    }

    #[test]
    fn invalid_trusted_proxy_entry_rejected() {
        for bad in ["not-an-ip", "10.0.0.0/33", "10.0.0.0/abc", "10.0.0.0/"] {
            let (_dir, path) = write_toml(&format!(
                r#"
[server]
trusted_proxies = ["{bad}"]
"#
            ));
            assert!(
                ConfigApp::new(Some(&path)).is_err(),
                "'{bad}' must be rejected"
            );
        }
    }

    #[test]
    fn pool_and_worker_defaults() {
        let config = ConfigApp::new(Some("config/ait.toml.example")).unwrap();
        assert_eq!(config.database.reader_pool_size, 4);
        assert_eq!(config.log.analytics_workers, 2);
        assert_eq!(config.log.duckdb_memory_limit_mb, 512);
        assert_eq!(config.log.duckdb_threads, 2);
        assert_eq!(config.log.duckdb_query_timeout_secs, 60);
    }

    #[test]
    fn pool_and_worker_overrides() {
        let (_dir, path) = write_toml(
            r#"
[database]
reader_pool_size = 8

[log]
analytics_workers = 4
duckdb_memory_limit_mb = 1024
duckdb_threads = 4
"#,
        );
        let config = ConfigApp::new(Some(&path)).unwrap();
        assert_eq!(config.database.reader_pool_size, 8);
        assert_eq!(config.log.analytics_workers, 4);
        assert_eq!(config.log.duckdb_memory_limit_mb, 1024);
        assert_eq!(config.log.duckdb_threads, 4);
    }

    #[test]
    fn pool_and_worker_bounds_rejected() {
        // Each of these either starves the pool or lets concurrent scans fight
        // over the memory ceiling instead of finishing sooner.
        for (section, key, value) in [
            ("database", "reader_pool_size", "0"),
            ("database", "reader_pool_size", "33"),
            ("log", "analytics_workers", "0"),
            ("log", "analytics_workers", "9"),
            ("log", "duckdb_memory_limit_mb", "0"),
            ("log", "duckdb_threads", "0"),
        ] {
            let (_dir, path) = write_toml(&format!("[{section}]\n{key} = {value}\n"));
            assert!(
                ConfigApp::new(Some(&path)).is_err(),
                "{key} = {value} must be rejected"
            );
        }
    }

    /// Nothing about the JSONL mirror can fail to start, so the only thing
    /// worth pinning is that the setting is read at all - an unknown key would
    /// be silently ignored by the config crate.
    #[test]
    fn jsonl_mirror_defaults_off_and_can_be_enabled() {
        let (_dir, path) = write_toml("[server]\nport = 8000\n");
        assert!(!ConfigApp::new(Some(&path)).unwrap().log.jsonl.enabled);

        let (_dir, path) = write_toml("[log.jsonl]\nenabled = true\n");
        let config = ConfigApp::new(Some(&path)).unwrap();
        assert!(config.log.jsonl.enabled, "unexpected: {config:?}");
    }

    #[test]
    fn invalid_toml_rejected() {
        let (_dir, path) = write_toml("this is not [ valid toml");
        assert!(ConfigApp::new(Some(&path)).is_err());
    }

    #[test]
    fn proxy_and_security_toml_override() {
        let (_dir, path) = write_toml(
            r#"
[proxy]
timeout_secs = 60
stream = false
max_response_body_bytes = 1048576

[security]
ssrf_allowed_cidrs = ["10.0.0.0/8"]
cors_allowed_origins = ["https://app.example.com"]
cors_allow_credentials = true
"#,
        );
        let config = ConfigApp::new(Some(&path)).unwrap();
        assert_eq!(config.proxy.timeout_secs, 60);
        assert!(!config.proxy.stream);
        assert_eq!(config.proxy.max_response_body_bytes, 1048576);
        assert_eq!(config.security.ssrf_allowed_cidrs, vec!["10.0.0.0/8"]);
        assert_eq!(
            config.security.cors_allowed_origins,
            vec!["https://app.example.com"]
        );
        assert!(config.security.cors_allow_credentials);
    }

    fn env(entries: &[(&str, &str)]) -> HashMap<String, String> {
        entries
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    /// One row of [`env_overrides_every_setting_type`].
    struct EnvCase {
        name: &'static str,
        value: &'static str,
        read: fn(&ConfigApp) -> String,
    }

    #[test]
    fn env_overrides_every_setting_type() {
        // One row per type the env source has to produce. The String row is the
        // one that was missing before: with `try_parsing` on and no
        // `list_parse_keys`, a value that is not a number or a bool was split
        // into an array, so every String setting failed to deserialize.
        const CASES: &[EnvCase] = &[
            EnvCase {
                name: "AIT_SERVER__HOST",
                value: "0.0.0.0",
                read: |c| c.server.host.clone(),
            },
            EnvCase {
                name: "AIT_SERVER__PORT",
                value: "9000",
                read: |c| c.server.port.to_string(),
            },
            EnvCase {
                name: "AIT_PROXY__STREAM",
                value: "false",
                read: |c| c.proxy.stream.to_string(),
            },
            EnvCase {
                name: "AIT_SECURITY__CORS_ALLOWED_ORIGINS",
                value: "https://a.example.com,https://b.example.com",
                read: |c| c.security.cors_allowed_origins.join(","),
            },
        ];
        for case in CASES {
            let config = ConfigApp::with_env(env(&[(case.name, case.value)])).unwrap();
            assert_eq!(
                (case.read)(&config),
                case.value,
                "{} did not take effect",
                case.name
            );
        }
    }

    #[test]
    fn an_empty_env_value_means_unset() {
        // `AIT_SERVER__PORT=` in a container spec is common; it must not fail
        // startup, which is what splitting it into `[""]` would do.
        let config = ConfigApp::with_env(env(&[("AIT_SERVER__PORT", "")])).unwrap();
        assert_eq!(config.server.port, 8000);
    }

    #[test]
    fn env_overrides_a_setting_whose_name_has_underscores() {
        // The reason for the double separator: with one, this was read as
        // `server.cache.max.entries` and silently ignored.
        let config = ConfigApp::with_env(env(&[("AIT_SERVER__CACHE_MAX_ENTRIES", "77")])).unwrap();
        assert_eq!(config.server.cache_max_entries, 77);
    }

    #[test]
    fn env_overrides_a_nested_leaf() {
        let config = ConfigApp::with_env(env(&[("AIT_SECURITY__DLP__ENABLED", "true")])).unwrap();
        assert!(config.security.dlp.enabled);
    }

    #[test]
    fn env_overrides_a_list_setting() {
        let config = ConfigApp::with_env(env(&[(
            "AIT_SECURITY__CORS_ALLOWED_ORIGINS",
            "https://a.example.com,https://b.example.com",
        )]))
        .unwrap();
        assert_eq!(
            config.security.cors_allowed_origins,
            vec!["https://a.example.com", "https://b.example.com"]
        );
    }

    #[test]
    fn env_override_is_ignored_with_a_single_underscore() {
        // The pre-v0.2.2 spelling. It no longer matches a setting - the point
        // of the startup warning, which names the variables it finds.
        let config = ConfigApp::with_env(env(&[("AIT_SERVER_PORT", "9999")])).unwrap();
        assert_eq!(config.server.port, 8000);
        assert_eq!(
            env_override_path("AIT_SERVER_PORT").as_deref(),
            Some("server_port")
        );
    }

    #[test]
    fn env_override_path_mirrors_the_source() {
        // Not ours: no prefix.
        assert_eq!(env_override_path("HOME"), None);
        // Ours, even when it names nothing: that is exactly what the startup
        // warning reports.
        assert_eq!(env_override_path("AIT_HOME").as_deref(), Some("home"));
        assert_eq!(
            env_override_path("AIT_SERVER__PORT").as_deref(),
            Some("server.port")
        );
        assert_eq!(
            env_override_path("ait_proxy__max_response_body_bytes").as_deref(),
            Some("proxy.max_response_body_bytes")
        );
    }

    #[test]
    fn unused_env_overrides_are_detected() {
        let app = ConfigApp::new(None).unwrap();
        let known = setting_paths(&app);
        assert!(known.contains("server.port"));
        assert!(known.contains("server.cache_max_entries"));
        assert!(known.contains("security.dlp.enabled"));
        assert!(known.contains("proxy.forward_response_headers"));

        let mut named: Vec<String> = env(&[
            ("AIT_SERVER__PORT", "1"),
            ("AIT_SERVER_PORT", "1"),
            ("AIT_SERVER__NOSUCH", "1"),
        ])
        .keys()
        .filter(|name| env_override_path(name).is_some_and(|path| !known.contains(&path)))
        .cloned()
        .collect();
        named.sort();
        assert_eq!(named, vec!["AIT_SERVER_PORT", "AIT_SERVER__NOSUCH"]);
    }

    #[test]
    fn forward_response_headers_accepts_names_prefixes_and_wildcard() {
        for good in ["x-request-id", "x-ratelimit-*", "retry-after", "*"] {
            let (_dir, path) = write_toml(&format!(
                r#"
[proxy]
forward_response_headers = ["{good}"]
"#
            ));
            ConfigApp::new(Some(&path))
                .unwrap_or_else(|e| panic!("'{good}' must be accepted: {e}"));
        }
    }

    #[test]
    fn forward_response_headers_rejects_misplaced_wildcard_and_empty_entry() {
        // All typos that would silently forward nothing, so they fail at
        // startup rather than quietly dropping a header.
        for bad in ["", "x-*ratelimit", "*x"] {
            let (_dir, path) = write_toml(&format!(
                r#"
[proxy]
forward_response_headers = ["{bad}"]
"#
            ));
            let err = ConfigApp::new(Some(&path)).unwrap_err();
            assert!(
                err.to_string().contains("forward_response_headers"),
                "'{bad}' must be rejected: {err}"
            );
        }
    }

    #[test]
    fn forward_response_headers_defaults_to_the_built_in_set() {
        // Leaving the key out yields the built-ins. An explicit `[]` is a
        // different thing - it relays nothing - so it must survive the
        // round trip rather than be folded back into the default.
        let config = ConfigApp::new(Some("config/ait.toml.example")).unwrap();
        assert_eq!(
            config.proxy.forward_response_headers,
            vec!["retry-after", "x-request-id", "x-ratelimit-*"]
        );

        let (_dir, path) = write_toml(
            r#"
[proxy]
forward_response_headers = []
"#,
        );
        let config = ConfigApp::new(Some(&path)).unwrap();
        assert!(config.proxy.forward_response_headers.is_empty());
    }

    #[test]
    fn dlp_defaults_disabled() {
        let config = ConfigApp::new(Some("config/ait.toml.example")).unwrap();
        assert!(!config.security.dlp.enabled);
        assert!(config.security.dlp.sensitive_values.is_empty());
        assert!(!config.security.dlp.scan_numbers);
        assert_eq!(config.proxy.max_request_body_bytes, 8 * 1024 * 1024);
    }

    #[test]
    fn dlp_toml_override() {
        let (_dir, path) = write_toml(
            r#"
[proxy]
max_request_body_bytes = 1048576

[security.dlp]
enabled = true
sensitive_values = ["110101199001011234", "13800138000"]
"#,
        );
        let config = ConfigApp::new(Some(&path)).unwrap();
        assert!(config.security.dlp.enabled);
        assert_eq!(
            config.security.dlp.sensitive_values,
            vec!["110101199001011234", "13800138000"]
        );
        assert_eq!(config.proxy.max_request_body_bytes, 1048576);
    }

    #[test]
    fn dlp_scan_numbers_override() {
        let (_dir, path) = write_toml(
            r#"
[security.dlp]
enabled = true
scan_numbers = true
sensitive_values = ["13800138000"]
"#,
        );
        let config = ConfigApp::new(Some(&path)).unwrap();
        assert!(config.security.dlp.enabled);
        assert!(config.security.dlp.scan_numbers);
    }
}
