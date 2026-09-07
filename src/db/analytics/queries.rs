//! The DuckDB queries behind the analytics endpoints.
//!
//! Kept apart from the worker plumbing in `analytics.rs`: this is the only
//! module that touches SQL, and every function here is a pure query over one
//! connection, which makes them easy to read and to test on their own.

use chrono::DateTime;
use duckdb::{Connection, params, params_from_iter};
use tracing::warn;

use crate::db::models::{
    BucketEntry, MAX_LOG_OFFSET_ROWS, MAX_LOG_PER_PAGE, ModelDistEntry, OverviewMetrics,
    ProxyLogEntryResponse, ProxyLogQueryParams, ProxyLogQueryResult, TokenDistEntry,
};

/// A filter left unset is `None`, not a zero timestamp: turning an unusable
/// value into 1970 would silently select nothing instead of everything.
fn optional_ts(ts: Option<i64>) -> Option<chrono::NaiveDateTime> {
    ts.map(|ts| {
        DateTime::from_timestamp(ts, 0)
            .unwrap_or(DateTime::UNIX_EPOCH)
            .naive_utc()
    })
}

fn ts_range(start_ts: i64, end_ts: i64) -> (chrono::NaiveDateTime, chrono::NaiveDateTime) {
    let start = DateTime::from_timestamp(start_ts, 0)
        .unwrap_or(DateTime::UNIX_EPOCH)
        .naive_utc();
    let end = DateTime::from_timestamp(end_ts, 0)
        .unwrap_or(DateTime::UNIX_EPOCH)
        .naive_utc();
    (start, end)
}

/// Totals for a range in one scan: request count, total tokens, and the three
/// token-kind sums that `token_dist_from_sums` splits into categories.
/// `overview_impl` previously issued three separate scans for these.
pub(crate) fn totals_impl(
    conn: &Connection,
    start_ts: i64,
    end_ts: i64,
) -> Result<(u64, u64, i64, i64, i64), duckdb::Error> {
    let (start, end) = ts_range(start_ts, end_ts);
    let mut stmt = conn.prepare_cached(
        "SELECT COUNT(*), \
                COALESCE(SUM(total_tokens), 0), \
                COALESCE(SUM(prompt_tokens), 0), \
                COALESCE(SUM(completion_tokens), 0), \
                COALESCE(SUM(cached_tokens), 0) \
         FROM proxy_log WHERE timestamp >= ?1 AND timestamp < ?2",
    )?;
    stmt.query_row(params![start, end], |row| {
        Ok((
            row.get::<_, u64>(0)?,
            row.get::<_, u64>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, i64>(4)?,
        ))
    })
}

/// Hourly request and token buckets in one scan; shared by the standalone
/// endpoints and by `overview_impl`.
pub(crate) fn hourly_buckets_impl(
    conn: &Connection,
    start_ts: i64,
    end_ts: i64,
) -> Result<(Vec<BucketEntry>, Vec<BucketEntry>), duckdb::Error> {
    let (start, end) = ts_range(start_ts, end_ts);
    let mut stmt = conn.prepare_cached(
        "SELECT epoch(DATE_TRUNC('hour', timestamp)) AS bucket_ts, \
                COUNT(*), \
                COALESCE(SUM(total_tokens), 0) \
         FROM proxy_log WHERE timestamp >= ?1 AND timestamp < ?2 \
         GROUP BY bucket_ts ORDER BY bucket_ts",
    )?;
    let rows = stmt.query_map(params![start, end], |row| {
        Ok((
            row.get::<_, f64>(0)? as i64,
            row.get::<_, i64>(1)? as u64,
            row.get::<_, i64>(2)? as u64,
        ))
    })?;
    let mut requests = Vec::new();
    let mut tokens = Vec::new();
    for r in rows.flatten() {
        requests.push(BucketEntry {
            timestamp: r.0,
            count: r.1,
        });
        tokens.push(BucketEntry {
            timestamp: r.0,
            count: r.2,
        });
    }
    Ok((requests, tokens))
}

pub(crate) fn requests_impl(
    conn: &Connection,
    start_ts: i64,
    end_ts: i64,
) -> Result<Vec<BucketEntry>, duckdb::Error> {
    hourly_buckets_impl(conn, start_ts, end_ts).map(|buckets| buckets.0)
}

pub(crate) fn tokens_impl(
    conn: &Connection,
    start_ts: i64,
    end_ts: i64,
) -> Result<Vec<BucketEntry>, duckdb::Error> {
    hourly_buckets_impl(conn, start_ts, end_ts).map(|buckets| buckets.1)
}

pub(crate) fn model_dist_impl(
    conn: &Connection,
    start_ts: i64,
    end_ts: i64,
) -> Result<Vec<ModelDistEntry>, duckdb::Error> {
    let (start, end) = ts_range(start_ts, end_ts);
    let mut stmt = conn.prepare_cached(
        "SELECT model_name, COUNT(*) AS count \
         FROM proxy_log WHERE timestamp >= ?1 AND timestamp < ?2 \
         GROUP BY model_name ORDER BY count DESC",
    )?;
    let rows = stmt.query_map(params![start, end], |row| {
        Ok(ModelDistEntry {
            model: row.get(0)?,
            count: row.get::<_, i64>(1)? as u64,
        })
    })?;
    let mut out = Vec::new();
    for r in rows.flatten() {
        out.push(r);
    }
    Ok(out)
}

