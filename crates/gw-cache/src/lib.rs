//! Express-style immutable packfile HTTP cache with singleflight request coalescing,
//! consistent-hashing ring routing, and Scion-inspired failure-domain isolation.

pub mod lru;
pub mod ring;

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::{Path, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use gw_core::{BlobStore, GwError, PackId};
use metrics::{counter, gauge, histogram};
use metrics_exporter_prometheus::PrometheusHandle;
use tokio::sync::watch;

use crate::lru::ByteLruCache;
pub use crate::ring::ConsistentHashRing;

/// Configuration for `ExpressCache` capacity and Scion-style failure-domain isolation.
#[derive(Debug, Clone, Copy)]
pub struct CachePolicy {
    /// Maximum in-memory LRU cache budget in bytes.
    pub max_memory_bytes: usize,
    /// Consecutive origin errors before tripping the circuit breaker open.
    pub error_threshold: u32,
    /// Duration the circuit stays open before half-opening to probe origin recovery.
    pub open_duration: Duration,
    /// Suggested `Retry-After` backoff in seconds when isolated (`503`).
    pub retry_after_secs: u64,
}

impl Default for CachePolicy {
    fn default() -> Self {
        Self {
            max_memory_bytes: 256 * 1024 * 1024, // 256 MiB
            error_threshold: 5,
            open_duration: Duration::from_secs(5),
            retry_after_secs: 2,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CacheError {
    NotFound(PackId),
    /// Scion failure-domain isolation: cache refuses to stampede an unhealthy origin.
    CircuitOpen {
        retry_after_secs: u64,
    },
    Origin(String),
}

impl fmt::Display for CacheError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(id) => write!(f, "packfile not found: {id}"),
            Self::CircuitOpen { retry_after_secs } => {
                write!(
                    f,
                    "cache circuit breaker open (retry after {retry_after_secs}s)"
                )
            }
            Self::Origin(msg) => write!(f, "origin error: {msg}"),
        }
    }
}

impl std::error::Error for CacheError {}

type InflightResult = Option<std::result::Result<Arc<Vec<u8>>, CacheError>>;

#[derive(Default)]
struct BreakerState {
    consecutive_errors: u32,
    open_until: Option<Instant>,
}

/// Async Express-style packfile cache with LRU memory tier, singleflight coalescing,
/// and circuit-breaker failure isolation.
pub struct ExpressCache {
    origin: Arc<dyn BlobStore>,
    policy: CachePolicy,
    lru: Mutex<ByteLruCache>,
    breaker: Mutex<BreakerState>,
    inflight: Mutex<HashMap<PackId, watch::Receiver<InflightResult>>>,
}

impl ExpressCache {
    pub fn new(origin: Arc<dyn BlobStore>, policy: CachePolicy) -> Self {
        Self {
            origin,
            policy,
            lru: Mutex::new(ByteLruCache::new(policy.max_memory_bytes)),
            breaker: Mutex::new(BreakerState::default()),
            inflight: Mutex::new(HashMap::new()),
        }
    }

    pub fn policy(&self) -> CachePolicy {
        self.policy
    }

    pub fn is_circuit_open(&self) -> bool {
        let guard = self.breaker.lock().unwrap();
        guard.open_until.is_some_and(|until| Instant::now() < until)
    }

    fn check_breaker(&self) -> std::result::Result<(), CacheError> {
        let mut guard = self.breaker.lock().unwrap();
        if let Some(until) = guard.open_until {
            if Instant::now() < until {
                gauge!("gw_cache_circuit_breaker_open").set(1.0);
                return Err(CacheError::CircuitOpen {
                    retry_after_secs: self.policy.retry_after_secs,
                });
            }
            // Half-open: allow a probe through.
            guard.open_until = None;
            gauge!("gw_cache_circuit_breaker_open").set(0.0);
        }
        Ok(())
    }

    fn record_origin_success(&self) {
        let mut guard = self.breaker.lock().unwrap();
        guard.consecutive_errors = 0;
        guard.open_until = None;
        gauge!("gw_cache_circuit_breaker_open").set(0.0);
    }

    fn record_origin_error(&self) {
        let mut guard = self.breaker.lock().unwrap();
        guard.consecutive_errors = guard.consecutive_errors.saturating_add(1);
        if guard.consecutive_errors >= self.policy.error_threshold {
            guard.open_until = Some(Instant::now() + self.policy.open_duration);
            gauge!("gw_cache_circuit_breaker_open").set(1.0);
        }
    }

    /// Fetch an immutable packfile via LRU -> singleflight -> circuit-breaker -> origin.
    pub async fn get_pack(
        &self,
        pack_id: &PackId,
    ) -> std::result::Result<Arc<Vec<u8>>, CacheError> {
        // 1. Fast path: in-memory LRU cache hit (never blocked by origin circuit breaker!).
        {
            let mut lru = self.lru.lock().unwrap();
            if let Some(hit) = lru.get(pack_id) {
                counter!("gw_cache_hits_total").increment(1);
                return Ok(hit);
            }
        }
        counter!("gw_cache_misses_total").increment(1);

        // 2. Check Scion-style circuit breaker before hitting origin.
        self.check_breaker()?;

        // 3. Singleflight: coalesce concurrent misses for the same PackId.
        let maybe_leader: Option<watch::Sender<InflightResult>>;
        let mut rx: watch::Receiver<InflightResult>;
        {
            let mut map = self.inflight.lock().unwrap();
            if let Some(existing_rx) = map.get(pack_id) {
                rx = existing_rx.clone();
                maybe_leader = None;
                counter!("gw_cache_singleflight_coalesced_total").increment(1);
            } else {
                let (tx, new_rx) = watch::channel(None);
                map.insert(pack_id.clone(), new_rx.clone());
                rx = new_rx;
                maybe_leader = Some(tx);
            }
        }

        if let Some(tx) = maybe_leader {
            let origin = Arc::clone(&self.origin);
            let id_owned = pack_id.clone();
            let fetch_res = tokio::task::spawn_blocking(move || origin.get_pack(&id_owned)).await;

            let result = match fetch_res {
                Ok(Ok(bytes)) => {
                    self.record_origin_success();
                    counter!("gw_cache_origin_bytes_total").increment(bytes.len() as u64);
                    let arc = Arc::new(bytes);
                    self.lru
                        .lock()
                        .unwrap()
                        .insert(pack_id.clone(), Arc::clone(&arc));
                    Ok(arc)
                }
                Ok(Err(GwError::PackNotFound(id))) => {
                    // 404 is not an origin outage; do not trip the circuit breaker.
                    Err(CacheError::NotFound(id))
                }
                Ok(Err(e)) => {
                    self.record_origin_error();
                    Err(CacheError::Origin(e.to_string()))
                }
                Err(join_err) => {
                    self.record_origin_error();
                    Err(CacheError::Origin(format!(
                        "origin task failed: {join_err}"
                    )))
                }
            };

            // Remove inflight entry before broadcasting result.
            self.inflight.lock().unwrap().remove(pack_id);
            let _ = tx.send(Some(result.clone()));
            return result;
        }

        // Follower: wait for leader's result.
        while rx.borrow().is_none() {
            if rx.changed().await.is_err() {
                return Err(CacheError::Origin("singleflight leader dropped".into()));
            }
        }
        rx.borrow()
            .clone()
            .unwrap_or_else(|| Err(CacheError::Origin("empty singleflight result".into())))
    }
}

pub struct CacheServerState {
    pub cache: Arc<ExpressCache>,
    pub metrics_handle: Option<PrometheusHandle>,
}

/// Builds an Axum router for the standalone `graftwood-cache` Express HTTP tier.
pub fn build_cache_router(state: Arc<CacheServerState>) -> Router {
    Router::new()
        .route("/healthz", get(|| async { "ok\n" }))
        .route("/metrics", get(metrics_handler))
        .route("/packs/{pack_id}", get(serve_pack_handler))
        .with_state(state)
}

async fn metrics_handler(State(state): State<Arc<CacheServerState>>) -> Response {
    match &state.metrics_handle {
        Some(h) => (
            StatusCode::OK,
            [(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
            )],
            h.render(),
        )
            .into_response(),
        None => (StatusCode::SERVICE_UNAVAILABLE, "metrics disabled\n").into_response(),
    }
}

async fn serve_pack_handler(
    State(state): State<Arc<CacheServerState>>,
    Path(pack_id_hex): Path<String>,
) -> Response {
    let start = Instant::now();
    let pack_id = match PackId::from_hex(pack_id_hex) {
        Ok(id) => id,
        Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    };

    match state.cache.get_pack(&pack_id).await {
        Ok(bytes) => {
            histogram!("gw_pack_serve_duration_ms").record(start.elapsed().as_secs_f64() * 1000.0);
            counter!("gw_pack_bytes_out_total").increment(bytes.len() as u64);
            let etag = format!("\"{pack_id}\"");
            (
                StatusCode::OK,
                [
                    (
                        header::CONTENT_TYPE,
                        HeaderValue::from_static("application/x-git-packed-objects"),
                    ),
                    (
                        header::CACHE_CONTROL,
                        HeaderValue::from_static("public, max-age=31536000, immutable"),
                    ),
                    (
                        header::ETAG,
                        HeaderValue::from_str(&etag)
                            .unwrap_or_else(|_| HeaderValue::from_static("\"pack\"")),
                    ),
                ],
                bytes.as_ref().clone(),
            )
                .into_response()
        }
        Err(CacheError::NotFound(_)) => {
            (StatusCode::NOT_FOUND, "packfile not found\n").into_response()
        }
        Err(CacheError::CircuitOpen { retry_after_secs }) => (
            StatusCode::SERVICE_UNAVAILABLE,
            [(
                header::RETRY_AFTER,
                HeaderValue::from_str(&retry_after_secs.to_string())
                    .unwrap_or_else(|_| HeaderValue::from_static("2")),
            )],
            "regional cache isolated: retry later\n",
        )
            .into_response(),
        Err(CacheError::Origin(msg)) => (StatusCode::BAD_GATEWAY, msg).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct CountingOrigin {
        calls: AtomicUsize,
        fail: AtomicBool,
        delay: Duration,
        data: Mutex<HashMap<PackId, Vec<u8>>>,
    }

    impl BlobStore for CountingOrigin {
        fn put_pack(&self, pack_id: &PackId, bytes: &[u8]) -> gw_core::Result<()> {
            self.data
                .lock()
                .unwrap()
                .insert(pack_id.clone(), bytes.to_vec());
            Ok(())
        }
        fn get_pack(&self, pack_id: &PackId) -> gw_core::Result<Vec<u8>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if !self.delay.is_zero() {
                std::thread::sleep(self.delay);
            }
            if self.fail.load(Ordering::SeqCst) {
                return Err(GwError::Storage("simulated origin outage".into()));
            }
            self.data
                .lock()
                .unwrap()
                .get(pack_id)
                .cloned()
                .ok_or_else(|| GwError::PackNotFound(pack_id.clone()))
        }
        fn exists(&self, pack_id: &PackId) -> gw_core::Result<bool> {
            Ok(self.data.lock().unwrap().contains_key(pack_id))
        }
        fn delete_pack(&self, pack_id: &PackId) -> gw_core::Result<bool> {
            Ok(self.data.lock().unwrap().remove(pack_id).is_some())
        }
        fn list_pack_ids(&self) -> gw_core::Result<Vec<PackId>> {
            Ok(self.data.lock().unwrap().keys().cloned().collect())
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn singleflight_coalesces_concurrent_misses_to_one_origin_call() {
        let origin = Arc::new(CountingOrigin {
            calls: AtomicUsize::new(0),
            fail: AtomicBool::new(false),
            delay: Duration::from_millis(40),
            data: Mutex::new(HashMap::new()),
        });
        let id = PackId::from_hex(format!("{:064x}", 1)).unwrap();
        origin.put_pack(&id, b"shared-cover-pack").unwrap();

        let cache = Arc::new(ExpressCache::new(origin.clone(), CachePolicy::default()));
        let mut handles = Vec::new();
        for _ in 0..32 {
            let c = Arc::clone(&cache);
            let id_c = id.clone();
            handles.push(tokio::spawn(
                async move { c.get_pack(&id_c).await.unwrap() },
            ));
        }
        for h in handles {
            assert_eq!(h.await.unwrap().as_slice(), b"shared-cover-pack");
        }
        assert_eq!(
            origin.calls.load(Ordering::SeqCst),
            1,
            "32 concurrent misses must coalesce into exactly 1 origin read"
        );
    }

    #[tokio::test]
    async fn circuit_breaker_isolates_origin_outage_while_serving_cached_hits() {
        let origin = Arc::new(CountingOrigin {
            calls: AtomicUsize::new(0),
            fail: AtomicBool::new(false),
            delay: Duration::ZERO,
            data: Mutex::new(HashMap::new()),
        });
        let cached_id = PackId::from_hex(format!("{:064x}", 10)).unwrap();
        let uncached_id = PackId::from_hex(format!("{:064x}", 11)).unwrap();
        origin.put_pack(&cached_id, b"warm-pack").unwrap();

        let policy = CachePolicy {
            max_memory_bytes: 1024 * 1024,
            error_threshold: 2,
            open_duration: Duration::from_secs(5),
            retry_after_secs: 2,
        };
        let cache = ExpressCache::new(origin.clone(), policy);

        // Warm one pack in LRU.
        assert_eq!(
            cache.get_pack(&cached_id).await.unwrap().as_slice(),
            b"warm-pack"
        );

        // Trigger origin outage; 2 failures should trip circuit open.
        origin.fail.store(true, Ordering::SeqCst);
        assert!(matches!(
            cache.get_pack(&uncached_id).await,
            Err(CacheError::Origin(_))
        ));
        assert!(matches!(
            cache.get_pack(&uncached_id).await,
            Err(CacheError::Origin(_))
        ));
        assert!(cache.is_circuit_open());

        let calls_before = origin.calls.load(Ordering::SeqCst);
        // Subsequent miss returns CircuitOpen WITHOUT calling origin.
        assert!(matches!(
            cache.get_pack(&uncached_id).await,
            Err(CacheError::CircuitOpen {
                retry_after_secs: 2
            })
        ));
        assert_eq!(origin.calls.load(Ordering::SeqCst), calls_before);

        // Warm LRU hit still succeeds even while circuit is open!
        assert_eq!(
            cache.get_pack(&cached_id).await.unwrap().as_slice(),
            b"warm-pack"
        );
    }
}
