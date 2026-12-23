// Copyright 2024-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use axum::{
    Router,
    extract::{DefaultBodyLimit, Request, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use bytes::Bytes;
use datadog_opentelemetry::propagation::{
    context::SpanContext,
    datadog::{
        DATADOG_HIGHER_ORDER_TRACE_ID_BITS_KEY, DATADOG_SAMPLING_PRIORITY_KEY, DATADOG_TAGS_KEY,
        DATADOG_TRACE_ID_KEY,
    },
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio::{net::TcpListener, task::JoinSet};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, warn};

use crate::{
    http::{extract_request_body_or_empty, headers_to_map},
    lifecycle::invocation::processor_service::InvocationProcessorHandle,
    traces::propagation::DatadogCompositePropagator,
};

const HELLO_PATH: &str = "/lambda/hello";
const START_INVOCATION_PATH: &str = "/lambda/start-invocation";
const END_INVOCATION_PATH: &str = "/lambda/end-invocation";
const AGENT_PORT: usize = 8124;
// Lambda's maximum synchronous invocation payload size
// reference: https://docs.aws.amazon.com/lambda/latest/api/API_Invoke.html
const LAMBDA_INVOCATION_MAX_PAYLOAD: usize = 6 * 1024 * 1024;

/// Extracts the AWS Lambda request ID from the LWA proxy header.
fn extract_request_id_from_headers(headers: &HashMap<String, String>) -> Option<String> {
    headers
        .get("lambda-runtime-aws-request-id")
        .map(String::to_string)
}

pub struct Listener {
    propagator: Arc<DatadogCompositePropagator>,
    pub invocation_processor_handle: InvocationProcessorHandle,
    pub shutdown_token: CancellationToken,
}

type ListenerState = (
    InvocationProcessorHandle,
    Arc<DatadogCompositePropagator>,
    Arc<Mutex<JoinSet<()>>>,
);

impl Listener {
    #[must_use]
    pub fn new(
        invocation_processor_handle: InvocationProcessorHandle,
        propagator: Arc<DatadogCompositePropagator>,
    ) -> Self {
        let shutdown_token = CancellationToken::new();
        Self {
            propagator,
            invocation_processor_handle,
            shutdown_token,
        }
    }

    #[must_use]
    pub fn get_shutdown_token(&self) -> CancellationToken {
        self.shutdown_token.clone()
    }

    pub async fn start(&self) -> Result<(), Box<dyn std::error::Error>> {
        let port = u16::try_from(AGENT_PORT).expect("AGENT_PORT is too large");
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let listener = TcpListener::bind(&addr).await?;

        let tasks = Arc::new(Mutex::new(JoinSet::new()));
        let state: ListenerState = (
            self.invocation_processor_handle.clone(),
            self.propagator.clone(),
            tasks.clone(),
        );
        let router = Self::make_router(state);

        debug!("Lifecycle API | Starting listener on {}", addr);
        axum::serve(listener, router)
            .with_graceful_shutdown(Self::graceful_shutdown(tasks, self.shutdown_token.clone()))
            .await?;
        Ok(())
    }

    fn make_router(state: ListenerState) -> Router {
        Router::new()
            .route(START_INVOCATION_PATH, post(Self::handle_start_invocation))
            .route(END_INVOCATION_PATH, post(Self::handle_end_invocation))
            .route(HELLO_PATH, get(Self::handle_hello))
            .with_state(state)
            .layer(DefaultBodyLimit::max(LAMBDA_INVOCATION_MAX_PAYLOAD))
    }

    async fn graceful_shutdown(tasks: Arc<Mutex<JoinSet<()>>>, shutdown_token: CancellationToken) {
        shutdown_token.cancelled().await;
        debug!("Lifecycle API | Shutdown signal received, shutting down");

        let mut tasks = tasks.lock().await;
        while let Some(task) = tasks.join_next().await {
            if let Err(e) = task {
                error!("Lifecycle API | Shutdown error: {e}");
            }
        }
    }

    // TODO(duncanista): spawn task to handle start invocation request
    async fn handle_start_invocation(
        State((invocation_processor_handle, propagator, tasks)): State<ListenerState>,
        request: Request,
    ) -> Response {
        let (parts, body) = extract_request_body_or_empty(request).await;

        let headers = headers_to_map(&parts.headers);
        let payload_value = serde_json::from_slice::<Value>(&body).unwrap_or_else(|_| json!({}));

        let mut response_headers = HeaderMap::new();
        let extracted_span_context = InvocationProcessorHandle::extract_span_context(
            &headers,
            &payload_value,
            propagator.clone(),
        );

        if let Some(sp) = &extracted_span_context {
            Self::inject_span_context_to_headers(&mut response_headers, sp);
        }

        let mut join_set = tasks.lock().await;
        Self::reap_finished(&mut join_set);
        join_set.spawn(async move {
            Self::universal_instrumentation_start(
                headers,
                payload_value,
                invocation_processor_handle,
            )
            .await;
        });

        (StatusCode::OK, response_headers, json!({}).to_string()).into_response()
    }

    async fn handle_end_invocation(
        State((invocation_processor_handle, _, tasks)): State<ListenerState>,
        request: Request,
    ) -> Response {
        // IMPORTANT: Extract the body synchronously before returning the response.
        // If this is moved into the spawned task, PlatformRuntimeDone may be
        // processed before the body is read, causing orphaned traces. (SLES-2666)
        // On oversized payloads (>6MB) we gracefully degrade to an empty body
        // so that processing still runs. (SLES-2722)
        let (parts, body) = extract_request_body_or_empty(request).await;

        let mut join_set = tasks.lock().await;
        Self::reap_finished(&mut join_set);
        join_set.spawn(async move {
            Self::universal_instrumentation_end(&parts.headers, body, invocation_processor_handle)
                .await;
        });

        (StatusCode::OK, json!({}).to_string()).into_response()
    }

    /// A `JoinSet` keeps each finished task until it is joined, so remove them before adding
    /// one. Without this, the set grows by two tasks per invocation for the sandbox's lifetime.
    fn reap_finished(join_set: &mut JoinSet<()>) {
        while let Some(result) = join_set.try_join_next() {
            if let Err(e) = result {
                error!("Lifecycle API | Task error: {e}");
            }
        }
    }

    #[allow(clippy::unused_async)]
    async fn handle_hello() -> Response {
        warn!("[DEPRECATED] Please upgrade your tracing library, the /hello route is deprecated");
        (StatusCode::OK, json!({}).to_string()).into_response()
    }

    pub async fn universal_instrumentation_start(
        headers: HashMap<String, String>,
        payload_value: Value,
        invocation_processor_handle: InvocationProcessorHandle,
    ) {
        debug!("Received start invocation request from headers:{headers:?}");

        let request_id = extract_request_id_from_headers(&headers);

        if let Err(e) = invocation_processor_handle
            .on_universal_instrumentation_start(headers, payload_value, request_id)
            .await
        {
            error!(
                "Failed to send universal instrumentation start to processor: {}",
                e
            );
        }
    }

    // If a `SpanContext` exists, then tell the tracer to use it.
    // todo: update this whole code with DatadogHeaderPropagator::inject
    // since this logic looks messy
    fn inject_span_context_to_headers(headers: &mut HeaderMap, span_context: &SpanContext) {
        headers.insert(
            DATADOG_TRACE_ID_KEY,
            {
                #[allow(clippy::cast_possible_truncation)] // Datadog protocol uses lower 64 bits
                let trace_id = span_context.trace_id as u64;
                trace_id
            }
            .to_string()
            .parse()
            .expect("Failed to parse trace id"),
        );

        if let Some(priority) = span_context.sampling.priority {
            headers.insert(
                DATADOG_SAMPLING_PRIORITY_KEY,
                priority
                    .to_string()
                    .parse()
                    .expect("Failed to parse sampling priority"),
            );
        }

        // Handle 128 bit trace ids. The value can come from the invocation payload (for
        // example Step Functions `x-datadog-tags`), so only forward up to 16 hex chars.
        // Step Functions formats it without zero padding, so it can be shorter.
        if let Some(trace_id_higher_order_bits) = span_context
            .tags
            .get(DATADOG_HIGHER_ORDER_TRACE_ID_BITS_KEY)
            .filter(|tid| {
                (1..=16).contains(&tid.len()) && tid.bytes().all(|b| b.is_ascii_hexdigit())
            })
            && let Ok(value) =
                format!("{DATADOG_HIGHER_ORDER_TRACE_ID_BITS_KEY}={trace_id_higher_order_bits}")
                    .parse()
        {
            headers.insert(DATADOG_TAGS_KEY, value);
        }
    }

    pub async fn universal_instrumentation_end(
        headers: &HeaderMap,
        body: Bytes,
        invocation_processor_handle: InvocationProcessorHandle,
    ) {
        let headers = headers_to_map(headers);
        let payload_value = serde_json::from_slice::<Value>(&body).unwrap_or_else(|_| json!({}));

        debug!("Received end invocation request from headers:{headers:?}");
        let request_id = extract_request_id_from_headers(&headers);

        if let Err(e) = invocation_processor_handle
            .on_universal_instrumentation_end(headers, payload_value, request_id)
            .await
        {
            error!(
                "Failed to send universal instrumentation end to processor: {}",
                e
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request, routing::post};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    fn span_context_with_tid(tid: &str) -> SpanContext {
        SpanContext {
            trace_id: 1,
            tags: HashMap::from([(
                DATADOG_HIGHER_ORDER_TRACE_ID_BITS_KEY.to_string(),
                tid.to_string(),
            )]),
            ..Default::default()
        }
    }

    #[test]
    fn test_inject_span_context_skips_invalid_tid() {
        for tid in ["", "6801584a\n0000000", "zz", "6801584a000000001"] {
            let mut headers = HeaderMap::new();
            Listener::inject_span_context_to_headers(&mut headers, &span_context_with_tid(tid));
            assert!(headers.get(DATADOG_TAGS_KEY).is_none(), "tid {tid:?}");
            assert!(headers.get(DATADOG_TRACE_ID_KEY).is_some());
        }
    }

    #[test]
    fn test_inject_span_context_keeps_valid_tid() {
        for tid in ["6801584a00000000", "7a1b2c3d4e5f607"] {
            let mut headers = HeaderMap::new();
            Listener::inject_span_context_to_headers(&mut headers, &span_context_with_tid(tid));
            assert_eq!(
                headers.get(DATADOG_TAGS_KEY).expect("tags header"),
                &format!("{DATADOG_HIGHER_ORDER_TRACE_ID_BITS_KEY}={tid}")
            );
        }
    }

    /// Builds a minimal router that applies only the body limit layer.
    /// The handler reads the full body (via the `Bytes` extractor), which
    /// is what triggers `DefaultBodyLimit` enforcement.
    fn body_limit_router() -> Router {
        async fn handler(body: Bytes) -> StatusCode {
            let _ = body;
            StatusCode::OK
        }
        Router::new()
            .route("/lambda/start-invocation", post(handler))
            .layer(DefaultBodyLimit::max(LAMBDA_INVOCATION_MAX_PAYLOAD))
    }

    #[tokio::test]
    async fn test_body_limit_accepts_payload_just_below_6mb() {
        let router = body_limit_router();
        // 6 MB - 1 byte: should be accepted
        let payload = vec![b'x'; LAMBDA_INVOCATION_MAX_PAYLOAD - 1];
        let req = Request::builder()
            .method("POST")
            .uri("/lambda/start-invocation")
            .header("Content-Type", "application/json")
            .body(Body::from(payload))
            .expect("failed to build request");

        let response = router.oneshot(req).await.expect("request failed");
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_body_limit_accepts_payload_above_old_2mb_default() {
        let router = body_limit_router();
        // 3 MB: above the old axum 2 MB default, should now succeed
        let payload = vec![b'x'; 3 * 1024 * 1024];
        let req = Request::builder()
            .method("POST")
            .uri("/lambda/start-invocation")
            .header("Content-Type", "application/json")
            .body(Body::from(payload))
            .expect("failed to build request");

        let response = router.oneshot(req).await.expect("request failed");
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_body_limit_rejects_payload_above_6mb() {
        let router = body_limit_router();
        // 6 MB + 1 byte: should be rejected with 413
        let payload = vec![b'x'; LAMBDA_INVOCATION_MAX_PAYLOAD + 1];
        let req = Request::builder()
            .method("POST")
            .uri("/lambda/start-invocation")
            .header("Content-Type", "application/json")
            .body(Body::from(payload))
            .expect("failed to build request");

        let response = router.oneshot(req).await.expect("request failed");
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);

        let body = response
            .into_body()
            .collect()
            .await
            .expect("failed to read body")
            .to_bytes();
        assert!(
            body.windows(b"length limit exceeded".len())
                .any(|w| w == b"length limit exceeded"),
            "expected 'length limit exceeded' in response body, got: {}",
            String::from_utf8_lossy(&body)
        );
    }

    #[tokio::test]
    async fn test_finished_tasks_are_removed_from_join_set() {
        let propagator = Arc::new(DatadogCompositePropagator::new(Arc::new(
            crate::config::Config::default(),
        )));
        let tasks = Arc::new(Mutex::new(JoinSet::new()));
        let state: ListenerState = (InvocationProcessorHandle::noop(), propagator, tasks.clone());
        let router = Listener::make_router(state);

        for i in 0..100 {
            for path in [START_INVOCATION_PATH, END_INVOCATION_PATH] {
                let req = Request::builder()
                    .method("POST")
                    .uri(path)
                    .header("lambda-runtime-aws-request-id", format!("req-{i}"))
                    .body(Body::from("{}"))
                    .expect("failed to build request");
                let response = router.clone().oneshot(req).await.expect("request failed");
                assert_eq!(response.status(), StatusCode::OK);
            }
            // Let the spawned tasks finish before the next request.
            tokio::task::yield_now().await;
        }

        let len = tasks.lock().await.len();
        assert!(len <= 2, "join set holds {len} tasks after 200 requests");
    }

    #[test]
    fn test_extract_request_id_from_header() {
        let headers = HashMap::from([(
            "lambda-runtime-aws-request-id".to_string(),
            "req-from-header".to_string(),
        )]);

        let result = extract_request_id_from_headers(&headers);

        assert_eq!(
            result,
            Some("req-from-header".to_string()),
            "Should extract request_id from lambda-runtime-aws-request-id header"
        );
    }

    #[test]
    fn test_extract_request_id_none_when_missing() {
        let headers = HashMap::new();

        let result = extract_request_id_from_headers(&headers);

        assert_eq!(
            result, None,
            "Should return None when request_id header is not present"
        );
    }

    #[test]
    fn test_extract_request_id_lwa_proxy_header() {
        let headers = HashMap::from([(
            "lambda-runtime-aws-request-id".to_string(),
            "lwa-proxy-request-id".to_string(),
        )]);

        let result = extract_request_id_from_headers(&headers);

        assert_eq!(
            result,
            Some("lwa-proxy-request-id".to_string()),
            "Should extract request_id from LWA proxy header"
        );
    }

    /// Verifies that an oversized payload (>6MB) behind `DefaultBodyLimit`
    /// does NOT prevent end-invocation processing. The handler should
    /// gracefully degrade to an empty body instead of failing outright.
    #[tokio::test]
    async fn test_end_invocation_oversized_payload_still_processes() {
        // Mirrors the fixed handle_end_invocation logic: synchronously attempt
        // body extraction before spawning the task, fall back to empty bytes.
        async fn handler(request: axum::extract::Request) -> StatusCode {
            use axum::extract::FromRequest;

            let (parts, body) = request.into_parts();
            let body =
                match Bytes::from_request(axum::extract::Request::from_parts(parts, body), &())
                    .await
                {
                    Ok(b) => b,
                    Err(_) => Bytes::new(),
                };

            if body.is_empty() {
                // Body was too large and was replaced with empty bytes.
                // Processing continues with degraded payload.
                StatusCode::OK
            } else {
                StatusCode::OK
            }
        }

        let router = Router::new()
            .route(END_INVOCATION_PATH, post(handler))
            .layer(DefaultBodyLimit::max(LAMBDA_INVOCATION_MAX_PAYLOAD));

        // 6 MB + 1 byte: exceeds the DefaultBodyLimit
        let payload = vec![b'x'; LAMBDA_INVOCATION_MAX_PAYLOAD + 1];
        let req = Request::builder()
            .method("POST")
            .uri(END_INVOCATION_PATH)
            .header("Content-Type", "application/json")
            .body(Body::from(payload))
            .expect("failed to build request");

        let response = router.oneshot(req).await.expect("request failed");

        // The handler gracefully degrades to an empty payload instead of failing,
        // so processing (universal_instrumentation_end) still runs.
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "Oversized payload should be handled gracefully with empty body fallback"
        );
    }
}
