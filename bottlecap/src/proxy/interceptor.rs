use crate::lifecycle::invocation::processor_service::InvocationProcessorHandle;
use crate::lifecycle::invocation::triggers::IdentifiedTrigger;
use crate::traces::propagation::DatadogCompositePropagator;
use crate::{
    appsec::processor::Processor as AppSecProcessor, config::aws::AwsConfig,
    extension::EXTENSION_HOST, lwa, proxy::tee_body::TeeBodyWithCompletion,
};
use axum::{
    Router,
    body::{Body, Bytes},
    extract::{Path, Request, State},
    http::{self, HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::TokioExecutor,
};
use std::{net::SocketAddr, sync::Arc};
use tokio::{net::TcpListener, sync::Mutex, task::JoinSet};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error};

/// The Lambda Function requires the `/opt/datadog_wrapper` to be executed.
/// Since it sets port to `9000`.
///
/// This port is used to intercept requests coming from the AWS Lambda Runtime Interface Client (RIC).
const INTERCEPTOR_DEFAULT_PORT: u16 = 9000;

type InterceptorState = (
    Arc<AwsConfig>,
    Arc<Client<HttpConnector, Body>>,
    InvocationProcessorHandle,
    Option<Arc<Mutex<AppSecProcessor>>>,
    Arc<DatadogCompositePropagator>,
    bool,
    Arc<Mutex<JoinSet<()>>>,
);

#[derive(Debug, PartialEq, Eq)]
enum InvocationNextProcessingMode {
    UniversalInstrumentation,
    DsmOnly,
    None,
}

/// The one INIT error when the proxy cannot bind. The runtime still targets
/// that address, so the message says what breaks and why.
fn proxy_bind_error_message(addr: &str, e: &std::io::Error) -> String {
    const TARGET: &str = "(set by /opt/datadog_wrapper or AWS_LWA_LAMBDA_RUNTIME_API_PROXY)";
    if e.kind() == std::io::ErrorKind::AddrInUse {
        format!(
            "port {addr} is in use by another process, so the Datadog Runtime API proxy did not \
            start. The runtime still sends its Runtime API calls to {addr} {TARGET}, so they go \
            to that other process. AppSec and proxy-based instrumentation will not work, and the \
            function can fail if that process is not a Runtime API proxy. Bind error: {e}"
        )
    } else {
        format!(
            "the Datadog Runtime API proxy did not start on {addr}: {e}. The runtime still sends \
            its Runtime API calls to {addr} {TARGET}, so they can fail. AppSec and proxy-based \
            instrumentation will not work."
        )
    }
}

pub async fn start(
    aws_config: Arc<AwsConfig>,
    invocation_processor_handle: InvocationProcessorHandle,
    appsec_processor: Option<Arc<Mutex<AppSecProcessor>>>,
    propagator: Arc<DatadogCompositePropagator>,
    dsm_consume_enabled: bool,
) -> Result<CancellationToken, Box<dyn std::error::Error>> {
    let socket = get_proxy_socket_address(aws_config.aws_lwa_proxy_lambda_runtime_api.as_ref());
    // Bind here, so a taken port is a returned error, not a panic in the server task.
    let server = TcpListener::bind(&socket)
        .await
        .map_err(|e| proxy_bind_error_message(&socket.to_string(), &e))?;
    let shutdown_token = CancellationToken::new();

    let mut connector = HttpConnector::new();
    connector.set_connect_timeout(Some(std::time::Duration::from_secs(5)));

    let client = Client::builder(TokioExecutor::new())
        .pool_idle_timeout(std::time::Duration::from_secs(30))
        .pool_max_idle_per_host(8)
        .build(connector);

    let tasks = Arc::new(Mutex::new(JoinSet::new()));
    let state: InterceptorState = (
        aws_config,
        Arc::new(client),
        invocation_processor_handle,
        appsec_processor,
        propagator,
        dsm_consume_enabled,
        tasks.clone(),
    );

    let tasks_clone = tasks.clone();
    let shutdown_token_clone = shutdown_token.clone();
    tokio::spawn(async move {
        let router = make_router(state);
        debug!("PROXY | Starting API runtime proxy on {socket}");
        if let Err(e) = axum::serve(server, router)
            .with_graceful_shutdown(graceful_shutdown(tasks_clone, shutdown_token_clone))
            .await
        {
            error!("PROXY | API runtime proxy stopped: {e}");
        }
    });

    Ok(shutdown_token)
}

