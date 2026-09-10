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
use crate::middleware::sliding_cache_read;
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
) -> Result<(Model, Arc<Provider>), (StatusCode, Json<AitError>)> {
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

    // Positive entries slide so hot models stay cached; the sliding rule and
    // the reason it must not take a write lock per hit live with the helper.
    if let Some(found) = sliding_cache_read(&state.model_cache, model_name) {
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
            // One allocation shared by the cache and this response: `p` holds
            // the upstream API key, so a hit must not clone it.
            let p = Arc::new(p);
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
    // Same sliding rule as the model cache above.
    if let Some(upstream) = sliding_cache_read(&state.provider_cache, &provider.id) {
        return upstream;
    }
    let upstream = create_provider(provider, state.http_client.clone());
    insert_capped(
        &state.provider_cache,
        &provider.id,
        (upstream.clone(), Instant::now()),
        max_entries,
    );
    upstream
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::middleware::CACHE_TTL;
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

    // ── Sliding TTL reads ──

    fn test_provider(id: &str) -> crate::db::Provider {
        crate::test_utils::create_test_provider(
            id,
            crate::db::ProviderType::OpenAICompat,
            "http://127.0.0.1:1",
        )
    }

    #[test]
    fn fresh_provider_cache_entry_is_served_without_being_rewritten() {
        let (state, _dir) = crate::test_utils::create_test_state();
        let provider = test_provider("p1");
        // Just inside the sliding window: the hit must stay a read, where a
        // `get_mut` per hit would have taken a write lock and reset this.
        let age = CACHE_TTL / 4 - Duration::from_secs(5);
        state.provider_cache.insert(
            provider.id.clone(),
            (
                Arc::new(MockProvider {
                    core: crate::test_utils::test_provider_core(),
                }),
                Instant::now() - age,
            ),
        );

        let _upstream = cached_upstream(&state, &provider);

        let stored = state.provider_cache.get(&provider.id).unwrap();
        assert!(
            stored.1.elapsed() >= age,
            "a fresh entry must not be rewritten: {}s old",
            stored.1.elapsed().as_secs()
        );
    }

    #[test]
    fn provider_cache_entry_past_a_quarter_ttl_is_slid() {
        let (state, _dir) = crate::test_utils::create_test_state();
        let provider = test_provider("p1");
        let age = CACHE_TTL / 4 + Duration::from_secs(5);
        state.provider_cache.insert(
            provider.id.clone(),
            (
                Arc::new(MockProvider {
                    core: crate::test_utils::test_provider_core(),
                }),
                Instant::now() - age,
            ),
        );

        let _upstream = cached_upstream(&state, &provider);

        let stored = state.provider_cache.get(&provider.id).unwrap();
        assert!(
            stored.1.elapsed() < Duration::from_secs(5),
            "an entry past a quarter TTL must be slid: {}s old",
            stored.1.elapsed().as_secs()
        );
    }

    #[tokio::test]
    async fn model_cache_hit_slides_without_a_db_lookup() {
        let (state, _dir) = crate::test_utils::create_test_state();
        let provider = Arc::new(test_provider("p1"));
        state.model_cache.insert(
            "m1".to_string(),
            (
                (
                    crate::test_utils::create_test_model("m1", &provider.id),
                    provider.clone(),
                ),
                Instant::now() - (CACHE_TTL / 4 + Duration::from_secs(5)),
            ),
        );

        let (model, resolved) = resolve_model_and_provider(&state, "m1").await.unwrap();

        assert_eq!(model.name, "m1");
        assert_eq!(resolved.id, provider.id);
        let stored = state.model_cache.get("m1").unwrap();
        assert!(
            stored.1.elapsed() < Duration::from_secs(5),
            "a model entry past a quarter TTL must be slid"
        );
    }

    #[tokio::test]
    async fn model_cache_hit_shares_the_cached_provider() {
        let (state, _dir) = crate::test_utils::create_test_state();
        let provider = Arc::new(test_provider("p1"));
        state.model_cache.insert(
            "m1".to_string(),
            (
                (
                    crate::test_utils::create_test_model("m1", &provider.id),
                    provider.clone(),
                ),
                Instant::now(),
            ),
        );

        let (_model, resolved) = resolve_model_and_provider(&state, "m1").await.unwrap();

        // The provider carries the upstream credential: a hit has to hand back
        // the cached allocation rather than a copy of it.
        assert!(
            Arc::ptr_eq(&resolved, &provider),
            "a model cache hit must clone a pointer, not the provider"
        );
    }

    #[tokio::test]
    async fn db_resolve_shares_one_provider_with_the_cache_it_fills() {
        let (state, _dir) = crate::test_utils::create_test_state();
        crate::test_utils::seed_provider_and_model(
            &state,
            crate::db::ProviderType::OpenAICompat,
            "http://127.0.0.1:1",
            "m1",
        );

        let (_model, resolved) = resolve_model_and_provider(&state, "m1").await.unwrap();

        let stored = state.model_cache.get("m1").unwrap();
        assert!(
            Arc::ptr_eq(&resolved, &stored.0.1),
            "the resolved provider must be the allocation the cache keeps"
        );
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
                    Arc::new(crate::test_utils::create_test_provider(
                        "p",
                        crate::db::ProviderType::OpenAICompat,
                        "http://127.0.0.1:1",
                    )),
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