/// Split token sums into the three reported categories. Pure so
/// `overview_impl` can reuse the sums `totals_impl` already fetched.
fn token_dist_from_sums(prompt: i64, completion: i64, cached: i64) -> Vec<TokenDistEntry> {
    let prompt = prompt.max(0) as u64;
    let completion = completion.max(0) as u64;
    let cached = cached.max(0) as u64;
    let uncached_input = prompt - cached.min(prompt);

    vec![
        TokenDistEntry {
            category: "uncached_input".into(),
            count: uncached_input,
        },
        TokenDistEntry {
            category: "cached_input".into(),
            count: cached.min(prompt),
        },
        TokenDistEntry {
            category: "output".into(),
            count: completion,
        },
    ]
}

pub(crate) fn token_dist_impl(
    conn: &Connection,
    start_ts: i64,
    end_ts: i64,
) -> Result<Vec<TokenDistEntry>, duckdb::Error> {
    let (_, _, prompt, completion, cached) = totals_impl(conn, start_ts, end_ts)?;
    Ok(token_dist_from_sums(prompt, completion, cached))
}

pub(crate) fn overview_impl(
    conn: &Connection,
    start_ts: i64,
    end_ts: i64,
) -> Result<OverviewMetrics, duckdb::Error> {
    // Three scans cover all six aggregates the dashboard needs.
    let (total_requests, total_tokens, prompt, completion, cached) =
        totals_impl(conn, start_ts, end_ts)?;
    let (request_buckets, token_buckets) = hourly_buckets_impl(conn, start_ts, end_ts)?;
    Ok(OverviewMetrics {
        total_requests,
        total_tokens,
        request_buckets,
        token_buckets,
        model_dist: model_dist_impl(conn, start_ts, end_ts)?,
        token_dist: token_dist_from_sums(prompt, completion, cached),
    })
}

/// Every filter appears twice: once to test whether it is set, once to
/// compare. That keeps the SQL text constant, so the prepared-statement cache
/// actually holds. Interpolating only the active filters produced one
/// statement per filter combination, which outnumbered the cache
/// (`STATEMENT_CACHE_CAPACITY` in `analytics.rs`) by orders of magnitude and
/// forced a re-prepare on nearly every request.
const PROXY_LOG_PREDICATES: &str = "\
    (CAST(?1 AS TIMESTAMP) IS NULL OR timestamp >= CAST(?2 AS TIMESTAMP)) \
    AND (CAST(?3 AS TIMESTAMP) IS NULL OR timestamp < CAST(?4 AS TIMESTAMP)) \
    AND (CAST(?5 AS VARCHAR) IS NULL OR model_name = CAST(?6 AS VARCHAR)) \
    AND (CAST(?7 AS VARCHAR) IS NULL OR provider_name = CAST(?8 AS VARCHAR)) \
    AND (CAST(?9 AS VARCHAR) IS NULL OR status = CAST(?10 AS VARCHAR)) \
    AND (CAST(?11 AS VARCHAR) IS NULL OR api_key_name = CAST(?12 AS VARCHAR)) \
    AND (CAST(?13 AS VARCHAR) IS NULL OR endpoint = CAST(?14 AS VARCHAR)) \
    AND (CAST(?15 AS BOOLEAN) IS NULL OR is_streaming = CAST(?16 AS BOOLEAN)) \
    AND (CAST(?17 AS VARCHAR) IS NULL OR upstream_model = CAST(?18 AS VARCHAR)) \
    AND (CAST(?19 AS VARCHAR) IS NULL OR provider_type = CAST(?20 AS VARCHAR)) \
    AND (CAST(?21 AS VARCHAR) IS NULL OR client_ip = CAST(?22 AS VARCHAR))";

/// The page, without the total: see [`PROXY_LOG_COUNT_SQL`].
static PROXY_LOG_PAGE_SQL: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    format!(
        "SELECT timestamp, api_key_name, model_name, provider_name, \
         prompt_tokens, completion_tokens, total_tokens, cached_tokens, latency_ms, status, \
         endpoint, is_streaming, time_to_first_token_ms, upstream_model, provider_type, \
         response_body_size, error_message, client_ip, request_id, upstream_request_id \
         FROM proxy_log WHERE {PROXY_LOG_PREDICATES} \
         ORDER BY timestamp DESC LIMIT ?23 OFFSET ?24"
    )
});

