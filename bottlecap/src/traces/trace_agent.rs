// Copyright 2023-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use axum::{
    Router,
    extract::{DefaultBodyLimit, Request, State},
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
    routing::{any, post},
};
use serde_json::json;
use std::collections::VecDeque;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::{
    Mutex,
    mpsc::{self, Receiver, Sender},
    oneshot,
};
use tokio_util::sync::CancellationToken;
use tower_http::limit::RequestBodyLimitLayer;
use tracing::{debug, error, warn};

use crate::traces::trace_processor::SendingTraceProcessor;
use crate::{
    appsec::processor::Processor as AppSecProcessor,
    config,
    http::{extract_request_body, handler_not_found},
    lifecycle::invocation::{
        context::ReparentingInfo, processor_service::InvocationProcessorHandle,
    },
    tags::{self, provider},
    traces::{
        INVOCATION_SPAN_RESOURCE,
        proxy_aggregator::{self, ProxyRequest},
        span_dedup::DedupKey,
        span_dedup_service::DedupHandle,
        stats_aggregator,
        stats_generator::StatsGenerator,
        stats_processor,
        trace_aggregator::SendDataBuilderInfo,
        trace_aggregator_service::AggregatorHandle,
        trace_processor,
    },
};
use libdd_common::http_common;
use libdd_trace_protobuf::pb;
use libdd_trace_utils::trace_utils::{self};

use crate::traces::stats_concentrator_service::{
    DEFAULT_PEER_TAG_KEYS, STATS_ELIGIBLE_SPAN_KINDS, StatsConcentratorHandle,
};

/// Default TCP port the trace agent listener binds to on 127.0.0.1.
pub const TRACE_AGENT_PORT: usize = 8126;
/// Listen backlog; the kernel caps it at `net.core.somaxconn`.
const LISTEN_BACKLOG: u32 = 1024;

// Agent endpoints
const V4_TRACE_ENDPOINT_PATH: &str = "/v0.4/traces";
const V5_TRACE_ENDPOINT_PATH: &str = "/v0.5/traces";
const STATS_ENDPOINT_PATH: &str = "/v0.6/stats";
const DSM_AGENT_PATH: &str = "/v0.1/pipeline_stats";
const PROFILING_ENDPOINT_PATH: &str = "/profiling/v1/input";
const LLM_OBS_EVAL_METRIC_ENDPOINT_PATH: &str = "/evp_proxy/v2/api/intake/llm-obs/v1/eval-metric";
const LLM_OBS_EVAL_METRIC_ENDPOINT_PATH_V2: &str =
    "/evp_proxy/v2/api/intake/llm-obs/v2/eval-metric";
const LLM_OBS_SPANS_ENDPOINT_PATH: &str = "/evp_proxy/v2/api/v2/llmobs";
// Agentless flag discovery and Java/Go LLM Obs find the EVP proxy by this base path
// in /info; dd-trace-java and dd-trace-go LLM Obs also need the trailing slash.
const EVP_PROXY_V2_BASE_PATH: &str = "/evp_proxy/v2/";
const FFE_FLAG_EVALUATION_ENDPOINT_PATH: &str = "/evp_proxy/v2/api/v2/flagevaluation";
const FFE_EXPOSURES_ENDPOINT_PATH: &str = "/evp_proxy/v2/api/v2/exposures";
const INFO_ENDPOINT_PATH: &str = "/info";
const V1_DEBUGGER_ENDPOINT_PATH: &str = "/debugger/v1/input";
const V2_DEBUGGER_ENDPOINT_PATH: &str = "/debugger/v2/input";
const DEBUGGER_DIAGNOSTICS_ENDPOINT_PATH: &str = "/debugger/v1/diagnostics";
const INSTRUMENTATION_ENDPOINT_PATH: &str = "/telemetry/proxy/api/v2/apmtelemetry";

// Intake endpoints
const DSM_INTAKE_PATH: &str = "/api/v0.1/pipeline_stats";
const LLM_OBS_SPANS_INTAKE_PATH: &str = "/api/v2/llmobs";
const FFE_FLAG_EVALUATION_INTAKE_PATH: &str = "/api/v2/flagevaluation";
const FFE_EXPOSURES_INTAKE_PATH: &str = "/api/v2/exposures";
const LLM_OBS_EVAL_METRIC_INTAKE_PATH: &str = "/api/intake/llm-obs/v1/eval-metric";
const LLM_OBS_EVAL_METRIC_INTAKE_PATH_V2: &str = "/api/intake/llm-obs/v2/eval-metric";
const PROFILING_INTAKE_PATH: &str = "/api/v2/profile";
const V1_DEBUGGER_LOGS_INTAKE_PATH: &str = "/api/v2/logs";
const V2_DEBUGGER_INTAKE_PATH: &str = "/api/v2/debugger";
const INSTRUMENTATION_INTAKE_PATH: &str = "/api/v2/apmtelemetry";

const TRACER_PAYLOAD_CHANNEL_BUFFER_SIZE: usize = 10;
const STATS_PAYLOAD_CHANNEL_BUFFER_SIZE: usize = 10;
const BARRIER_CHANNEL_BUFFER_SIZE: usize = 1;
pub const TRACE_REQUEST_BODY_LIMIT: usize = 50 * 1024 * 1024;
pub const DEFAULT_REQUEST_BODY_LIMIT: usize = 2 * 1024 * 1024;
/// Tracers send EVP batches of about 5 MiB at most; the Agent's EVP proxy accepts 10 MiB.
const EVP_PROXY_REQUEST_BODY_LIMIT: usize = 10 * 1024 * 1024;
/// Headers the EVP proxy forwards, the same list as the Datadog Agent's EVP proxy.
/// Any other header a client sends is dropped.
const EVP_PROXY_ALLOWED_HEADERS: [&str; 7] = [
    "Content-Type",
    "Accept-Encoding",
    "Content-Encoding",
    "User-Agent",
    "DD-CI-PROVIDER-NAME",
    "DD-EVP-ORIGIN",
    "DD-EVP-ORIGIN-VERSION",
];
pub const MAX_CONTENT_LENGTH: usize = 50 * 1024 * 1024;
const LAMBDA_LOAD_SPAN: &str = "aws.lambda.load";

#[derive(Clone)]
pub struct TraceState {
    pub config: Arc<config::Config>,
    pub trace_sender: Arc<trace_processor::SendingTraceProcessor>,
    pub invocation_processor_handle: InvocationProcessorHandle,
    pub tags_provider: Arc<provider::Provider>,
    pub span_deduper: DedupHandle,
}

#[derive(Clone)]
pub struct StatsState {
    pub stats_processor: Arc<dyn stats_processor::StatsProcessor + Send + Sync>,
    pub stats_tx: Sender<pb::ClientStatsPayload>,
}

#[derive(Clone)]
pub struct ProxyState {
    pub config: Arc<config::Config>,
    pub proxy_aggregator: Arc<Mutex<proxy_aggregator::Aggregator>>,
}

/// Extension seam for the [`TraceAgent`] HTTP router. Implementors receive
/// the fully-assembled production router and return it with any additional
/// routes merged in. Used to attach optional routes (for example, a
/// deterministic drain endpoint) without adding a dedicated field per
/// route to [`TraceAgent`].
///
/// Returning `Err` propagates out of [`TraceAgent::start_with_listener`]
/// (and [`TraceAgent::start`]), aborting the HTTP listener task. Note that
/// the production convenience entry point
/// [`crate::startup::start_trace_agent`] spawns `start_with_listener` and
/// only logs its error; the surrounding pipeline does not observe the
/// failure. Callers that need to react to startup errors must use
/// [`crate::startup::build_trace_agent`] and spawn the agent themselves.
///
/// Note that a path collision is not an `Err`: `Router::merge` panics when
/// both routers define the same path, so a colliding extension aborts the
/// process rather than returning an error through this trait.
///
/// Implementors that carry state must call `.with_state(...)` on their
/// sub-router before merging, because `Router::merge` requires both
/// routers to share the same state type.
///
/// Extension routes are merged *after* the per-router
/// `RequestBodyLimitLayer`s and sit under the outer
/// `DefaultBodyLimit::disable()`, so they have no request body limit at all.
/// An extension route that reads a body should layer its own
/// `RequestBodyLimitLayer` on its sub-router.
pub trait RouterExtension: Send + Sync {
    fn extend(&self, router: Router) -> Result<Router, Box<dyn std::error::Error + Send + Sync>>;