fn make_router(state: InterceptorState) -> Router {
    Router::new()
        .route("/", get(passthrough_proxy))
        .route(
            "/{api_version}/runtime/invocation/next",
            get(invocation_next_proxy),
        )
        .route(
            "/{api_version}/runtime/invocation/{request_id}/response",
            post(invocation_response_proxy),
        )
        .route(
            "/{api_version}/runtime/invocation/{request_id}/error",
            post(invocation_error_proxy),
        )
        .fallback(passthrough_proxy)
        .with_state(state)
}

async fn graceful_shutdown(tasks: Arc<Mutex<JoinSet<()>>>, shutdown_token: CancellationToken) {
    shutdown_token.cancelled().await;
    debug!("PROXY | Shutdown signal received, shutting down");

    let mut tasks = tasks.lock().await;
    while let Some(task) = tasks.join_next().await {
        if let Some(e) = task.err() {
            error!("PROXY | Shutdown error: {e}");
        }
    }
}

/// A `JoinSet` keeps each finished task until it is joined, so remove them before adding one.
/// Without this, the set grows by two tasks per invocation for the sandbox's lifetime.
fn reap_finished(join_set: &mut JoinSet<()>) {
    while let Some(result) = join_set.try_join_next() {
        if let Err(e) = result {
            error!("PROXY | Task error: {e}");
        }
    }
}

/// Reaps finished tasks and spawns `task`, releasing the lock before returning so callers
/// don't hold it across the upstream forward.
async fn spawn_tracked<F>(tasks: &Mutex<JoinSet<()>>, task: F)
where
    F: Future<Output = ()> + Send + 'static,
{
    let mut join_set = tasks.lock().await;
    reap_finished(&mut join_set);
    join_set.spawn(task);
}

async fn record_dsm_consume_from_invocation_next(
    invocation_processor: &InvocationProcessorHandle,
    parts: &http::response::Parts,
    body: &Bytes,
) {
    let Some(request_id) = parts
        .headers
        .get("Lambda-Runtime-Aws-Request-Id")
        .and_then(|v| v.to_str().ok())
        .map(std::string::ToString::to_string)
    else {
        debug!("PROXY | invocation_next_proxy | missing request id for DSM consume extraction");
        return;
    };

    let payload_value = serde_json::from_slice(body).unwrap_or_else(|e| {
        debug!("PROXY | invocation_next_proxy | error parsing DSM payload as JSON: {e}");
        serde_json::json!({})
    });

    let _ = invocation_processor
        .record_dsm_consume_from_payload(request_id, payload_value)
        .await;
}

fn get_invocation_next_processing_mode(
    aws_config: &AwsConfig,
    experimental_proxy_enabled: bool,
    dsm_consume_enabled: bool,
) -> InvocationNextProcessingMode {
    if aws_config.aws_lwa_proxy_lambda_runtime_api.is_some() || experimental_proxy_enabled {
        InvocationNextProcessingMode::UniversalInstrumentation
    } else if dsm_consume_enabled {
        InvocationNextProcessingMode::DsmOnly
    } else {
        InvocationNextProcessingMode::None
    }
}

/// Given an optional String representing the LWA proxy lambda runtime API,
/// return a `SocketAddr` that can be used to bind the proxy server.
///
/// If the LWA proxy lambda runtime API is not provided, the default Extension
/// host and port will be used.
///
fn get_proxy_socket_address(aws_lwa_proxy_lambda_runtime_api: Option<&String>) -> SocketAddr {
    if let Some(socket_addr) = aws_lwa_proxy_lambda_runtime_api
        .and_then(|uri_str| lwa::get_lwa_proxy_socket_address(uri_str).ok())
    {
        debug!("PROXY | get_proxy_socket_address | LWA proxy detected");
        return socket_addr;
    }

    let uri = format!("{EXTENSION_HOST}:{INTERCEPTOR_DEFAULT_PORT}");
    uri.parse::<SocketAddr>()
        .expect("Failed to parse socket address")
}