/// The total, as its own statement rather than a `COUNT(*) OVER ()` window on
/// the page query.
///
/// Two statements look wasteful and are not, measured over 20k rows: the count
/// reads no columns and costs ~3ms, the page query costs ~25ms, and knowing
/// the total first is what lets a page past the end return without paying for
/// `OFFSET` at all. Folding the two together saved the ~3ms and cost ~45ms on
/// every out-of-range page - which is the cheapest way there is to occupy a
/// worker. Both share `PROXY_LOG_PREDICATES` so they cannot drift apart.
static PROXY_LOG_COUNT_SQL: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    format!("SELECT COUNT(*) FROM proxy_log WHERE {PROXY_LOG_PREDICATES}")
});

/// Bind one filter as the pair the predicates expect.
fn push_pair<T: duckdb::types::ToSql + Clone + 'static>(
    values: &mut Vec<Box<dyn duckdb::types::ToSql>>,
    value: Option<T>,
) {
    values.push(Box::new(value.clone()));
    values.push(Box::new(value));
}

/// `None` leaves the filter out; an empty string means the same to the UI.
fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|s| !s.is_empty())
}

pub(crate) fn query_proxy_logs_impl(
    conn: &Connection,
    params: ProxyLogQueryParams,
) -> Result<ProxyLogQueryResult, duckdb::Error> {
    use duckdb::types::ToSql;

    let mut values: Vec<Box<dyn ToSql>> = Vec::new();
    push_pair(&mut values, optional_ts(params.start_ts));
    push_pair(&mut values, optional_ts(params.end_ts));
    push_pair(&mut values, non_empty(params.model_name));
    push_pair(&mut values, non_empty(params.provider_name));
    push_pair(&mut values, non_empty(params.status));
    push_pair(&mut values, non_empty(params.api_key_name));
    push_pair(&mut values, non_empty(params.endpoint));
    push_pair(&mut values, params.is_streaming);
    push_pair(&mut values, non_empty(params.upstream_model));
    push_pair(&mut values, non_empty(params.provider_type));
    push_pair(&mut values, non_empty(params.client_ip));

    let values_ref: Vec<&dyn ToSql> = values.iter().map(|v| v.as_ref()).collect();

    // Bounded here as well as in the handler: `ProxyLogQueryParams` is public,
    // so a caller reaching this directly must not be able to push LIMIT or
    // OFFSET past what an i64 holds - `as` would wrap a large page into a
    // negative bound - nor ask for a page deep enough to pin a worker.
    let per_page = params.per_page.clamp(1, MAX_LOG_PER_PAGE);
    // Saturating absorbs a `page` near u64::MAX before the cap is applied.
    let offset = params
        .page
        .saturating_sub(1)
        .saturating_mul(per_page)
        .min(MAX_LOG_OFFSET_ROWS);
    let limit_val = i64::try_from(per_page).unwrap_or(i64::MAX);
    let offset_val = i64::try_from(offset).unwrap_or(i64::MAX);

    // Count first: it is the cheap half, and knowing the total is what lets
    // the page below be skipped entirely when it falls past the end.
    let mut count_stmt = conn.prepare_cached(PROXY_LOG_COUNT_SQL.as_str())?;
    let total: u64 = count_stmt.query_row(params_from_iter(values_ref.clone()), |row| {
        row.get::<_, u64>(0)
    })?;

    // A page past the end has no rows to return, but OFFSET still walks every
    // row before it. Skipping the scan keeps a deep out-of-range page - the
    // cheapest way to occupy a worker - from costing anything at all.
    if offset >= total {
        return Ok(ProxyLogQueryResult {
            items: Vec::new(),
            total,
        });
    }

    let mut data_params: Vec<&dyn ToSql> = values_ref;
    data_params.push(&limit_val);
    data_params.push(&offset_val);

    let mut stmt = conn.prepare_cached(PROXY_LOG_PAGE_SQL.as_str())?;
    let rows = stmt.query_map(params_from_iter(data_params), |row| {
        Ok(ProxyLogEntryResponse {
            timestamp: row
                .get::<_, chrono::NaiveDateTime>(0)?
                .and_utc()
                .timestamp(),
            api_key_name: row.get(1)?,
            model_name: row.get(2)?,
            provider_name: row.get(3)?,
            prompt_tokens: row.get(4)?,
            completion_tokens: row.get(5)?,
            total_tokens: row.get(6)?,
            cached_tokens: row.get(7)?,
            latency_ms: row.get(8)?,
            status: row.get(9)?,
            endpoint: row.get(10)?,
            is_streaming: row.get(11)?,
            time_to_first_token_ms: row.get(12)?,
            upstream_model: row.get(13)?,
            provider_type: row.get(14)?,
            response_body_size: row.get(15)?,
            error_message: row.get(16)?,
            client_ip: row.get(17)?,
            request_id: row.get(18)?,
            upstream_request_id: row.get(19)?,
        })
    })?;

    let mut items = Vec::new();
    for item in rows {
        match item {
            Ok(item) => items.push(item),
            // Dropping a row silently would make `total` and the page length
            // disagree with no trace of why.
            Err(e) => warn!("query_proxy_logs: skipped unreadable row: {e}"),
        }
    }

    Ok(ProxyLogQueryResult { items, total })
}