    /// Paths to list in `/info` so tracers and wrappers can detect them.
    /// Defaults to none.
    fn endpoints(&self) -> &'static [&'static str] {
        &[]
    }
}

/// Barrier over the forwarder tasks that move accepted payloads from the
/// request handlers into the trace and stats aggregators.
///
/// The handlers only `await` the hand-off into an intermediate channel, so a
/// request can return `200` while its payload is still queued. [`wait`]
/// returns once every payload enqueued before the call has reached its
/// aggregator, which makes a flush issued afterwards observe it.
///
/// Each forwarder acknowledges the barrier only when its payload channel is
/// empty. Sustained ingest can therefore keep [`wait`] pending indefinitely;
/// callers must let ingest go quiet or bound the wait with a timeout.
///
/// A forwarder task exits once its payload channel closes, which happens as
/// soon as the last payload sender is dropped: the [`TraceAgent`] itself holds
/// two of them, so it drops them when its listener task finishes. The barrier
/// therefore keeps a payload sender of its own for each forwarder, so any live
/// `IngestBarrier` keeps both forwarders running and an `Err` from [`wait`]
/// means a forwarder actually died rather than exited after draining.
///
/// [`wait`]: IngestBarrier::wait
#[derive(Clone, Debug)]
pub struct IngestBarrier {
    trace_tx: Sender<oneshot::Sender<()>>,
    stats_tx: Sender<oneshot::Sender<()>>,
    /// Keep-alives only; never sent on. See the note above.
    _trace_forwarder_keepalive: Sender<SendDataBuilderInfo>,
    _stats_forwarder_keepalive: Sender<pb::ClientStatsPayload>,
}

/// A forwarder task ended without acknowledging the barrier, so payloads its
/// handlers had already accepted never reached the aggregator.
#[derive(Debug, Clone, Copy, thiserror::Error)]
#[error("ingest forwarder stopped before draining accepted payloads")]
pub struct IngestBarrierError;

/// Drives a forwarder task: moves payloads from `rx` into `on_payload`, and
/// acknowledges [`IngestBarrier`] requests on iterations where `rx` is empty.
/// Exits when `rx` closes or `on_payload` reports the payload was lost.
async fn run_forwarder<T, F, Fut>(
    mut rx: Receiver<T>,
    mut barrier_rx: Receiver<oneshot::Sender<()>>,
    mut on_payload: F,
) where
    F: FnMut(T) -> Fut,
    Fut: Future<Output = bool>,
{
    loop {
        tokio::select! {
            biased;
            payload = rx.recv() => {
                let Some(payload) = payload else { break };
                if !on_payload(payload).await {
                    break;
                }
            }
            // Reached only on an iteration where the payload channel is
            // empty, so everything queued before the barrier request is
            // already in the aggregator. See [`IngestBarrier`].
            Some(ack) = barrier_rx.recv() => {
                let _ = ack.send(());
            }
        }
    }
}

impl IngestBarrier {
    pub async fn wait(&self) -> Result<(), IngestBarrierError> {
        tokio::try_join!(
            Self::wait_for(&self.trace_tx),
            Self::wait_for(&self.stats_tx)
        )?;
        Ok(())
    }

    /// Each forwarder task selects on its payload channel before its barrier
    /// channel, so an acknowledgement can only be sent on an iteration where
    /// the payload channel was empty.
    async fn wait_for(tx: &Sender<oneshot::Sender<()>>) -> Result<(), IngestBarrierError> {
        let (ack_tx, ack_rx) = oneshot::channel();
        // Both a closed channel and a dropped acknowledgement mean the
        // forwarder task is gone. Anything still queued ahead of it is lost,
        // not drained, so this is a failure rather than an early success.
        tx.send(ack_tx).await.map_err(|_| IngestBarrierError)?;
        ack_rx.await.map_err(|_| IngestBarrierError)
    }
}

pub struct TraceAgent {
    pub config: Arc<config::Config>,
    pub trace_processor: Arc<dyn trace_processor::TraceProcessor + Send + Sync>,
    pub stats_aggregator: Arc<Mutex<stats_aggregator::StatsAggregator>>,
    pub stats_processor: Arc<dyn stats_processor::StatsProcessor + Send + Sync>,
    pub proxy_aggregator: Arc<Mutex<proxy_aggregator::Aggregator>>,
    pub tags_provider: Arc<provider::Provider>,
    invocation_processor_handle: InvocationProcessorHandle,
    appsec_processor: Option<Arc<Mutex<AppSecProcessor>>>,
    shutdown_token: CancellationToken,
    tx: Sender<SendDataBuilderInfo>,
    stats_tx: Sender<pb::ClientStatsPayload>,
    ingest_barrier: IngestBarrier,
    stats_concentrator: StatsConcentratorHandle,
    span_deduper: DedupHandle,
    /// Applied in order. See [`TraceAgent::with_router_extension`].
    router_extensions: Vec<Arc<dyn RouterExtension>>,
    /// `None` when the caller wants the default port. See
    /// [`TraceAgent::with_receiver_port`].
    receiver_port: Option<u16>,
}

#[derive(Clone, Copy)]
pub enum ApiVersion {
    V04,
    V05,
}