async fn invocation_next_proxy(
    Path(api_version): Path<String>,
    State((
        aws_config,
        client,
        invocation_processor,
        appsec_processor,
        propagator,
        dsm_consume_enabled,
        tasks,
    )): State<InterceptorState>,
    request: Request,
) -> Response {
    debug!("PROXY | invocation_next_proxy | api_version: {api_version}");
    let (parts, body) = request.into_parts();
    let request = match build_proxy_request(&aws_config, parts, body) {
        Ok(r) => r,
        Err(e) => {
            error!("PROXY | invocation_next_proxy | error building proxy request");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to build proxy request: {e}"),
            )
                .into_response();
        }
    };

    debug!("PROXY | invocation_next_proxy | proxying {}", request.uri());
    let intercepted_response = match client.request(request).await {
        Ok(r) => r,
        Err(e) => {
            error!("PROXY | invocation_next_proxy | error proxying request");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to proxy: {e}"),
            )
                .into_response();
        }
    };

    let (intercepted_parts, intercepted_body) = intercepted_response.into_parts();

    // Intercepted body is what the AWS Lambda event will be set as.
    // Which is what we want to process.
    let (intercepted_tee_body, intercepted_completion_receiver) =
        TeeBodyWithCompletion::new(intercepted_body);

    let intercepted_parts_clone = intercepted_parts.clone();
    let propagator = Arc::clone(&propagator);
    spawn_tracked(&tasks, async move {
        if let Ok(body) = intercepted_completion_receiver.await {
            debug!("PROXY | invocation_next_proxy | intercepted body completed");

            if let Some(appsec_processor) = appsec_processor
                && let Some(request_id) = intercepted_parts_clone
                    .headers
                    .get("Lambda-Runtime-Aws-Request-Id")
                    .and_then(|v| v.to_str().ok())
            {
                {
                    if let Ok(trigger) = IdentifiedTrigger::from_slice(&body) {
                        appsec_processor
                            .lock()
                            .await
                            .process_invocation_next(request_id, &trigger)
                            .await;
                    }
                }
            }

            // Drive full LWA universal instrumentation only for LWA and the
            // experimental wrapper proxy. DSM-only proxy support must not reuse
            // `lwa::process_invocation_next`, because that path also queues LWA
            // reparenting with a synthetic invocation span id. In tracer runtimes
            // that still call `/lambda/start-invocation`, that synthetic id can
            // conflict with the tracer-provided invocation span id.
            let experimental_proxy_enabled = std::env::var("DD_EXPERIMENTAL_ENABLE_PROXY")
                .is_ok_and(|v| v.eq_ignore_ascii_case("true"));
            match get_invocation_next_processing_mode(
                &aws_config,
                experimental_proxy_enabled,
                dsm_consume_enabled,
            ) {
                InvocationNextProcessingMode::UniversalInstrumentation => {
                    debug!(
                        "PROXY | invocation_next_proxy | driving universal instrumentation from intercepted payload"
                    );
                    lwa::process_invocation_next(
                        &invocation_processor,
                        &intercepted_parts_clone,
                        &body,
                        Arc::clone(&propagator),
                    )
                    .await;
                }
                InvocationNextProcessingMode::DsmOnly => {
                    debug!(
                        "PROXY | invocation_next_proxy | recording DSM consume from intercepted payload"
                    );
                    record_dsm_consume_from_invocation_next(
                        &invocation_processor,
                        &intercepted_parts_clone,
                        &body,
                    )
                    .await;
                }
                InvocationNextProcessingMode::None => {}
            }
        }
    })
    .await;

    match build_forward_response(intercepted_parts, Body::new(intercepted_tee_body)) {
        Ok(r) => r,
        Err(e) => {
            error!("PROXY | invocation_next_proxy | error building response: {e}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to build response: {e}"),
            )
                .into_response()
        }
    }
}

