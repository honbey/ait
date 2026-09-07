//! Model and provider resolution for the proxy hot path.
//!
//! Kept apart from the request flow in `mod.rs`: three bounded caches, each
//! with its own eviction and negative-caching rules, are enough to deserve a
//! module, and `proxy_request` was unreadable with them inline.

use std::sync::Arc;
use std::time::Instant;

use axum::{Json, http::StatusCode};

use crate::app::{AppState, NEGATIVE_CACHE_TTL, acquire_gate, insert_capped};
use crate::db::{Model, Provider};
use crate::error::{AitError, internal_error, not_found};
use crate::middleware::CACHE_TTL;
use crate::providers::{UpstreamProvider, create_provider};

/// Resolve the model the client named, and the provider that serves it.
///
/// Unknown names are cached separately from resolved ones: sharing
/// `model_cache` let a flood of bogus names fill the entry cap, after which
/// valid models were no longer cached either and every request fell through to
/// a blocking SQLite lookup.
pub(crate) async fn resolve_model_and_provider(
    state: &AppState,
    model_name: &str,
) -> Result<(Model, Provider), (StatusCode, Json<AitError>)> {
    // Known-unknown first: it costs one lookup and keeps the negative verdict
    // out of `model_cache` entirely.
    if state
        .negative_model_cache
        .get(model_name)
        .is_some_and(|seen| seen.elapsed() < NEGATIVE_CACHE_TTL)
    {
        return Err(not_found(format!(
            "Model '{}' not found or disabled",
            model_name
        )));
    }

    let cached = state.model_cache.get_mut(model_name).and_then(|mut entry| {
        let age = entry.1.elapsed();
        if age < CACHE_TTL {
            // Slide positive entries so hot models stay cached. Only once a
            // slice of the TTL is gone, though: refreshing on every hit would
            // take a shard write lock for what is otherwise a pure read.
            if age >= CACHE_TTL / 4 {
                entry.1 = Instant::now();
            }
            Some(entry.0.clone())
        } else {
            None
        }
    });
    if let Some(found) = cached {
        return Ok(found);
    }

    let db = state.db.clone();
    let name = model_name.to_string();
    let max_entries = state.config.server.cache_max_entries as usize;
    // Hold a permit only for the DB call: a flood of distinct unknown names
    // parks here instead of occupying one blocking thread per request while
    // it waits on the reader pool. Requests queue rather than fail closed.
    let permit = acquire_gate(&state.model_lookup_permits).await?;
    let result = crate::run_blocking(move || db.resolve_model(&name)).await;
    drop(permit);
    match result {
        Ok(Ok(Some((m, p)))) => {
            let upstream = create_provider(&p, state.http_client.clone());
            insert_capped(
                &state.provider_cache,
                &p.id,
                (upstream, Instant::now()),
                max_entries,
            );
            insert_capped(
                &state.model_cache,
                model_name,
                ((m.clone(), p.clone()), Instant::now()),
                max_entries,
            );
            Ok((m, p))
        }
        Ok(Ok(None)) => {
            insert_capped(
                &state.negative_model_cache,
                model_name,
                Instant::now(),
                max_entries,
            );
            Err(not_found(format!(
                "Model '{}' not found or disabled",
                model_name
            )))
        }
        Ok(Err(e)) => Err(AitError::from_db_error(e).into_response()),
        Err(join_err) => Err(internal_error(join_err)),
    }
}