impl TraceAgent {
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: Arc<config::Config>,
        aggregator_handle: AggregatorHandle,
        trace_processor: Arc<dyn trace_processor::TraceProcessor + Send + Sync>,
        stats_aggregator: Arc<Mutex<stats_aggregator::StatsAggregator>>,
        stats_processor: Arc<dyn stats_processor::StatsProcessor + Send + Sync>,
        proxy_aggregator: Arc<Mutex<proxy_aggregator::Aggregator>>,
        invocation_processor_handle: InvocationProcessorHandle,
        appsec_processor: Option<Arc<Mutex<AppSecProcessor>>>,
        tags_provider: Arc<provider::Provider>,
        stats_concentrator: StatsConcentratorHandle,
        span_deduper: DedupHandle,
    ) -> TraceAgent {
        // Set up a channel to send processed traces to our trace aggregator. tx is passed through each
        // endpoint_handler to the trace processor, which uses it to send de-serialized
        // processed trace payloads to our trace aggregator.
        let (trace_tx, trace_rx): (Sender<SendDataBuilderInfo>, Receiver<SendDataBuilderInfo>) =
            mpsc::channel(TRACER_PAYLOAD_CHANNEL_BUFFER_SIZE);
        let (trace_barrier_tx, trace_barrier_rx) =
            mpsc::channel::<oneshot::Sender<()>>(BARRIER_CHANNEL_BUFFER_SIZE);

        // Start the trace aggregator, which receives and buffers trace payloads to be consumed by the trace flusher.
        tokio::spawn(run_forwarder(
            trace_rx,
            trace_barrier_rx,
            move |tracer_payload_info| {
                // An error here means the aggregator task is gone and the
                // payload is lost. Stop the forwarder so a pending barrier
                // reports the loss via IngestBarrierError instead of
                // acknowledging a flush that would silently drop payloads.
                let forwarded = if aggregator_handle
                    .insert_payload(tracer_payload_info)
                    .is_err()
                {
                    error!("TRACE_AGENT | Aggregator stopped, dropping trace forwarder");
                    false
                } else {
                    true
                };
                std::future::ready(forwarded)
            },
        ));

        // Set up a channel to send processed stats to our stats aggregator.
        let (stats_tx, stats_rx): (
            Sender<pb::ClientStatsPayload>,
            Receiver<pb::ClientStatsPayload>,
        ) = mpsc::channel(STATS_PAYLOAD_CHANNEL_BUFFER_SIZE);
        let (stats_barrier_tx, stats_barrier_rx) =
            mpsc::channel::<oneshot::Sender<()>>(BARRIER_CHANNEL_BUFFER_SIZE);

        // Start the stats aggregator, which receives and buffers stats payloads to be consumed by the stats flusher.
        let stats_aggregator_task = stats_aggregator.clone();
        tokio::spawn(run_forwarder(
            stats_rx,
            stats_barrier_rx,
            move |stats_payload| {
                let stats_aggregator_task = stats_aggregator_task.clone();
                async move {
                    stats_aggregator_task.lock().await.add(stats_payload);
                    true
                }
            },
        ));

        TraceAgent {
            config: config.clone(),
            trace_processor,
            stats_aggregator,
            stats_processor,
            proxy_aggregator,
            invocation_processor_handle,
            appsec_processor,
            tags_provider,
            ingest_barrier: IngestBarrier {
                trace_tx: trace_barrier_tx,
                stats_tx: stats_barrier_tx,
                _trace_forwarder_keepalive: trace_tx.clone(),
                _stats_forwarder_keepalive: stats_tx.clone(),
            },
            tx: trace_tx,
            stats_tx,
            shutdown_token: CancellationToken::new(),
            stats_concentrator,
            span_deduper,
            router_extensions: Vec::new(),
            receiver_port: None,
        }
    }

    /// Adds a [`RouterExtension`] that will be applied to the
    /// fully-assembled production router before the outer fallback and
    /// body-limit layers. Extensions apply in the order they were added.
    /// Without this call, the agent exposes only its production routes.
    #[must_use]
    pub fn with_router_extension(mut self, extension: Arc<dyn RouterExtension>) -> Self {
        self.router_extensions.push(extension);
        self
    }

    /// Overrides the listener port, which defaults to [`TRACE_AGENT_PORT`]
    /// (8126). For the test-mode binary, which maps `DD_APM_RECEIVER_PORT`
    /// to this setting; production callers must keep the default.
    #[must_use]
    pub fn with_receiver_port(mut self, port: u16) -> Self {
        self.receiver_port = Some(port);
        self
    }

    /// Binds the trace agent's listening socket on `port`, or
    /// [`TRACE_AGENT_PORT`] when `None`. Connections are accepted (and queued)
    /// from here on, before the agent serves.
    ///
    /// The extension calls this before it registers: Lambda starts the runtime
    /// once every extension has registered, and tracers probe `/info` early in
    /// their init, so the socket must already accept connections by then.
    ///
    /// Sets `SO_REUSEADDR` like `tokio::net::TcpListener::bind`. Must run
    /// inside the tokio runtime.
    pub fn bind_listener(port: Option<u16>) -> std::io::Result<tokio::net::TcpListener> {
        let port =
            port.unwrap_or(u16::try_from(TRACE_AGENT_PORT).expect("TRACE_AGENT_PORT is too large"));
        let socket = tokio::net::TcpSocket::new_v4()?;
        socket.set_reuseaddr(true)?;
        socket.bind(SocketAddr::from(([127, 0, 0, 1], port)))?;
        let listener = socket.listen(LISTEN_BACKLOG)?;
        debug!(
            "TRACE AGENT | Listening on port {}",
            listener.local_addr()?.port()
        );
        Ok(listener)
    }

    pub async fn start(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let listener = Self::bind_listener(self.receiver_port)?;
        self.start_with_listener(listener).await
    }

    /// Serves on a listener from [`TraceAgent::bind_listener`].
    #[allow(clippy::cast_possible_truncation)]
    pub async fn start_with_listener(
        &self,
        listener: tokio::net::TcpListener,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let now = Instant::now();

        let router = self.make_router()?;

        debug!(
            "TRACE AGENT | Time taken to build the router: {} ms",
            now.elapsed().as_millis()
        );

        let shutdown_token_clone = self.shutdown_token.clone();
        axum::serve(listener, router)
            .with_graceful_shutdown(Self::graceful_shutdown(shutdown_token_clone))
            .await?;

        Ok(())
    }

    /// Builds the production router. The stats endpoint is always wired to
    /// `self.stats_tx`, the channel [`IngestBarrier`] drains; routing it
    /// anywhere else would silently take `/v0.6/stats` out of the barrier's
    /// coverage.
    fn make_router(&self) -> Result<Router, Box<dyn std::error::Error + Send + Sync>> {
        let stats_tx = self.stats_tx.clone();
        let stats_generator = Arc::new(StatsGenerator::new(self.stats_concentrator.clone()));
        let trace_state = TraceState {
            config: Arc::clone(&self.config),
            trace_sender: Arc::new(SendingTraceProcessor {
                appsec: self.appsec_processor.clone(),
                processor: Arc::clone(&self.trace_processor),
                trace_tx: self.tx.clone(),
                stats_generator,
            }),
            invocation_processor_handle: self.invocation_processor_handle.clone(),
            tags_provider: Arc::clone(&self.tags_provider),
            span_deduper: self.span_deduper.clone(),
        };

        let stats_state = StatsState {
            stats_processor: Arc::clone(&self.stats_processor),
            stats_tx,
        };

        let proxy_state = ProxyState {
            config: Arc::clone(&self.config),
            proxy_aggregator: Arc::clone(&self.proxy_aggregator),
        };

        let trace_router = Router::new()
            .route(
                V4_TRACE_ENDPOINT_PATH,
                post(Self::v04_traces).put(Self::v04_traces),
            )
            .route(
                V5_TRACE_ENDPOINT_PATH,
                post(Self::v05_traces).put(Self::v05_traces),
            )
            .layer(RequestBodyLimitLayer::new(TRACE_REQUEST_BODY_LIMIT))
            .with_state(trace_state);

        let stats_router = Router::new()
            .route(STATS_ENDPOINT_PATH, post(Self::stats).put(Self::stats))
            .layer(RequestBodyLimitLayer::new(DEFAULT_REQUEST_BODY_LIMIT))
            .with_state(stats_state);

        let proxy_router = Router::new()
            .route(DSM_AGENT_PATH, post(Self::dsm_proxy))
            .route(PROFILING_ENDPOINT_PATH, post(Self::profiling_proxy))
            .route(V1_DEBUGGER_ENDPOINT_PATH, post(Self::debugger_logs_proxy))
            .route(V2_DEBUGGER_ENDPOINT_PATH, post(Self::debugger_intake_proxy))
            .route(
                DEBUGGER_DIAGNOSTICS_ENDPOINT_PATH,
                post(Self::debugger_intake_proxy),
            )
            .route(
                INSTRUMENTATION_ENDPOINT_PATH,
                post(Self::instrumentation_proxy),
            )
            .layer(RequestBodyLimitLayer::new(DEFAULT_REQUEST_BODY_LIMIT))
            .with_state(proxy_state.clone());

        let evp_proxy_router = Router::new()
            .route(
                LLM_OBS_EVAL_METRIC_ENDPOINT_PATH,
                post(Self::llm_obs_eval_metric_proxy),
            )
            .route(
                LLM_OBS_EVAL_METRIC_ENDPOINT_PATH_V2,
                post(Self::llm_obs_eval_metric_proxy_v2),
            )
            .route(LLM_OBS_SPANS_ENDPOINT_PATH, post(Self::llm_obs_spans_proxy))
            .route(
                FFE_FLAG_EVALUATION_ENDPOINT_PATH,
                post(Self::ffe_flag_evaluation_proxy),
            )
            .route(FFE_EXPOSURES_ENDPOINT_PATH, post(Self::ffe_exposures_proxy))
            // Inside the body limit, so that layer still sees `Content-Length`.
            .layer(middleware::map_request(keep_evp_allowed_headers))
            .layer(RequestBodyLimitLayer::new(EVP_PROXY_REQUEST_BODY_LIMIT))
            .with_state(proxy_state);

        let extension_endpoints: Vec<&'static str> = self
            .router_extensions
            .iter()
            .flat_map(|extension| extension.endpoints().iter().copied())
            .collect();
        let info_router = Router::new().route(
            INFO_ENDPOINT_PATH,
            any(move || Self::info(extension_endpoints.clone())),
        );

        let mut router = Router::new()
            .merge(trace_router)
            .merge(stats_router)
            .merge(proxy_router)
            .merge(evp_proxy_router)
            .merge(info_router);

        for extension in &self.router_extensions {
            router = extension.extend(router)?;
        }

        Ok(router
            .fallback(handler_not_found)
            // Disable the default body limit so we can use our own limit
            .layer(DefaultBodyLimit::disable()))
    }

    async fn graceful_shutdown(shutdown_token: CancellationToken) {
        shutdown_token.cancelled().await;
        debug!("TRACE_AGENT | Shutdown signal received, shutting down");
    }

    async fn v04_traces(State(state): State<TraceState>, request: Request) -> Response {
        Self::handle_traces(
            state.config,
            request,
            state.trace_sender,
            state.invocation_processor_handle,
            state.tags_provider,
            state.span_deduper,
            ApiVersion::V04,
        )
        .await
    }

    async fn v05_traces(State(state): State<TraceState>, request: Request) -> Response {
        Self::handle_traces(
            state.config,
            request,
            state.trace_sender,
            state.invocation_processor_handle,
            state.tags_provider,
            state.span_deduper,
            ApiVersion::V05,
        )
        .await
    }

    async fn stats(State(state): State<StatsState>, request: Request) -> Response {
        match state
            .stats_processor
            .process_stats(request, state.stats_tx)
            .await
        {
            Ok(result) => result.into_response(),
            Err(err) => error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Error processing trace stats: {err}"),
            ),
        }
    }

    async fn dsm_proxy(State(state): State<ProxyState>, request: Request) -> Response {
        Self::handle_proxy(
            state.config,
            state.proxy_aggregator,
            request,
            "trace.agent",
            DSM_INTAKE_PATH,
            "DSM",
        )
        .await
    }

    async fn profiling_proxy(State(state): State<ProxyState>, request: Request) -> Response {
        Self::handle_proxy(
            state.config,
            state.proxy_aggregator,
            request,
            "intake.profile",
            PROFILING_INTAKE_PATH,
            "profiling",
        )
        .await
    }

    async fn llm_obs_eval_metric_proxy(
        State(state): State<ProxyState>,
        request: Request,
    ) -> Response {
        Self::handle_proxy(
            state.config,
            state.proxy_aggregator,
            request,
            "api",
            LLM_OBS_EVAL_METRIC_INTAKE_PATH,
            "llm_obs_eval_metric",
        )
        .await
    }

    async fn llm_obs_eval_metric_proxy_v2(
        State(state): State<ProxyState>,
        request: Request,
    ) -> Response {
        Self::handle_proxy(
            state.config,
            state.proxy_aggregator,
            request,
            "api",
            LLM_OBS_EVAL_METRIC_INTAKE_PATH_V2,
            "llm_obs_eval_metric",
        )
        .await
    }

    async fn llm_obs_spans_proxy(State(state): State<ProxyState>, request: Request) -> Response {
        Self::handle_proxy(
            state.config,
            state.proxy_aggregator,
            request,
            "llmobs-intake",
            LLM_OBS_SPANS_INTAKE_PATH,
            "llm_obs_spans",
        )
        .await
    }

    async fn ffe_flag_evaluation_proxy(
        State(state): State<ProxyState>,
        request: Request,
    ) -> Response {
        Self::handle_proxy(
            state.config,
            state.proxy_aggregator,
            request,
            "event-platform-intake",
            FFE_FLAG_EVALUATION_INTAKE_PATH,
            "ffe_flag_evaluation",
        )
        .await
    }

    async fn ffe_exposures_proxy(State(state): State<ProxyState>, request: Request) -> Response {
        Self::handle_proxy(
            state.config,
            state.proxy_aggregator,
            request,
            "event-platform-intake",
            FFE_EXPOSURES_INTAKE_PATH,
            "ffe_exposures",
        )
        .await
    }

    // Used for `/debugger/v1/input` in Exception Replay
    async fn debugger_logs_proxy(State(state): State<ProxyState>, request: Request) -> Response {
        Self::handle_proxy(
            state.config,
            state.proxy_aggregator,
            request,
            "http-intake.logs",
            V1_DEBUGGER_LOGS_INTAKE_PATH,
            "debugger_logs",
        )
        .await
    }

    // Used for `/debugger/v1/diagnostics` and `/debugger/v2/input` in Exception Replay
    async fn debugger_intake_proxy(State(state): State<ProxyState>, request: Request) -> Response {
        Self::handle_proxy(
            state.config,
            state.proxy_aggregator,
            request,
            "debugger-intake",
            V2_DEBUGGER_INTAKE_PATH,
            "debugger",
        )
        .await
    }

    async fn instrumentation_proxy(State(state): State<ProxyState>, request: Request) -> Response {
        Self::handle_proxy(
            state.config,
            state.proxy_aggregator,
            request,
            "instrumentation-telemetry-intake",
            INSTRUMENTATION_INTAKE_PATH,
            "instrumentation",
        )
        .await
    }

    #[allow(clippy::unused_async)]
    async fn info(extension_endpoints: Vec<&'static str>) -> Response {
        let mut endpoints = vec![
            V4_TRACE_ENDPOINT_PATH,
            V5_TRACE_ENDPOINT_PATH,
            STATS_ENDPOINT_PATH,
            DSM_AGENT_PATH,
            PROFILING_ENDPOINT_PATH,
            INFO_ENDPOINT_PATH,
            LLM_OBS_EVAL_METRIC_ENDPOINT_PATH,
            LLM_OBS_EVAL_METRIC_ENDPOINT_PATH_V2,
            LLM_OBS_SPANS_ENDPOINT_PATH,
            EVP_PROXY_V2_BASE_PATH,
            FFE_FLAG_EVALUATION_ENDPOINT_PATH,
            FFE_EXPOSURES_ENDPOINT_PATH,
            V1_DEBUGGER_ENDPOINT_PATH,
            V2_DEBUGGER_ENDPOINT_PATH,
            DEBUGGER_DIAGNOSTICS_ENDPOINT_PATH,
        ];
        // Only advertised when the route is registered, so tracers and wrappers can detect it.
        endpoints.extend(extension_endpoints);
        let response_json = json!(
            {
                "endpoints": endpoints,
                // Agentless flag discovery needs both origin headers listed before it
                // uses the local route.
                "evp_proxy_allowed_headers": EVP_PROXY_ALLOWED_HEADERS,
                "client_drop_p0s": false,
                // Tracers that compute stats client-side read these, so their stats use the
                // same span kinds and peer tags as the Datadog Agent and the extension.
                "span_kinds_stats_computed": STATS_ELIGIBLE_SPAN_KINDS,
                "peer_tags": DEFAULT_PEER_TAG_KEYS,
            }
        );
        (StatusCode::OK, response_json.to_string()).into_response()
    }

    #[allow(clippy::too_many_arguments)]
    #[allow(clippy::too_many_lines)]
    async fn handle_traces(
        config: Arc<config::Config>,
        request: Request,
        trace_sender: Arc<SendingTraceProcessor>,
        invocation_processor_handle: InvocationProcessorHandle,
        tags_provider: Arc<provider::Provider>,
        deduper: DedupHandle,
        version: ApiVersion,
    ) -> Response {
        let start = Instant::now();
        let (parts, body) = match extract_request_body(request).await {
            Ok(r) => r,
            Err(e) => {
                // Using DEBUG level because this is usually the tracer connection closing mid-transfer when the
                // sandbox freezes, which is not actionable.
                return debug_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("TRACE_AGENT | handle_traces | Error extracting request body: {e}"),
                );
            }
        };

        if let Some(content_length) = parts
            .headers
            .get("content-length")
            .and_then(|h| h.to_str().ok())
            .and_then(|h| h.parse::<usize>().ok())
            .filter(|l| *l > MAX_CONTENT_LENGTH)
        {
            return error_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                format!(
                    "Content-Length {content_length} exceeds maximum allowed size {MAX_CONTENT_LENGTH}"
                ),
            );
        }

        let tracer_header_tags: trace_utils::TracerHeaderTags<'_> = (&parts.headers).into();

        let (body_size, mut traces): (usize, Vec<Vec<pb::Span>>) = match version {
            ApiVersion::V04 => {
                match trace_utils::get_traces_from_request_body(http_common::Body::from_bytes(body))
                    .await
                {
                    Ok(result) => result,
                    Err(err) => {
                        return error_response(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            format!("Error deserializing trace from request body: {err}"),
                        );
                    }
                }
            }
            ApiVersion::V05 => match trace_utils::get_v05_traces_from_request_body(
                http_common::Body::from_bytes(body),
            )
            .await
            {
                Ok(result) => result,
                Err(err) => {
                    return error_response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("Error deserializing trace from request body: {err}"),
                    );
                }
            },
        };

        let mut reparenting_info = match invocation_processor_handle.get_reparenting_info().await {
            Ok(info) => info,
            Err(e) => {
                error!("Failed to get reparenting info: {e}");
                VecDeque::new()
            }
        };

        for chunk in &mut traces {
            let original_chunk = std::mem::take(chunk);
            for mut span in original_chunk {
                // Check for duplicates
                let key = DedupKey::new(span.trace_id, span.span_id);
                let should_keep = match deduper
                    .check_and_add(key, config.ext.span_dedup_timeout)
                    .await
                {
                    Ok(should_keep) => {
                        if !should_keep {
                            debug!(
                                "Dropping duplicate span with trace_id: {}, span_id: {}",
                                span.trace_id, span.span_id
                            );
                        }
                        should_keep
                    }
                    Err(e) => {
                        // Not using warn or error level to avoid confusion for customers.
                        // No action is needed on customer side.
                        debug!("Failed to check span in deduper, keeping span: {e}");
                        true
                    }
                };

                if !should_keep {
                    continue;
                }

                // If the aws.lambda.load span is found, we're in Python or Node.
                // We need to update the trace ID of the cold start span, reparent the `aws.lambda.load`
                // span to the cold start span, and eventually send the cold start span.
                if span.name == LAMBDA_LOAD_SPAN {
                    match invocation_processor_handle
                        .set_cold_start_span_trace_id(span.trace_id)
                        .await
                    {
                        Ok(Some(cold_start_span_id)) => {
                            span.parent_id = cold_start_span_id;
                        }
                        Ok(None) => {}
                        Err(e) => {
                            error!("Failed to set cold start span trace ID: {e}");
                        }
                    }
                }

                if span.resource == INVOCATION_SPAN_RESOURCE
                    && let Err(e) = invocation_processor_handle
                        .add_tracer_span(
                            span.clone(),
                            tracer_header_tags.generic.client_computed_stats,
                        )
                        .await
                {
                    error!("Failed to add tracer span to processor: {}", e);
                }

                if span.name == "aws.lambda"
                    && let (Some(request_id), Some(execution_id), Some(execution_name)) = (
                        span.meta.get(tags::lambda::tags::REQUEST_ID_KEY),
                        span.meta.get(tags::lambda::tags::DURABLE_EXECUTION_ID_KEY),
                        span.meta
                            .get(tags::lambda::tags::DURABLE_EXECUTION_NAME_KEY),
                    )
                {
                    let first_invocation = span
                        .meta
                        .get(tags::lambda::tags::DURABLE_FUNCTION_FIRST_INVOCATION_KEY)
                        .map(|v| v == "true");
                    let execution_status = span
                        .meta
                        .get(tags::lambda::tags::DURABLE_FUNCTION_EXECUTION_STATUS_KEY)
                        .cloned();
                    if let Err(e) = invocation_processor_handle
                        .forward_durable_context(
                            request_id.clone(),
                            execution_id.clone(),
                            execution_name.clone(),
                            first_invocation,
                            execution_status,
                        )
                        .await
                    {
                        error!("Failed to forward durable context to processor: {e}");
                    }
                }

                handle_reparenting(&mut reparenting_info, &mut span);

                // Keep the span
                chunk.push(span);
            }
        }

        // Remove empty chunks
        traces.retain(|chunk| !chunk.is_empty());

        match invocation_processor_handle
            .update_reparenting(reparenting_info)
            .await
        {
            Ok(contexts_to_send) => {
                for ctx_to_send in contexts_to_send {
                    debug!("Invocation span is now ready. Sending: {ctx_to_send:?}");
                    if let Err(e) = invocation_processor_handle
                        .send_ctx_spans(&tags_provider, &trace_sender, ctx_to_send)
                        .await
                    {
                        error!("Failed to send context spans to processor: {}", e);
                    }
                }
            }
            Err(e) => {
                error!("Failed to update reparenting: {e}");
            }
        }

        if let Err(err) = trace_sender
            .send_processed_traces(
                config,
                tags_provider,
                tracer_header_tags,
                traces,
                body_size,
                None,
            )
            .await
        {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Error sending traces to the trace aggregator: {err:?}"),
            );
        }

        debug!(
            "TRACE_AGENT | Processing traces took: {} ms",
            start.elapsed().as_millis()
        );

        success_response("Successfully buffered traces to be aggregated.")
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_proxy(
        config: Arc<config::Config>,
        proxy_aggregator: Arc<Mutex<proxy_aggregator::Aggregator>>,
        request: Request,
        backend_domain: &str,
        backend_path: &str,
        context: &str,
    ) -> Response {
        debug!("TRACE_AGENT | Proxied request for {context}");
        let (parts, body) = match extract_request_body(request).await {
            Ok(r) => r,
            Err(e) => {
                return warn_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("TRACE_AGENT | handle_proxy | Error extracting request body: {e}"),
                );
            }
        };

        let target_url = format!("https://{}.{}{}", backend_domain, config.site, backend_path);
        let proxy_request = ProxyRequest {
            headers: parts.headers,
            body,
            target_url,
        };

        let mut proxy_aggregator = proxy_aggregator.lock().await;
        proxy_aggregator.add(proxy_request);

        (
            StatusCode::OK,
            format!("Acknowledged request for {context}"),
        )
            .into_response()
    }

    #[must_use]
    pub fn get_sender_copy(&self) -> Sender<SendDataBuilderInfo> {
        self.tx.clone()
    }

    #[must_use]
    pub fn shutdown_token(&self) -> CancellationToken {
        self.shutdown_token.clone()
    }

    /// Barrier over the trace and stats forwarder tasks. Await it before a
    /// flush to make that flush observe every payload accepted so far.
    #[must_use]
    pub fn ingest_barrier(&self) -> IngestBarrier {
        self.ingest_barrier.clone()
    }
}