async fn invocation_response_proxy(
    Path((api_version, request_id)): Path<(String, String)>,
    State((aws_config, client, invocation_processor, appsec_processor, _, _, tasks)): State<
        InterceptorState,
    >,
    request: Request,
) -> Response {
    debug!(
        "PROXY | invocation_response_proxy | api_version: {api_version}, request_id: {request_id}"
    );
    let (parts, body) = request.into_parts();
    let (outgoing_tee_body, outgoing_completion_receiver) = TeeBodyWithCompletion::new(body);

    // The outgoing body is what the final user will see.
    // Which is what AWS Lambda returns, in turn what we want to process.
    let aws_config_clone = aws_config.clone();
    spawn_tracked(&tasks, async move {
        if let Ok(body) = outgoing_completion_receiver.await {
            debug!("PROXY | invocation_response_proxy | intercepted outgoing body completed");
            if let Some(appsec_processor) = appsec_processor {
                appsec_processor
                    .lock()
                    .await
                    .process_invocation_result(&request_id, &body)
                    .await;
            }

            if aws_config_clone.aws_lwa_proxy_lambda_runtime_api.is_some() {
                lwa::process_invocation_response(&invocation_processor, &body).await;
            }
        }
    })
    .await;

    let request = match build_proxy_request(&aws_config, parts, outgoing_tee_body) {
        Ok(r) => r,
        Err(e) => {
            error!("PROXY | invocation_response_proxy | error building proxy request");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to build proxy request: {e}"),
            )
                .into_response();
        }
    };

    debug!(
        "PROXY | invocation_response_proxy | proxying {}",
        request.uri()
    );
    // Send the streaming request
    let intercepted_response = match client.request(request).await {
        Ok(r) => r,
        Err(e) => {
            error!("PROXY | invocation_response_proxy | error proxying request");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to proxy: {e}"),
            )
                .into_response();
        }
    };

    let (intercepted_parts, intercepted_body) = intercepted_response.into_parts();
    match build_forward_response(intercepted_parts, Body::new(intercepted_body)) {
        Ok(r) => r,
        Err(e) => {
            error!("PROXY | invocation_response_proxy | error building response: {e}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to build response: {e}"),
            )
                .into_response()
        }
    }
}

async fn invocation_error_proxy(
    Path((api_version, request_id)): Path<(String, String)>,
    state: State<InterceptorState>,
    request: Request,
) -> Response {
    debug!("PROXY | invocation_error_proxy | api_version: {api_version}, request_id: {request_id}");
    let State((_, _, _, appsec_processor, _, _, _)) = &state;
    if let Some(appsec_processor) = appsec_processor {
        // Marking any outstanding security context as finalized by sending a blank response.
        appsec_processor
            .lock()
            .await
            .process_invocation_result(&request_id, &Bytes::from("{}"))
            .await;
    }

    passthrough_proxy(state, request).await
}

async fn passthrough_proxy(
    State((aws_config, client, _, _, _, _, _)): State<InterceptorState>,
    request: Request,
) -> Response {
    let (parts, body) = request.into_parts();

    let request = match build_proxy_request(&aws_config, parts, body) {
        Ok(r) => r,
        Err(e) => {
            error!("PROXY | passthrough_proxy | error building proxy request");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to build proxy request: {e}"),
            )
                .into_response();
        }
    };

    // Send the streaming request
    let intercepted_response = match client.request(request).await {
        Ok(r) => r,
        Err(e) => {
            error!("PROXY | passthrough_proxy | error proxying request");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to proxy: {e}"),
            )
                .into_response();
        }
    };

    let (intercepted_parts, intercepted_body) = intercepted_response.into_parts();
    match build_forward_response(intercepted_parts, Body::new(intercepted_body)) {
        Ok(r) => r,
        Err(e) => {
            error!("PROXY | passthrough_proxy | error building response: {e}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to build response: {e}"),
            )
                .into_response()
        }
    }
}

fn clean_proxy_headers(headers: &mut HeaderMap) {
    // Remove hop-by-hop headers that shouldn't be forwarded
    headers.remove("connection");
    headers.remove("upgrade");
    headers.remove("proxy-connection");
    headers.remove("proxy-authenticate");
    headers.remove("proxy-authorization");
    headers.remove("te");

    // For streaming, we preserve transfer-encoding and content-length
    // The underlying HTTP implementation will handle them correctly
}

