use std::env;
use std::sync::Arc;

use tokio::sync::Mutex;
use tracing::error;

use crate::appsec::processor::{Error as AppSecError, Processor};
use crate::config::Config;

pub mod processor;

/// A [`Processor`] shared across the trace agent and the runtime API proxy,
/// whose WAF build runs off the initialization critical path.
///
/// The background build holds the lock until the WAF is ready, and stores
/// [`None`] if the build fails. Consumers queue on the lock in arrival order
/// ([`Mutex`] is fair), so request, response, and span processing for an
/// invocation keep their order even when they arrive before the build ends.
pub type DeferredProcessor = Arc<Mutex<Option<Processor>>>;

/// Determines whether the Serverless App & API Protection features are enabled.
#[must_use]
pub const fn is_enabled(cfg: &Config) -> bool {
    cfg.ext.serverless_appsec_enabled
}

/// Determines whether APM is only used as a transport for App & API Protection,
/// instead of being used for tracing as well.
#[must_use]
pub fn is_standalone() -> bool {
    env::var("DD_APM_TRACING_ENABLED").is_ok_and(|s| s.to_lowercase() == "true")
}

/// Prepares a [`DeferredProcessor`] for the App & API Protection feature without
/// blocking the caller on the (CPU-bound) WAF build.
///
/// Returns [`None`] when the feature is disabled. Otherwise, the WAF is built on
/// the blocking thread pool and the handle is returned right away.
#[must_use]
pub fn defer_processor(cfg: &Arc<Config>) -> Option<DeferredProcessor> {
    if !is_enabled(cfg) {
        return None;
    }
    let cfg = Arc::clone(cfg);
    Some(defer_build(move || build_processor(&cfg)))
}

/// Returns a locked [`DeferredProcessor`] that `build` fills in the background.
fn defer_build(build: impl FnOnce() -> Option<Processor> + Send + 'static) -> DeferredProcessor {
    let handle = Arc::new(Mutex::new(None));
    let mut guard = Arc::clone(&handle)
        .try_lock_owned()
        .expect("a new mutex is unlocked");
    tokio::spawn(async move {
        match tokio::task::spawn_blocking(build).await {
            Ok(processor) => *guard = processor,
            Err(e) => error!("AAP | App & API Protection processor build task failed to join: {e}"),
        }
    });
    handle
}

/// Builds the App & API Protection [`Processor`], logging any failure. A failed
/// build disables the feature, as with eager construction.
fn build_processor(cfg: &Config) -> Option<Processor> {
    match Processor::new(cfg) {
        Ok(processor) => Some(processor),
        Err(AppSecError::FeatureDisabled) => None,
        Err(e) => {
            error!(
                "AAP | error creating App & API Protection processor, the feature will be disabled: {e}"
            );
            None
        }
    }
}

#[cfg_attr(coverage_nightly, coverage(off))] // Test modules skew coverage metrics
#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use bytes::Bytes;
    use libdd_trace_protobuf::pb::Span;

    use crate::appsec::{Processor, defer_build};
    use crate::config::{Config, LambdaConfig};
    use crate::lifecycle::invocation::triggers::IdentifiedTrigger;

    // One worker thread makes the wake order deterministic: the LIFO slot runs
    // the last woken task first, as it can in production.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn test_deferred_build_keeps_invocation_order() {
        tokio::spawn(deferred_build_keeps_invocation_order())
            .await
            .expect("test task panicked");
    }

    /// Queues request, response, and span work while the WAF build is held,
    /// then releases the build and checks that the work ran in order.
    async fn deferred_build_keeps_invocation_order() {
        let cfg = Config {
            ext: LambdaConfig {
                serverless_appsec_enabled: true,
                appsec_waf_timeout: Duration::from_secs(60),
                ..Default::default()
            },
            ..Config::default()
        };
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let handle = defer_build(move || {
            release_rx.recv().ok();
            Processor::new(&cfg).ok()
        });

        let trigger = IdentifiedTrigger::APIGatewayHttpEvent(
            serde_json::from_slice(include_bytes!(
                "../../tests/payloads/api_gateway_http_event_appsec.json"
            ))
            .expect("failed to parse request payload"),
        );
        let rid = "rid-order";

        let h = Arc::clone(&handle);
        let request = tokio::spawn(async move {
            if let Some(p) = h.lock().await.as_mut() {
                p.process_invocation_next(rid, &trigger).await;
            }
        });
        tokio::task::yield_now().await;

        let h = Arc::clone(&handle);
        let response = tokio::spawn(async move {
            if let Some(p) = h.lock().await.as_mut() {
                p.process_invocation_result(rid, &Bytes::from(r#"{"statusCode": 200}"#))
                    .await;
            }
        });
        tokio::task::yield_now().await;

        let h = Arc::clone(&handle);
        let span = tokio::spawn(async move {
            let mut span = Span::default();
            span.meta.insert("request_id".to_string(), rid.to_string());
            let mut guard = h.lock().await;
            let p = guard.as_mut().expect("processor should build");
            let finalized = p.process_span(&mut span).0;
            (finalized, span)
        });
        tokio::task::yield_now().await;

        release_tx.send(()).expect("build should wait for release");
        request.await.expect("request task panicked");
        response.await.expect("response task panicked");
        let (finalized, span) = span.await.expect("span task panicked");

        assert!(finalized, "span should not wait for a response");
        assert_eq!(
            span.meta.get("appsec.event").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            span.meta.get("http.status_code").map(String::as_str),
            Some("200")
        );
    }
}