/// Drops every header not in [`EVP_PROXY_ALLOWED_HEADERS`].
async fn keep_evp_allowed_headers(mut request: Request) -> Request {
    let headers = request.headers_mut();
    *headers = headers
        .iter()
        .filter(|(name, _)| {
            EVP_PROXY_ALLOWED_HEADERS
                .iter()
                .any(|allowed| name.as_str().eq_ignore_ascii_case(allowed))
        })
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    request
}

fn handle_reparenting(reparenting_info: &mut VecDeque<ReparentingInfo>, span: &mut pb::Span) {
    for rep_info in reparenting_info {
        if rep_info.needs_trace_id {
            rep_info.guessed_trace_id = span.trace_id;
            rep_info.needs_trace_id = false;
            debug!(
                "Guessed trace ID: {} for reparenting {rep_info:?}",
                span.trace_id
            );
        }
        if span.trace_id == rep_info.guessed_trace_id
            && span.parent_id == rep_info.parent_id_to_reparent
        {
            debug!(
                "Reparenting span {} with parent id {}",
                span.span_id, rep_info.invocation_span_id
            );
            span.parent_id = rep_info.invocation_span_id;
        }
    }
}

fn error_response<E: std::fmt::Display>(status: StatusCode, error: E) -> Response {
    error!("{}", error);
    (status, error.to_string()).into_response()
}