fn build_forward_response<B>(
    parts: http::response::Parts,
    body: B,
) -> Result<Response<B>, Box<dyn std::error::Error>>
where
    B: http_body::Body<Data = Bytes> + Send + 'static,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let mut response_builder = Response::builder()
        .status(parts.status)
        .version(parts.version);

    if let Some(headers) = response_builder.headers_mut() {
        *headers = parts.headers;
        clean_proxy_headers(headers);
    }

    let response = response_builder.body(body)?;

    Ok(response)
}

fn build_proxy_request<B>(
    aws_config: &AwsConfig,
    parts: http::request::Parts,
    body: B,
) -> Result<Request<Body>, Box<dyn std::error::Error>>
where
    B: http_body::Body<Data = Bytes> + Send + 'static,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let uri = parts.uri.clone();
    let target_path = uri
        .path_and_query()
        .map(std::string::ToString::to_string)
        .unwrap_or(uri.path().to_string());
    let target_uri = format!("http://{}{}", aws_config.runtime_api, target_path);
    let parsed_uri = target_uri.parse::<Uri>()?;

    let mut request_builder = hyper::Request::builder()
        .method(&parts.method)
        .uri(parsed_uri)
        .version(parts.version);

    if let Some(headers) = request_builder.headers_mut() {
        *headers = parts.headers.clone();
        clean_proxy_headers(headers);
    }

    let hyper_body = Body::new(body);
    let request = request_builder.body(hyper_body)?;

    Ok(request)
}

#[cfg(test)]
mod tests {
    use http_body_util::BodyExt;
    use std::{collections::HashMap, time::Duration};
    use tokio::{sync::Mutex as TokioMutex, time::Instant};

    use dogstatsd::{aggregator::AggregatorService, metric::EMPTY_TAGS};
    use http_body_util::Full;
    use hyper::{server::conn::http1, service::service_fn};
    use hyper_util::rt::TokioIo;

    use super::*;
    use crate::lifecycle::invocation::processor_service::InvocationProcessorService;
    use crate::{
        LAMBDA_RUNTIME_SLUG, appsec::processor::Error::FeatureDisabled as AppSecFeatureDisabled,
        config::Config, tags::provider::Provider, traces::propagation::DatadogCompositePropagator,
    };
    use tower::ServiceExt;

    fn test_aws_config(aws_lwa_proxy_lambda_runtime_api: Option<String>) -> AwsConfig {
        AwsConfig {
            region: "us-east-1".to_string(),
            function_name: "arn:some-function".to_string(),
            sandbox_init_time: Instant::now(),
            runtime_api: "127.0.0.1:12344".to_string(),
            aws_lwa_proxy_lambda_runtime_api,
            exec_wrapper: None,
            initialization_type: "on-demand".into(),
        }
    }

    #[test]
    fn invocation_next_processing_mode_uses_resolved_dsm_flag() {
        let aws_config = test_aws_config(None);

        assert_eq!(
            get_invocation_next_processing_mode(&aws_config, false, true),
            InvocationNextProcessingMode::DsmOnly
        );
        assert_eq!(
            get_invocation_next_processing_mode(&aws_config, false, false),
            InvocationNextProcessingMode::None
        );
    }

    #[test]
    fn invocation_next_processing_mode_prefers_universal_instrumentation() {
        let aws_config = test_aws_config(Some("127.0.0.1:9000".to_string()));

        assert_eq!(
            get_invocation_next_processing_mode(&aws_config, false, true),
            InvocationNextProcessingMode::UniversalInstrumentation
        );
        assert_eq!(
            get_invocation_next_processing_mode(&test_aws_config(None), true, true),
            InvocationNextProcessingMode::UniversalInstrumentation
        );
    }