/// The upstream client for `provider`, reusing the cached one while fresh.
pub(crate) fn cached_upstream(state: &AppState, provider: &Provider) -> Arc<dyn UpstreamProvider> {
    let max_entries = state.config.server.cache_max_entries as usize;
    let cached = state
        .provider_cache
        .get_mut(&provider.id)
        .and_then(|mut entry| {
            let age = entry.1.elapsed();
            if age < CACHE_TTL {
                // Same sliding rule as the model cache above.
                if age >= CACHE_TTL / 4 {
                    entry.1 = Instant::now();
                }
                Some(entry.0.clone())
            } else {
                None
            }
        });
    match cached {
        Some(upstream) => upstream,
        None => {
            let upstream = create_provider(provider, state.http_client.clone());
            insert_capped(
                &state.provider_cache,
                &provider.id,
                (upstream.clone(), Instant::now()),
                max_entries,
            );
            upstream
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    struct MockProvider {
        core: crate::providers::ProviderCore,
    }

    impl UpstreamProvider for MockProvider {
        fn core(&self) -> &crate::providers::ProviderCore {
            &self.core
        }
    }

    #[tokio::test]
    async fn model_lookup_permits_are_released_on_every_path() {
        let (mut state, _dir) = crate::test_utils::create_test_state();
        // A single permit: any path that returns without releasing it would
        // leave every later lookup queued forever.
        state.model_lookup_permits = Arc::new(tokio::sync::Semaphore::new(1));

        let mut tasks = Vec::new();
        for i in 0..4 {
            let state = state.clone();
            tasks.push(tokio::spawn(async move {
                resolve_model_and_provider(&state, &format!("missing-{i}")).await
            }));
        }
        for task in tasks {
            let result = tokio::time::timeout(Duration::from_secs(10), task)
                .await
                .expect("a model lookup must release its permit")
                .unwrap();
            assert!(result.is_err(), "unknown model must not resolve");
        }
    }

    #[test]
    fn insert_capped_respects_cap() {
        let map: dashmap::DashMap<String, Instant> = dashmap::DashMap::new();
        let entry = Instant::now();
        for i in 0..5 {
            insert_capped(&map, &format!("m{i}"), entry, 5);
        }
        assert_eq!(map.len(), 5);
        insert_capped(&map, "m6", entry, 5);
        assert_eq!(map.len(), 5);
    }

    #[test]
    fn insert_capped_zero_cap_caches_nothing() {
        let map: dashmap::DashMap<String, Instant> = dashmap::DashMap::new();
        insert_capped(&map, "m0", Instant::now(), 0);
        assert!(map.is_empty());
    }

    #[test]
    fn insert_capped_evicts_oldest_when_full() {
        let map: dashmap::DashMap<String, Instant> = dashmap::DashMap::new();
        let start = Instant::now();
        for i in 0..3 {
            insert_capped(&map, &format!("m{i}"), start + Duration::from_secs(i), 3);
        }
        // A full cache must keep caching: the new entry replaces the oldest
        // instead of being dropped, which is what kept caching off entirely.
        insert_capped(&map, "m3", start + Duration::from_secs(3), 3);
        assert_eq!(map.len(), 3);
        assert!(!map.contains_key("m0"), "oldest entry is evicted");
        assert!(map.contains_key("m3"), "newest entry is kept");
    }

    #[test]
    fn insert_capped_eviction_survives_concurrency() {
        // Eviction scans for the oldest entry, then removes it - the shape
        // AGENTS.md warns about. It has to stay correct with other threads
        // inserting and evicting at the same time.
        let map: dashmap::DashMap<String, Instant> = dashmap::DashMap::new();
        const CAP: usize = 8;

        crate::test_utils::assert_no_deadlock(std::time::Duration::from_secs(10), {
            let map = map.clone();
            move || {
                let writers: Vec<_> = (0..4)
                    .map(|thread| {
                        let map = map.clone();
                        std::thread::spawn(move || {
                            for i in 0..200 {
                                insert_capped(&map, &format!("k{thread}-{i}"), Instant::now(), CAP);
                            }
                        })
                    })
                    .collect();
                for writer in writers {
                    writer.join().unwrap();
                }
            }
        });

        // DashMap's len is approximate under concurrency, so allow slack -
        // what matters is that the cap held.
        assert!(
            map.len() <= CAP * 2,
            "cache grew past its cap: {} entries",
            map.len()
        );
    }

    #[test]
    fn capped_eviction_and_cache_cleanup_do_not_deadlock() {
        // Two different guard patterns on the same maps at once: the periodic
        // cleanup's `retain`, and `insert_capped`'s scan-then-remove. Neither
        // may hold a guard across the other's insert/retain/remove.
        let api_key_cache: dashmap::DashMap<String, (crate::db::ApiKeyInfo, Instant)> =
            dashmap::DashMap::new();
        let model_cache: dashmap::DashMap<String, crate::app::ModelCacheEntry> =
            dashmap::DashMap::new();
        let provider_cache: dashmap::DashMap<String, (Arc<dyn UpstreamProvider>, Instant)> =
            dashmap::DashMap::new();
        let ssrf_cache: dashmap::DashMap<String, (Vec<std::net::IpAddr>, Instant)> =
            dashmap::DashMap::new();
        const MAX: usize = 20;

        let entry = || {
            (
                (
                    crate::test_utils::create_test_model("m", "p"),
                    crate::test_utils::create_test_provider(
                        "p",
                        crate::db::ProviderType::OpenAICompat,
                        "http://127.0.0.1:1",
                    ),
                ),
                Instant::now(),
            )
        };

        let evict_model = model_cache.clone();
        let evict_provider = provider_cache.clone();
        crate::test_utils::assert_no_deadlock(std::time::Duration::from_secs(10), move || {
            let evictor = std::thread::spawn(move || {
                for i in 0..200 {
                    insert_capped(&evict_model, &format!("mx{i}"), entry(), MAX);
                    insert_capped(
                        &evict_provider,
                        &format!("px{i}"),
                        (
                            Arc::new(MockProvider {
                                core: crate::test_utils::test_provider_core(),
                            }),
                            Instant::now(),
                        ),
                        MAX,
                    );
                }
            });
            for _ in 0..200 {
                crate::app::cleanup_caches(
                    &api_key_cache,
                    &model_cache,
                    &provider_cache,
                    &ssrf_cache,
                    MAX,
                );
            }
            evictor.join().unwrap();
        });
    }

    #[test]
    fn insert_capped_bounds_provider_cache() {
        struct NoopProvider {
            core: crate::providers::ProviderCore,
        }

        impl UpstreamProvider for NoopProvider {
            fn core(&self) -> &crate::providers::ProviderCore {
                &self.core
            }
        }

        let map: dashmap::DashMap<String, (Arc<dyn UpstreamProvider>, Instant)> =
            dashmap::DashMap::new();
        let entry = || {
            (
                Arc::new(NoopProvider {
                    core: crate::test_utils::test_provider_core(),
                }) as Arc<dyn UpstreamProvider>,
                Instant::now(),
            )
        };
        for i in 0..5 {
            insert_capped(&map, &format!("p{i}"), entry(), 5);
        }
        assert_eq!(map.len(), 5);
        insert_capped(&map, "p6", entry(), 5);
        assert_eq!(map.len(), 5, "provider cache must honour the same cap");
    }
}