/// Like [`error_response`], but logs at WARN level. Use when the failure is caused by an
/// external event (e.g. client disconnected) rather than a bug in the extension itself.
fn warn_response<E: std::fmt::Display>(status: StatusCode, error: E) -> Response {
    warn!("{}", error);
    (status, error.to_string()).into_response()
}

/// Like [`error_response`], but logs at DEBUG level. Use for expected external events
/// (e.g. client disconnected mid-request) that are too noisy even at WARN.
fn debug_response<E: std::fmt::Display>(status: StatusCode, error: E) -> Response {
    debug!("{}", error);
    (status, error.to_string()).into_response()
}

fn success_response(message: &str) -> Response {
    debug!("{}", message);
    (StatusCode::OK, json!({"rate_by_service": {}}).to_string()).into_response()
}

#[cfg(test)]
mod tests {
    //! Behavioral coverage for the `libdatadog` bump (`db05e1f` -> `48da0d8`), which pulls in
    //! [`DataDog/libdatadog#2071`](https://github.com/DataDog/libdatadog/pull/2071). That PR makes
    //! `From<&HeaderMap> for TracerHeaderTags` parse the `datadog-client-computed-stats` and
    //! `datadog-client-computed-top-level` headers with the Go trace-agent's `isHeaderTrue` rule:
    //! empty -> false; the false-like values `strconv.ParseBool` recognizes
    //! (`0`, `f`, `F`, `FALSE`, `False`, `false`) -> false; every other non-empty value
    //! (including unparseable ones like `"yes"`) -> true. These tests pin that parsing at the
    //! `(&headers).into()` boundary `handle_traces` uses (see `trace_agent.rs:506`); on the
    //! pre-bump rev they would fail (falsey strings used to resolve to `true`, and presence alone
    //! set `top_level`), so they give the dep bump its missing behavioral coverage.
    //!
    //! The `client_computed_stats` bool pinned here is what APMSVLS-487
    //! (`lpimentel/respect-client-computed-stats`) consumes.