    fn spawn_invocation_processor(
        config: &Arc<Config>,
        aws_config: &Arc<AwsConfig>,
        propagator: &Arc<DatadogCompositePropagator>,
    ) -> InvocationProcessorHandle {
        let tags_provider = Arc::new(Provider::new(
            Arc::clone(config),
            LAMBDA_RUNTIME_SLUG.to_string(),
            &HashMap::from([("function_arn".to_string(), "test-arn".to_string())]),
        ));
        let (service, metrics_aggregator) =
            AggregatorService::new(EMPTY_TAGS, 1024).expect("failed to create aggregator service");
        tokio::spawn(service.run());

        let (durable_context_tx, _durable_context_rx) = tokio::sync::mpsc::channel(1);
        let (invocation_processor_handle, invocation_processor_service) =
            InvocationProcessorService::new(
                tags_provider,
                Arc::clone(config),
                Arc::clone(aws_config),
                metrics_aggregator,
                Arc::clone(propagator),
                durable_context_tx,
                None,
            );
        tokio::spawn(async move {
            invocation_processor_service.run().await;
        });
        invocation_processor_handle
    }

    #[test]
    fn bind_error_message_names_a_port_conflict_only_for_addr_in_use() {
        let in_use = proxy_bind_error_message(
            "0.0.0.0:9000",
            &std::io::Error::from(std::io::ErrorKind::AddrInUse),
        );
        assert!(
            in_use.starts_with("port 0.0.0.0:9000 is in use by another process"),
            "{in_use}"
        );

        let denied = proxy_bind_error_message(
            "0.0.0.0:9000",
            &std::io::Error::from(std::io::ErrorKind::PermissionDenied),
        );
        assert!(
            denied.starts_with("the Datadog Runtime API proxy did not start on 0.0.0.0:9000: "),
            "{denied}"
        );
        assert!(!denied.contains("in use"), "{denied}");
        assert!(
            denied.contains("AppSec and proxy-based instrumentation will not work"),
            "{denied}"
        );
    }