    use super::*;
    use crate::{
        LAMBDA_RUNTIME_SLUG, config,
        traces::{
            passthrough::{FLAG_CONFIG_PATH, Passthrough},
            span_dedup_service::DedupService,
            stats_concentrator_service::StatsConcentratorService,
            trace_aggregator::OwnedTracerHeaderTags,
            trace_aggregator_service::AggregatorService,
        },
    };
    use axum::body::Body;
    use axum::http::{HeaderMap, HeaderName, HeaderValue, Request};
    use dogstatsd::api_key::ApiKeyFactory;
    use libdd_common::Endpoint;
    use libdd_trace_obfuscation::obfuscation_config::ObfuscationConfig;
    use libdd_trace_utils::{
        send_data::SendDataBuilder, trace_utils::TracerHeaderTags,
        tracer_payload::TracerPayloadCollection,
    };
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tower::ServiceExt;

    /// Build a `HeaderMap` with `name: value` (or no header when `value` is `None`), convert it the
    /// same way `handle_traces` does, and return `(client_computed_stats, client_computed_top_level)`.
    fn parse(name: &str, value: Option<&str>) -> (bool, bool) {
        let mut headers = HeaderMap::new();
        if let Some(v) = value {
            headers.insert(
                HeaderName::from_bytes(name.as_bytes()).expect("valid header name"),
                HeaderValue::from_str(v).expect("valid header value"),
            );
        }
        let tags: TracerHeaderTags<'_> = (&headers).into();
        (
            tags.generic.client_computed_stats,
            tags.generic.client_computed_top_level,
        )
    }

    fn parse_stats(value: Option<&str>) -> bool {
        parse("datadog-client-computed-stats", value).0
    }

    fn parse_top_level(value: Option<&str>) -> bool {
        parse("datadog-client-computed-top-level", value).1
    }

    #[test]
    fn truthy_values_trigger_the_fix_on_every_runtime() {
        // Cross-runtime header values: ".NET/Java/PHP/Python" -> "true", "JS/Ruby/C++" -> "yes",
        // "Go" -> "t", plus a canonical "1". All non-empty/non-falsey -> the fix must trigger.
        for value in ["true", "yes", "t", "1"] {
            assert!(
                parse_stats(Some(value)),
                "expected client_computed_stats == true for {value:?}"
            );
        }
    }

    #[test]
    fn absent_or_empty_does_not_trigger_the_fix() {
        assert!(!parse_stats(None), "absent header must be false");
        assert!(!parse_stats(Some("")), "empty-present header must be false");
    }

    #[test]
    fn falsey_strings_parse_as_false_go_agent_aligned() {
        // Post-bump (libdatadog#2071): `client_computed_stats` follows the Go trace-agent's
        // `isHeaderTrue`/`ParseBool` rule, so the false-like literals resolve to `false`.
        // (Pre-bump rev db05e1f parsed these as `!value.is_empty()` -> `true`; this test would
        // have failed there, which is exactly the behavior change the bump introduces.)
        for value in ["false", "0", "f", "F", "FALSE", "False"] {
            assert!(
                !parse_stats(Some(value)),
                "expected client_computed_stats == false for {value:?} (libdatadog#2071)"
            );
        }
    }

    #[test]
    fn top_level_no_longer_set_by_presence_alone() {
        // libdatadog#2071 also fixes `client_computed_top_level`, which previously was `true`
        // whenever the header was merely *present* (even empty or falsey). Now it follows the
        // same Go-agent rule as `stats`.
        assert!(!parse_top_level(None), "absent must be false");
        assert!(
            !parse_top_level(Some("")),
            "empty-present must be false (was true pre-bump)"
        );
        assert!(
            !parse_top_level(Some("false")),
            "\"false\" must be false (was true pre-bump)"
        );
        for value in ["true", "yes", "t", "1"] {
            assert!(
                parse_top_level(Some(value)),
                "expected client_computed_top_level == true for {value:?}"
            );
        }
    }

    /// Test extension that records how many times its route was hit.
    struct SpyExtension {
        hits: Arc<AtomicUsize>,
    }

    impl RouterExtension for SpyExtension {
        fn extend(
            &self,
            router: Router,
        ) -> Result<Router, Box<dyn std::error::Error + Send + Sync>> {
            Ok(router.merge(
                Router::new()
                    .route(
                        "/spy",
                        post(|State(hits): State<Arc<AtomicUsize>>| async move {
                            hits.fetch_add(1, Ordering::SeqCst);
                            StatusCode::NO_CONTENT
                        }),
                    )
                    .with_state(Arc::clone(&self.hits)),
            ))
        }
    }

    /// Test extension that always fails, used to assert that `make_router`
    /// surfaces extension errors instead of swallowing them.
    struct FailingExtension;

    impl RouterExtension for FailingExtension {
        fn extend(
            &self,
            _router: Router,
        ) -> Result<Router, Box<dyn std::error::Error + Send + Sync>> {
            Err("extension failed during make_router".into())
        }
    }

    fn build_test_agent() -> TraceAgent {
        build_test_agent_with_aggregator().0
    }

    fn build_test_agent_with_aggregator() -> (TraceAgent, AggregatorHandle) {
        let config = Arc::new(config::Config::default());
        let (concentrator_svc, concentrator) = StatsConcentratorService::new(Arc::clone(&config));
        tokio::spawn(concentrator_svc.run());
        let (aggregator_svc, aggregator_handle) = AggregatorService::default();
        tokio::spawn(aggregator_svc.run());
        let (dedup_svc, dedup_handle) = DedupService::new();
        tokio::spawn(dedup_svc.run());
        let trace_processor = Arc::new(trace_processor::ServerlessTraceProcessor {
            obfuscation_config: Arc::new(ObfuscationConfig::default()),
            error_sampler: trace_processor::new_error_sampler(0.0),
            error_rare_sample_tracer_drop: false,
        });
        let stats_aggregator = Arc::new(Mutex::new(
            stats_aggregator::StatsAggregator::new_with_concentrator(concentrator.clone()),
        ));
        let proxy_aggregator = Arc::new(Mutex::new(proxy_aggregator::Aggregator::default()));
        let tags_provider = Arc::new(provider::Provider::new(
            Arc::clone(&config),
            LAMBDA_RUNTIME_SLUG.to_string(),
            &HashMap::from([("function_arn".to_string(), "test-arn".to_string())]),
        ));

        let agent = TraceAgent::new(
            config,
            aggregator_handle.clone(),
            trace_processor,
            stats_aggregator,
            Arc::new(stats_processor::ServerlessStatsProcessor {}),
            proxy_aggregator,
            InvocationProcessorHandle::noop(),
            None,
            tags_provider,
            concentrator,
            dedup_handle,
        );

        (agent, aggregator_handle)
    }

    fn stub_payload() -> SendDataBuilderInfo {
        let header_tags = TracerHeaderTags::default();
        let owned_tags = OwnedTracerHeaderTags::from(header_tags.clone());
        let size = 1;
        let builder = SendDataBuilder::new(
            size,
            TracerPayloadCollection::V07(Vec::new()),
            header_tags,
            &Endpoint::from_slice("localhost"),
        );

        SendDataBuilderInfo::new(builder, size, owned_tags)
    }

    /// Once `bind_listener` returns, clients can connect before the agent serves.
    #[tokio::test]
    async fn bind_accepts_connections_before_serving() {
        let listener = TraceAgent::bind_listener(Some(0)).expect("bind");
        let addr = listener.local_addr().expect("local_addr");

        std::net::TcpStream::connect(addr).expect("connect before serving");
    }

    /// A payload is only handed to the aggregator by a background forwarder
    /// task, so accepting it does not by itself make it visible to a flush.
    /// `ingest_barrier` closes that gap: on this single-threaded runtime the
    /// forwarder cannot have run before the barrier is awaited.
    #[tokio::test]
    async fn ingest_barrier_waits_for_queued_payloads_to_reach_the_aggregator() {
        let (agent, aggregator_handle) = build_test_agent_with_aggregator();
        let trace_tx = agent.get_sender_copy();
        let barrier = agent.ingest_barrier();

        for _ in 0..3 {
            trace_tx.send(stub_payload()).await.expect("send payload");
        }

        barrier.wait().await.expect("barrier");

        let batches = aggregator_handle.get_batches().await.expect("get_batches");
        let payloads: usize = batches.iter().map(Vec::len).sum();
        assert_eq!(payloads, 3);
    }

    /// Mirrors the test-mode shutdown drain: the listener task owns the
    /// `TraceAgent`, so the agent (and every payload sender it holds) is gone
    /// by the time the final barrier runs. That must not be reported as a dead
    /// forwarder, because the forwarders drain their queues before exiting.
    #[tokio::test]
    async fn ingest_barrier_succeeds_after_the_agent_is_dropped() {
        let (agent, aggregator_handle) = build_test_agent_with_aggregator();
        let trace_tx = agent.get_sender_copy();
        let barrier = agent.ingest_barrier();

        trace_tx.send(stub_payload()).await.expect("send payload");
        drop(trace_tx);
        drop(agent);

        barrier.wait().await.expect("barrier after agent drop");

        let batches = aggregator_handle.get_batches().await.expect("get_batches");
        let payloads: usize = batches.iter().map(Vec::len).sum();
        assert_eq!(payloads, 1);
    }