    #[tokio::test]
    async fn start_returns_error_when_port_is_taken() {
        let held = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = held.local_addr().expect("local_addr").to_string();

        let config = Arc::new(Config::default());
        let aws_config = Arc::new(test_aws_config(Some(addr.clone())));
        let propagator = Arc::new(DatadogCompositePropagator::new(Arc::clone(&config)));
        let handle = spawn_invocation_processor(&config, &aws_config, &propagator);

        let result = start(aws_config, handle, None, propagator, false).await;
        let error = result.expect_err("the port is taken").to_string();
        assert!(
            error.starts_with(&format!(
                "port {addr} is in use by another process, so the Datadog Runtime API proxy \
                did not start. The runtime still sends its Runtime API calls to {addr} "
            )),
            "{error}"
        );
        assert!(
            error.contains("AppSec and proxy-based instrumentation will not work"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn test_invocation_cycles_keep_join_set_bounded() {
        // A fake Lambda Runtime API that serves one event per `next` call.
        let runtime_api = Router::new()
            .route(
                "/2018-06-01/runtime/invocation/next",
                get(|| async {
                    (
                        [("Lambda-Runtime-Aws-Request-Id", "req")],
                        r#"{"key":"value"}"#,
                    )
                }),
            )
            .route(
                "/2018-06-01/runtime/invocation/{request_id}/response",
                post(|_body: Bytes| async { StatusCode::ACCEPTED }),
            );
        let runtime_api_listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("failed to bind fake Runtime API");
        let runtime_api_addr = runtime_api_listener
            .local_addr()
            .expect("failed to read fake Runtime API address");
        tokio::spawn(async move {
            axum::serve(runtime_api_listener, runtime_api)
                .await
                .expect("fake Runtime API failed");
        });

        let mut aws_config = test_aws_config(None);
        aws_config.runtime_api = runtime_api_addr.to_string();
        let propagator = Arc::new(DatadogCompositePropagator::new(Arc::new(Config::default())));
        let tasks = Arc::new(Mutex::new(JoinSet::new()));
        let state: InterceptorState = (
            Arc::new(aws_config),
            Arc::new(Client::builder(TokioExecutor::new()).build(HttpConnector::new())),
            InvocationProcessorHandle::noop(),
            None,
            propagator,
            false,
            tasks.clone(),
        );
        let router = make_router(state);

        for _ in 0..100 {
            let next = Request::builder()
                .uri("/2018-06-01/runtime/invocation/next")
                .body(Body::empty())
                .expect("failed to build next request");
            let response = router.clone().oneshot(next).await.expect("next failed");
            assert_eq!(response.status(), StatusCode::OK);
            // The task for the event runs once the proxy has forwarded the whole body.
            tokio::time::timeout(Duration::from_secs(5), response.into_body().collect())
                .await
                .expect("event body did not finish")
                .expect("failed to read event");

            let result = Request::builder()
                .method("POST")
                .uri("/2018-06-01/runtime/invocation/req/response")
                .body(Body::from(r#"{"ok":true}"#))
                .expect("failed to build response request");
            let response = router
                .clone()
                .oneshot(result)
                .await
                .expect("response failed");
            assert_eq!(response.status(), StatusCode::ACCEPTED);
            tokio::task::yield_now().await;
        }

        let len = tasks.lock().await.len();
        assert!(len <= 2, "join set holds {len} tasks after 100 invocations");

        let shutdown_token = CancellationToken::new();
        shutdown_token.cancel();
        tokio::time::timeout(
            Duration::from_secs(5),
            graceful_shutdown(tasks.clone(), shutdown_token),
        )
        .await
        .expect("shutdown did not finish");
        assert!(tasks.lock().await.is_empty());
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn test_noop_proxy() {
        let aws_lwa_lambda_runtime_api = "127.0.0.1:12345";
        let aws_lambda_runtime_api = "127.0.0.1:12344";

        let final_destination = tokio::spawn(async move {
            let listener = TcpListener::bind(aws_lambda_runtime_api)
                .await
                .expect("Failed to bind final destination socket");
            let (tcp_stream, _) = listener
                .accept()
                .await
                .expect("LWA: Failed to accept LWA connection");
            let io = TokioIo::new(tcp_stream);
            http1::Builder::new()
                .preserve_header_case(true)
                .title_case_headers(true)
                .serve_connection(
                    io,
                    service_fn(move |_req| async move {
                        Ok::<_, std::convert::Infallible>(Response::new(Full::new(Bytes::from(
                            "Response from AWS LAMBDA RUNTIME API",
                        ))))
                    }),
                )
                .await
                .expect("failed to serve HTTP connection");
        });

        let config = Arc::new(Config::default());
        let mut aws_config_data = test_aws_config(Some(aws_lwa_lambda_runtime_api.to_string()));
        aws_config_data.runtime_api = aws_lambda_runtime_api.to_string();
        let aws_config = Arc::new(aws_config_data);
        let propagator = Arc::new(DatadogCompositePropagator::new(Arc::clone(&config)));
        let invocation_processor_handle =
            spawn_invocation_processor(&config, &aws_config, &propagator);

        let appsec_processor = match AppSecProcessor::new(&config) {
            Ok(p) => Some(Arc::new(TokioMutex::new(p))),
            Err(AppSecFeatureDisabled) => None,
            Err(e) => {
                error!(
                    "PROXY | aap | error creating App & API Protection processor, the feature will be disabled: {e}"
                );
                None
            }
        };

        let proxy_handle = start(
            aws_config,
            invocation_processor_handle,
            appsec_processor,
            propagator,
            config.ext.dsm_consume_enabled,
        )
        .await
        .expect("Failed to start API runtime proxy");
        let https = HttpConnector::new();
        let client = Client::builder(hyper_util::rt::TokioExecutor::new())
            .build::<_, http_body_util::Full<prost::bytes::Bytes>>(https);

        let uri_with_schema = format!("http://{aws_lwa_lambda_runtime_api}");
        let mut ask_proxy = client
            .get(Uri::try_from(uri_with_schema.clone()).expect("failed to parse URI"))
            .await;

        while let Err(err) = ask_proxy {
            error!("Retrying request to proxy, err: {err}");
            tokio::time::sleep(Duration::from_millis(50)).await;
            ask_proxy = client
                .get(Uri::try_from(uri_with_schema.clone()).expect("failed to parse URI"))
                .await;
        }

        let (_, body) = ask_proxy.expect("failed to retrieve response").into_parts();
        let body_bytes = body
            .collect()
            .await
            .expect("failed to collect response body")
            .to_bytes();

        let bytes =
            String::from_utf8(body_bytes.to_vec()).expect("failed to convert bytes to String");
        assert_eq!(bytes, "Response from AWS LAMBDA RUNTIME API");
        // Send shutdown signal to the proxy server
        proxy_handle.cancel();
        final_destination.abort();
    }
}