    #[tokio::test]
    async fn with_router_extension_adds_reachable_route_to_make_router() {
        let hits = Arc::new(AtomicUsize::new(0));
        let agent = build_test_agent().with_router_extension(Arc::new(SpyExtension {
            hits: Arc::clone(&hits),
        }));
        let router = agent.make_router().expect("make_router");

        let response = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/spy")
                    .body(Body::empty())
                    .expect("build request"),
            )
            .await
            .expect("route response");

        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    /// The pass-through and the test-mode flush extension are both registered
    /// this way, so a second extension must not replace the first.
    #[tokio::test]
    async fn with_router_extension_applies_every_extension() {
        let config = Arc::new(config::Config::default());
        let passthrough = Passthrough::new(
            &config,
            Arc::new(ApiKeyFactory::new("test-key")),
            crate::http::get_client_without_redirects(&config).expect("client"),
        );
        let hits = Arc::new(AtomicUsize::new(0));
        let agent = build_test_agent()
            .with_router_extension(Arc::new(passthrough))
            .with_router_extension(Arc::new(SpyExtension {
                hits: Arc::clone(&hits),
            }));
        let router = agent.make_router().expect("make_router");

        let spy = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/spy")
                    .body(Body::empty())
                    .expect("build request"),
            )
            .await
            .expect("route response");
        // The flag config route is GET only: 405 shows it is registered
        // without sending a request to Datadog.
        let flag_config = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(FLAG_CONFIG_PATH)
                    .body(Body::empty())
                    .expect("build request"),
            )
            .await
            .expect("route response");

        assert_eq!(spy.status(), StatusCode::NO_CONTENT);
        assert_eq!(flag_config.status(), StatusCode::METHOD_NOT_ALLOWED);
    }

    #[tokio::test]
    async fn make_router_propagates_extension_error() {
        let agent = build_test_agent().with_router_extension(Arc::new(FailingExtension));
        let err = agent
            .make_router()
            .expect_err("make_router should surface extension error");

        assert!(
            err.to_string()
                .contains("extension failed during make_router"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn make_router_returns_404_for_extension_route_when_none_attached() {
        let agent = build_test_agent();
        let router = agent.make_router().expect("make_router");

        let response = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/spy")
                    .body(Body::empty())
                    .expect("build request"),
            )
            .await
            .expect("route response");

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    /// The `/info` fields tracers read to pick a local EVP route. Discovery prefers
    /// v4 when it is listed; dd-trace-java and dd-trace-go LLM Obs need the trailing
    /// slash; agentless flag discovery needs both identity headers.
    #[tokio::test]
    async fn info_advertises_evp_proxy_for_feature_flags() {
        let response = TraceAgent::info(Vec::new()).await;
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("info body");
        let info: serde_json::Value = serde_json::from_slice(&body).expect("info json");
        let endpoints: Vec<&str> = info["endpoints"]
            .as_array()
            .expect("endpoints")
            .iter()
            .filter_map(serde_json::Value::as_str)
            .collect();
        // Literals, not the production constants, so a typo fails here.
        for path in [
            "/evp_proxy/v2/",
            "/evp_proxy/v2/api/v2/flagevaluation",
            "/evp_proxy/v2/api/v2/exposures",
        ] {
            assert!(endpoints.contains(&path), "missing {path} in {endpoints:?}");
        }
        assert!(
            !endpoints
                .iter()
                .any(|e| e.trim_start_matches('/').starts_with("evp_proxy/v4")),
            "v4 is listed, so tracers would send to unrouted v4 paths: {endpoints:?}"
        );
        let headers: Vec<String> = info["evp_proxy_allowed_headers"]
            .as_array()
            .expect("evp_proxy_allowed_headers")
            .iter()
            .filter_map(serde_json::Value::as_str)
            .map(str::to_ascii_lowercase)
            .collect();
        for header in ["dd-evp-origin", "dd-evp-origin-version"] {
            assert!(
                headers.iter().any(|h| h == header),
                "missing {header} in {headers:?}"
            );
        }
    }

    /// Wrappers and tracers detect the flag config route in `/info`, so it is listed
    /// only when the pass-through route is registered.
    #[tokio::test]
    async fn info_lists_flag_config_route_only_with_passthrough() {
        async fn info_endpoints(agent: TraceAgent) -> Vec<String> {
            let response = agent
                .make_router()
                .expect("make_router")
                .oneshot(
                    Request::builder()
                        .uri("/info")
                        .body(Body::empty())
                        .expect("build request"),
                )
                .await
                .expect("route response");
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("info body");
            let info: serde_json::Value = serde_json::from_slice(&body).expect("info json");
            info["endpoints"]
                .as_array()
                .expect("endpoints")
                .iter()
                .filter_map(|e| e.as_str().map(str::to_string))
                .collect()
        }

        // Literal, not the production constant, so a typo fails here.
        let path = "/api/v2/feature-flagging/config/rules-based/server";
        assert!(
            !info_endpoints(build_test_agent())
                .await
                .contains(&path.to_string())
        );

        let config = config::Config::default();
        let passthrough = Passthrough::new(
            &config,
            Arc::new(dogstatsd::api_key::ApiKeyFactory::new("test-key")),
            reqwest::Client::new(),
        );
        let agent = build_test_agent().with_router_extension(Arc::new(passthrough));
        assert!(info_endpoints(agent).await.contains(&path.to_string()));
    }

    /// Tracers that compute stats client-side read `span_kinds_stats_computed` and
    /// `peer_tags` from `/info`. Both must be string lists, like the Datadog Agent's.
    #[tokio::test]
    async fn info_advertises_stats_span_kinds_and_peer_tags() {
        let response = TraceAgent::info(false).await;
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("info body");
        let info: serde_json::Value = serde_json::from_slice(&body).expect("info json");
        let string_list = |field: &str| -> Vec<String> {
            info[field]
                .as_array()
                .unwrap_or_else(|| panic!("{field} is not a list"))
                .iter()
                .map(|v| v.as_str().expect("string entry").to_string())
                .collect()
        };

        let mut span_kinds = string_list("span_kinds_stats_computed");
        span_kinds.sort();
        assert_eq!(span_kinds, ["client", "consumer", "producer", "server"]);

        // Literals, not the production constant, so a missing key fails here.
        let peer_tags = string_list("peer_tags");
        for key in ["peer.service", "peer.hostname", "db.system", "out.host"] {
            assert!(
                peer_tags.iter().any(|t| t == key),
                "missing {key} in {peer_tags:?}"
            );
        }
    }

    /// EVP paths without a route return 404 and are not buffered.
    #[tokio::test]
    async fn unrouted_evp_paths_return_not_found() {
        let agent = build_test_agent();
        let router = agent.make_router().expect("make_router");
        let response = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/evp_proxy/v2/api/v2/not-a-flag-route")
                    .header("X-Datadog-EVP-Subdomain", "event-platform-intake")
                    .body(Body::from("{}"))
                    .expect("build request"),
            )
            .await
            .expect("route response");

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert!(agent.proxy_aggregator.lock().await.get_batch().is_empty());
    }

    /// Tracers send EVP batches of about 5 MiB at most (the envelope can add a
    /// little). Sent with Content-Length, such a batch gets 413 under the default
    /// 2 MiB proxy limit, and tracers drop the rejected batch.
    #[tokio::test]
    async fn evp_proxy_routes_accept_five_mib_batches() {
        for path in [
            LLM_OBS_SPANS_ENDPOINT_PATH,
            LLM_OBS_EVAL_METRIC_ENDPOINT_PATH,
            LLM_OBS_EVAL_METRIC_ENDPOINT_PATH_V2,
            FFE_FLAG_EVALUATION_ENDPOINT_PATH,
            FFE_EXPOSURES_ENDPOINT_PATH,
        ] {
            for (size, expected) in [
                (5 * 1024 * 1024 + 64 * 1024, StatusCode::OK),
                (
                    EVP_PROXY_REQUEST_BODY_LIMIT + 1,
                    StatusCode::PAYLOAD_TOO_LARGE,
                ),
            ] {
                let agent = build_test_agent();
                let router = agent.make_router().expect("make_router");
                let response = router
                    .oneshot(
                        Request::builder()
                            .method("POST")
                            .uri(path)
                            .header("Content-Type", "application/json")
                            .header("Content-Length", size.to_string())
                            .body(Body::from(vec![b' '; size]))
                            .expect("build request"),
                    )
                    .await
                    .expect("route response");
                assert_eq!(response.status(), expected, "{path} with {size} bytes");
                let queued = agent.proxy_aggregator.lock().await.get_batch().len();
                assert_eq!(queued, usize::from(expected == StatusCode::OK), "{path}");
            }
        }
    }

    /// EVP routes queue only the Agent's allowed headers, so credentials or other
    /// headers a client sends never reach the intake.
    #[tokio::test]
    async fn evp_proxy_routes_forward_only_allowed_headers() {
        for path in [
            LLM_OBS_SPANS_ENDPOINT_PATH,
            LLM_OBS_EVAL_METRIC_ENDPOINT_PATH,
            LLM_OBS_EVAL_METRIC_ENDPOINT_PATH_V2,
            FFE_FLAG_EVALUATION_ENDPOINT_PATH,
            FFE_EXPOSURES_ENDPOINT_PATH,
        ] {
            let agent = build_test_agent();
            let router = agent.make_router().expect("make_router");
            let response = router
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(path)
                        .header("Content-Type", "application/json")
                        .header("Content-Encoding", "gzip")
                        .header("DD-EVP-ORIGIN", "dd-trace-py")
                        .header("DD-EVP-ORIGIN-VERSION", "4.17.0")
                        .header("Authorization", "Bearer secret")
                        .header("Cookie", "session=secret")
                        .header("X-Custom", "value")
                        .body(Body::from("{}"))
                        .expect("build request"),
                )
                .await
                .expect("route response");
            assert_eq!(response.status(), StatusCode::OK, "{path}");

            let batch = agent.proxy_aggregator.lock().await.get_batch();
            let headers = &batch[0].headers;
            assert_eq!(headers["content-type"], "application/json", "{path}");
            assert_eq!(headers["content-encoding"], "gzip", "{path}");
            assert_eq!(headers["dd-evp-origin"], "dd-trace-py", "{path}");
            assert_eq!(headers["dd-evp-origin-version"], "4.17.0", "{path}");
            for dropped in ["authorization", "cookie", "x-custom"] {
                assert!(!headers.contains_key(dropped), "{path} kept {dropped}");
            }
        }
    }

    #[tokio::test]
    async fn feature_flag_events_are_relayed_to_event_platform_intake() {
        let agent = build_test_agent();
        let site = agent.config.site.clone();
        let router = agent.make_router().expect("make_router");
        // Literals: the tracer paths and the intake paths are the contract.
        for (path, intake) in [
            (
                "/evp_proxy/v2/api/v2/flagevaluation",
                "/api/v2/flagevaluation",
            ),
            ("/evp_proxy/v2/api/v2/exposures", "/api/v2/exposures"),
        ] {
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(path)
                        .header("Content-Type", "application/json")
                        .header("DD-EVP-ORIGIN", "dd-trace-py")
                        .header("DD-EVP-ORIGIN-VERSION", "4.17.0")
                        .header("X-Datadog-EVP-Subdomain", "event-platform-intake")
                        .body(Body::from(r#"{"events":[]}"#))
                        .expect("build request"),
                )
                .await
                .expect("route response");
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            let batch = agent.proxy_aggregator.lock().await.get_batch();
            assert_eq!(batch.len(), 1, "{path}");
            assert_eq!(
                batch[0].target_url,
                format!("https://event-platform-intake.{site}{intake}")
            );
            assert_eq!(batch[0].headers["dd-evp-origin"], "dd-trace-py");
            assert_eq!(batch[0].headers["dd-evp-origin-version"], "4.17.0");
        }
    }
}
