use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use chrono::{DateTime, Utc};
use datadog_opentelemetry::propagation::{
    context::SpanContext,
    datadog::{
        DATADOG_PARENT_ID_KEY, DATADOG_SAMPLING_PRIORITY_KEY, DATADOG_TAGS_KEY,
        DATADOG_TRACE_ID_KEY,
    },
};
use libdd_trace_protobuf::pb::Span;
use libdd_trace_utils::tracer_header_tags;
use serde_json::Value;
use tokio::time::Instant;
use tracing::{debug, error, trace, warn};

use tokio::sync::mpsc;

use crate::{
    config::{self, aws::AwsConfig},
    extension::telemetry::events::{
        InitType, ManagedInstanceReportMetrics, OnDemandReportMetrics, ReportMetrics,
        RuntimeDoneMetrics, Status,
    },
    lifecycle::invocation::{
        base64_to_string,
        context::{Context, ContextBuffer, ReparentingInfo},
        create_empty_span, generate_span_id, get_metadata_from_value,
        span_inferrer::{self, SpanInferrer},
        triggers::get_default_service_name,
    },
    logs::lambda::DurableContextUpdate,
    metrics::enhanced::lambda::{EnhancedMetricData, Lambda as EnhancedMetrics},
    proc::{
        self, CPUData, NetworkData,
        constants::{ETC_PATH, PROC_PATH},
    },
    tags::{lambda::tags::resolve_runtime_from_proc, provider},
    traces::{
        propagation::{DatadogCompositePropagator, carrier::JsonCarrier},
        span_pointers::SpanPointer,
        trace_processor::SendingTraceProcessor,
    },
};

pub const MS_TO_NS: f64 = 1_000_000.0;
pub const S_TO_MS: u64 = 1_000;
pub const S_TO_NS: f64 = 1_000_000_000.0;
/// Threshold for classifying a Lambda cold start as proactive initialization.
///
/// Proactive initialization is a Lambda optimization where the runtime pre-initializes
/// a sandbox before any invocation is scheduled, to reduce cold start latency for future
/// requests.
pub const PROACTIVE_INITIALIZATION_THRESHOLD_MS: u64 = 10_000;

pub const DATADOG_INVOCATION_ERROR_MESSAGE_KEY: &str = "x-datadog-invocation-error-msg";
pub const DATADOG_INVOCATION_ERROR_TYPE_KEY: &str = "x-datadog-invocation-error-type";
pub const DATADOG_INVOCATION_ERROR_STACK_KEY: &str = "x-datadog-invocation-error-stack";
pub const DATADOG_INVOCATION_ERROR_KEY: &str = "x-datadog-invocation-error";
const DATADOG_SPAN_ID_KEY: &str = "x-datadog-span-id";
const TAG_SAMPLING_PRIORITY: &str = "_sampling_priority_v1";

pub struct Processor {
    /// Buffer containing context of the previous 5 invocations
    context_buffer: ContextBuffer,
    /// Helper class to infer upstream span information and
    /// extract trace context if available.
    inferrer: SpanInferrer,
    /// Propagator to extract span context from carriers.
    propagator: Arc<DatadogCompositePropagator>,
    /// Helper class to send enhanced metrics.
    enhanced_metrics: EnhancedMetrics,
    /// AWS configuration from the Lambda environment.
    aws_config: Arc<AwsConfig>,
    /// Flag to determine if a tracer was detected through
    /// universal instrumentation.
    tracer_detected: bool,
    /// Runtime of the Lambda function.
    ///
    /// This is set on the first invocation and reused for every
    /// other invocation. Since we have to resolve the runtime
    /// from the proc filesystem, it's not possible to know the
    /// runtime before the first invocation.
    runtime: Option<String>,
    config: Arc<config::Config>,
    service: String,
    resource: String,
    /// Dynamic tags calculated during the start of the invocation.
    ///
    /// These tags are used to capture runtime and initialization.
    dynamic_tags: HashMap<String, String>,
    /// Tracks active concurrent invocations for monitoring enhanced metrics in Managed Instance mode.
    active_invocations: usize,
    /// Tracks whether if first invocation after init has been received in Managed Instance mode.
    /// Used to determine if we should search for the empty context on an invocation.
    awaiting_first_invocation: bool,
    /// Sender used to forward durable execution context extracted from `aws.lambda` spans to the
    /// logs agent. Decouples the trace agent from the logs agent: the trace agent sends spans
    /// to the lifecycle processor, which extracts durable context and relays it here.
    durable_context_tx: mpsc::Sender<DurableContextUpdate>,
    /// Time of the `SnapStart` restore event, set when `PlatformRestoreStart` is received.
    restore_time: Option<Instant>,
    /// Whether the init duration metric has already been emitted for this sandbox.
    ///
    /// Init happens once per sandbox lifetime, so the metric must be emitted at most once.
    /// The init duration metric is normally emitted from the `platform.initReport` telemetry event,
    /// but if it does not arrive / arrives late, we fall back to the `init_duration_ms` field
    /// on `platform.report`. This flag ensures whichever event arrives first wins and the other is skipped,
    /// preventing double counting.
    init_duration_metric_emitted: bool,
    /// Optional extension-side DSM consume processor. `Some` only when
    /// `DD_DATA_STREAMS_ENABLED` is set; records `direction:in` checkpoints from
    /// inbound event payloads.
    #[allow(clippy::struct_field_names)]
    dsm_processor: Option<Arc<crate::traces::data_streams::DsmProcessor>>,
    /// Request IDs whose extension-side DSM consume checkpoints have already
    /// been recorded. This prevents double-counting when the same invocation
    /// payload is observed through both the runtime API proxy and tracer-driven
    /// `/lambda/start-invocation`.
    dsm_processed_request_ids: HashSet<String>,
    /// How the cold-start invocation metric in On-Demand mode has been resolved relative to
    /// `platform.initStart`, since either the first invocation or `platform.initStart` can
    /// arrive first (the Extensions API's `next()` call is unbuffered, while Telemetry API
    /// delivery lags, so we've observed the invocation arriving first in production, but that's
    /// not a hard ordering guarantee).
    first_invocation_metric_status: FirstInvocationMetricStatus,
}

/// See `Processor::first_invocation_metric_status`.
enum FirstInvocationMetricStatus {
    /// Neither the first invocation nor `platform.initStart` has been seen yet.
    Pending,
    /// `platform.initStart` arrived first, so the durable tag is already known; the first
    /// invocation's metric can be emitted immediately once it arrives.
    InitStartSeen,
    /// The first invocation arrived before `platform.initStart`; its metric is held back until
    /// `platform.initStart` flushes it.
    HeldBack(i64),
    /// The first invocation's metric has been emitted, either immediately or after being held
    /// back. Nothing left to track.
    Resolved,
}

impl Processor {
    #[must_use]
    pub fn new(
        tags_provider: Arc<provider::Provider>,
        config: Arc<config::Config>,
        aws_config: Arc<AwsConfig>,
        metrics_aggregator: dogstatsd::aggregator::AggregatorHandle,
        propagator: Arc<DatadogCompositePropagator>,
        durable_context_tx: mpsc::Sender<DurableContextUpdate>,
    ) -> Self {
        let resource = tags_provider
            .get_canonical_resource_name()
            .unwrap_or(String::from("aws.lambda"));

        let service = get_default_service_name(
            &config.service.clone().unwrap_or(resource.clone()),
            "aws.lambda",
            config.trace_aws_service_representation_enabled,
        )
        .to_lowercase();

        let enhanced_metrics = EnhancedMetrics::new(metrics_aggregator, Arc::clone(&config));
        enhanced_metrics.start_usage_metrics_task(); // starts the long-running task that monitors usage metrics (fd_use, threads_use, tmp_used)

        Processor {
            context_buffer: ContextBuffer::default(),
            inferrer: SpanInferrer::new(Arc::clone(&config)),
            propagator,
            enhanced_metrics,
            aws_config,
            tracer_detected: false,
            runtime: None,
            config: Arc::clone(&config),
            service,
            resource,
            dynamic_tags: HashMap::new(),
            active_invocations: 0,
            awaiting_first_invocation: false,
            durable_context_tx,
            restore_time: None,
            init_duration_metric_emitted: false,
            dsm_processor: None,
            dsm_processed_request_ids: HashSet::new(),
            first_invocation_metric_status: FirstInvocationMetricStatus::Pending,
        }
    }

    /// Attach an extension-side DSM consume processor. Called during startup only
    /// when `DD_DATA_STREAMS_ENABLED` is set.
    pub fn set_dsm_processor(
        &mut self,
        dsm_processor: Arc<crate::traces::data_streams::DsmProcessor>,
    ) {
        self.dsm_processor = Some(dsm_processor);
    }

    /// Called for the Invoke event from `/next`. Sets up the invocation unless
    /// `PlatformStart` was processed first and already did.
    ///
    pub fn on_invoke_event(&mut self, request_id: String) {
        self.start_invocation(request_id);
    }

    /// Sets up the invocation: creates its context, sets the init tags, starts the enhanced
    /// metrics, counts the invocation and pairs the tracer's start-invocation call.
    ///
    /// In On-Demand mode the Invoke event and `PlatformStart` reach the processor in either
    /// order, so both call this and the first one does the setup. Managed Instance mode has no
    /// Invoke event, so `PlatformStart` always does it. Only this function creates a context
    /// with a request ID, so an existing context means the setup already ran. The context is
    /// released at `platform.report`, which Lambda sends only after the extension's next `/next`
    /// call, so the second of the two events always finds it.
    fn start_invocation(&mut self, request_id: String) {
        if self.context_buffer.get(&request_id).is_some() {
            return;
        }

        // See `first_invocation_metric_status`.
        let is_first_on_demand_invocation = !self.aws_config.is_managed_instance_mode()
            && matches!(
                self.first_invocation_metric_status,
                FirstInvocationMetricStatus::Pending | FirstInvocationMetricStatus::InitStartSeen
            );
        // Only hold back if `platform.initStart` hasn't already resolved the durable tag.
        let should_hold_back_invocation_metric = matches!(
            self.first_invocation_metric_status,
            FirstInvocationMetricStatus::Pending
        ) && is_first_on_demand_invocation;

        // In Managed Instance mode, if awaiting the first invocation after init, find and update the empty context created on init start
        if self.aws_config.is_managed_instance_mode() && self.awaiting_first_invocation {
            if self
                .context_buffer
                .update_empty_context_request_id(&request_id)
            {
                debug!(
                    "Updated empty context from init start with request_id: {}",
                    request_id
                );
            } else {
                debug!("Expected empty context but not found, creating new context");
                let invocation_span =
                    create_empty_span(String::from("aws.lambda"), &self.resource, &self.service);
                self.set_init_tags();
                self.context_buffer
                    .start_context(&request_id, invocation_span);
            }
            self.awaiting_first_invocation = false;
        } else {
            let invocation_span =
                create_empty_span(String::from("aws.lambda"), &self.resource, &self.service);
            // Important! Call set_init_tags() before adding the invocation to the context buffer
            self.set_init_tags();
            self.context_buffer
                .start_context(&request_id, invocation_span);
        }

        let timestamp = std::time::UNIX_EPOCH
            .elapsed()
            .expect("can't poll clock, unrecoverable")
            .as_secs()
            .try_into()
            .unwrap_or_default();

        if self.config.ext.lambda_proc_enhanced_metrics {
            if self.aws_config.is_managed_instance_mode() {
                // In Managed Instance mode, track concurrent invocations
                self.active_invocations += 1;

                // Start monitoring on the first active invocation
                if self.active_invocations == 1 {
                    debug!("Starting usage metrics monitoring");
                    self.enhanced_metrics.resume_usage_metrics_monitoring();
                }
            } else {
                // In On-Demand mode, we reset metrics and resume monitoring on each invocation
                self.enhanced_metrics.restart_usage_metrics_monitoring();
            }

            // Collect offsets for network and cpu metrics
            let network_offset: Option<NetworkData> = proc::get_network_data().ok();
            let cpu_offset: Option<CPUData> = proc::get_cpu_data().ok();
            let uptime_offset: Option<f64> = proc::get_uptime().ok();

            let enhanced_metric_offsets = Some(EnhancedMetricData {
                network_offset,
                cpu_offset,
                uptime_offset,
                start_time: Instant::now(),
            });
            self.context_buffer
                .add_enhanced_metric_data(&request_id, enhanced_metric_offsets);
        }

        // Hold back the metric for a cold start in On-Demand mode; see `first_invocation_metric_status`.
        if should_hold_back_invocation_metric {
            self.first_invocation_metric_status = FirstInvocationMetricStatus::HeldBack(timestamp);
        } else {
            self.enhanced_metrics.increment_invocation_metric(timestamp);
            if is_first_on_demand_invocation {
                self.first_invocation_metric_status = FirstInvocationMetricStatus::Resolved;
            }
        }
        self.enhanced_metrics.set_invoked_received();

        // Both modes: check for buffered UniversalInstrumentationStart by request_id first.
        // Falls back to FIFO for on-demand when the tracer does not send the header.
        if let Some(buffered_event) = self
            .context_buffer
            .take_universal_instrumentation_start_for_request_id(&request_id)
        {
            debug!(
                "Found buffered UniversalInstrumentationStart for request_id: {}",
                request_id
            );
            self.process_on_universal_instrumentation_start(
                request_id.clone(),
                buffered_event.headers,
                buffered_event.payload_value,
            );
        } else if !self.aws_config.is_managed_instance_mode() {
            // ON-DEMAND MODE FIFO fallback: for tracers that do not send request_id headers.
            if let Some((headers, payload_value)) =
                self.context_buffer.pair_invoke_event(&request_id)
            {
                self.process_on_universal_instrumentation_start(
                    request_id.clone(),
                    headers,
                    payload_value,
                );
            }
        }

        // Merge a tracer span that arrived before this context existed, after the start
        // event so its tags win as they do when it arrives in order.
        self.context_buffer.add_pending_tracer_span(&request_id);
    }

    /// Flushes the metric held back by `on_invoke_event`, if any.
    fn flush_pending_first_invocation_metric(&mut self) {
        if let FirstInvocationMetricStatus::HeldBack(timestamp) =
            self.first_invocation_metric_status
        {
            self.enhanced_metrics.increment_invocation_metric(timestamp);
            self.first_invocation_metric_status = FirstInvocationMetricStatus::Resolved;
        }
    }

    /// On the first invocation, determine if it's a cold start or proactive init.
    ///
    /// For every other invocation, it will always be warm start.
    ///
    fn set_init_tags(&mut self) {
        let mut proactive_initialization = false;
        let mut cold_start = false;

        // If it's empty, then we are in a cold start
        if self.context_buffer.is_empty() {
            if self.aws_config.is_snapstart() {
                match self.restore_time {
                    None => {
                        // PlatformRestoreStart hasn't arrived yet — restore and invoke
                        // happened close together, so this is a cold start (not proactive).
                        cold_start = true;
                    }
                    Some(restore_time) => {
                        let now = Instant::now();
                        let time_since_restore = now.duration_since(restore_time);
                        if time_since_restore.as_millis()
                            > PROACTIVE_INITIALIZATION_THRESHOLD_MS.into()
                        {
                            proactive_initialization = true;
                        } else {
                            cold_start = true;
                        }
                    }
                }
            } else {
                let now = Instant::now();
                let time_since_sandbox_init = now.duration_since(self.aws_config.sandbox_init_time);
                if time_since_sandbox_init.as_millis()
                    > PROACTIVE_INITIALIZATION_THRESHOLD_MS.into()
                {
                    proactive_initialization = true;
                } else {
                    cold_start = true;
                }
            }

            // Resolve runtime only once
            let runtime = resolve_runtime_from_proc(PROC_PATH, ETC_PATH);
            self.runtime = Some(runtime);
        }

        // Skip cold_start tag in Managed Instance mode
        // We don't want to send this tag for spans, as the experience
        // won't look good due to the time gap in the flame graph.
        if !self.aws_config.is_managed_instance_mode() {
            self.dynamic_tags
                .insert(String::from("cold_start"), cold_start.to_string());
        }

        if proactive_initialization {
            self.dynamic_tags.insert(
                String::from("proactive_initialization"),
                proactive_initialization.to_string(),
            );
        }

        if let Some(runtime) = &self.runtime {
            self.dynamic_tags
                .insert(String::from("runtime"), runtime.clone());
            self.enhanced_metrics.set_runtime_tag(runtime);
        }

        self.enhanced_metrics
            .set_init_tags(proactive_initialization, cold_start);
    }

    /// Called when the platform init starts.
    ///
    /// This is used to create a cold start span, since this telemetry event does not
    /// provide a `request_id`, we try to guess which invocation is the cold start.
    pub fn on_platform_init_start(&mut self, time: DateTime<Utc>, runtime_version: Option<String>) {
        if runtime_version
            .as_deref()
            .is_some_and(|rv| rv.contains("DurableFunction"))
        {
            self.enhanced_metrics.set_durable_function_tag();
        }
        if matches!(
            self.first_invocation_metric_status,
            FirstInvocationMetricStatus::Pending
        ) {
            self.first_invocation_metric_status = FirstInvocationMetricStatus::InitStartSeen;
        }
        // Flush the held-back metric now that the durable tag (if any) has been set.
        self.flush_pending_first_invocation_metric();

        let start_time: i64 = SystemTime::from(time)
            .duration_since(UNIX_EPOCH)
            .expect("time went backwards")
            .as_nanos()
            .try_into()
            .unwrap_or_default();

        // In Managed Instance mode, create a context with empty request_id which will be updated on the first platform start received.
        // In On-Demand mode, InitStart is received after the Invoke event, so we get the closest context by timestamp as it does not have a request_id.
        let context = if self.aws_config.is_managed_instance_mode() {
            let invocation_span =
                create_empty_span(String::from("aws.lambda"), &self.resource, &self.service);
            self.set_init_tags();
            self.context_buffer.start_context("", invocation_span);
            self.awaiting_first_invocation = true;

            self.context_buffer.get_mut(&String::new())
        } else {
            self.context_buffer.get_closest_mut(start_time)
        };

        let Some(context) = context else {
            debug!("Cannot process on platform init start, no invocation context found");
            return;
        };

        // Skip creating cold start span in Managed Instances
        // Although the telemetry is correct, we instead decide
        // to not send it since the flame graph would show a big
        // gap between the init and the first invocation.
        if self.aws_config.is_managed_instance_mode() {
            return;
        }

        // Create a cold start span
        let mut cold_start_span = create_empty_span(
            String::from("aws.lambda.cold_start"),
            &self.resource,
            &self.service,
        );
        cold_start_span.span_id = generate_span_id();
        cold_start_span.start = start_time;
        context.cold_start_span = Some(cold_start_span);
    }

    /// Given the duration of the platform init report, set the init duration metric.
    ///
    #[allow(clippy::cast_possible_truncation)]
    pub fn on_platform_init_report(
        &mut self,
        init_type: InitType,
        duration_ms: f64,
        timestamp: i64,
    ) {
        // `platform.initReport` is the primary source for the init duration metric and carries the exact `init_type`.
        // If the init duration metric has already been emitted, it means the init report event was received late /
        // the platform report event with init duration was received first.
        // In this case, we skip emitting the init duration metric from the platform init report event, to prevent double counting.
        if self.init_duration_metric_emitted {
            debug!(
                "Skipping init duration metric on PlatformInitReport, metric was already emitted on PlatformReport"
            );
        } else {
            self.enhanced_metrics
                .set_init_duration_metric(init_type, duration_ms, timestamp);
            self.init_duration_metric_emitted = true;
        }

        // In Managed Instance mode, find the context with empty request_id
        // In On-Demand mode, find the closest context by timestamp since we do not have the request_id
        let context = if self.aws_config.is_managed_instance_mode() {
            self.context_buffer.get_mut(&String::new())
        } else {
            self.context_buffer.get_closest_mut(timestamp)
        };

        let Some(context) = context else {
            debug!("Cannot process on platform init report, no invocation context found");
            return;
        };

        // Add duration to cold start span
        if let Some(cold_start_span) = &mut context.cold_start_span {
            // `round` is intentionally meant to be a whole integer
            cold_start_span.duration = (duration_ms * MS_TO_NS) as i64;
        }
    }

    /// Called when the `SnapStart` restore phase starts.
    ///
    /// This is used to create a `snapstart_restore` span, since this telemetry event does not
    /// provide a `request_id`, we try to guess which invocation is the restore similar to init.
    pub fn on_platform_restore_start(&mut self, time: DateTime<Utc>) {
        self.restore_time = Some(Instant::now());

        let start_time: i64 = SystemTime::from(time)
            .duration_since(UNIX_EPOCH)
            .expect("time went backwards")
            .as_nanos()
            .try_into()
            .unwrap_or_default();

        // Get the closest context
        let Some(context) = self.context_buffer.get_closest_mut(start_time) else {
            debug!("Cannot process on platform restore start, no invocation context found");
            return;
        };

        // Create a SnapStart restore span
        let mut snapstart_restore_span = create_empty_span(
            String::from("aws.lambda.snapstart_restore"),
            &self.resource,
            &self.service,
        );
        snapstart_restore_span.span_id = generate_span_id();
        snapstart_restore_span.start = start_time;
        context.snapstart_restore_span = Some(snapstart_restore_span);
    }

    /// Given the duration of the platform restore report, set the snapstart restore duration.
    ///
    #[allow(clippy::cast_possible_truncation)]
    pub fn on_platform_restore_report(&mut self, duration_ms: f64, timestamp: i64) {
        self.enhanced_metrics
            .set_snapstart_restore_duration_metric(duration_ms, timestamp);

        let Some(context) = self.context_buffer.get_closest_mut(timestamp) else {
            debug!("Cannot process on platform restore report, no invocation context found");
            return;
        };

        if let Some(snapstart_restore_span) = &mut context.snapstart_restore_span {
            // `round` is intentionally meant to be a whole integer
            snapstart_restore_span.duration = (duration_ms * MS_TO_NS) as i64;
        }
    }

    /// Given a `request_id` and the time of the platform start, sets up the invocation if the
    /// Invoke event hasn't yet, and adds the start time to its context.
    ///
    pub fn on_platform_start(&mut self, request_id: String, time: DateTime<Utc>) {
        self.start_invocation(request_id.clone());

        let start_time: i64 = SystemTime::from(time)
            .duration_since(UNIX_EPOCH)
            .expect("time went backwards")
            .as_nanos()
            .try_into()
            .unwrap_or_default();
        self.context_buffer.add_start_time(&request_id, start_time);
    }

    #[must_use]
    pub fn is_managed_instance_mode(&self) -> bool {
        self.aws_config.is_managed_instance_mode()
    }

    #[allow(clippy::too_many_arguments)]
    #[allow(clippy::cast_possible_truncation)]
    pub async fn on_platform_runtime_done(
        &mut self,
        request_id: &String,
        metrics: RuntimeDoneMetrics,
        status: Status,
        error_type: Option<String>,
        tags_provider: Arc<provider::Provider>,
        trace_sender: Arc<SendingTraceProcessor>,
        timestamp: i64,
    ) {
        // Set the runtime duration metric
        self.enhanced_metrics
            .set_runtime_done_metrics(&metrics, timestamp);

        if status != Status::Success {
            // Increment the error metric
            self.enhanced_metrics.increment_errors_metric(timestamp);

            // Increment the error type metric
            if status == Status::Timeout {
                self.enhanced_metrics.increment_timeout_metric(timestamp);
            }

            if status == Status::Error && error_type == Some("Runtime.OutOfMemory".to_string()) {
                debug!(
                    "Invocation Processor | PlatformRuntimeDone | Got Runtime.OutOfMemory. Incrementing OOM metric."
                );
                self.try_increment_oom_metric(Some(request_id), timestamp);
            }
        }

        // In On-Demand mode, pause monitoring between invocations and emit the metrics on each invocation
        if !self.aws_config.is_managed_instance_mode() {
            self.enhanced_metrics.set_max_enhanced_metrics();
            if self.discard_late_metric_window(request_id, metrics.duration_ms) {
                self.enhanced_metrics.pause_usage_metrics_monitoring();
            } else {
                self.enhanced_metrics.set_usage_enhanced_metrics();
            }
        }

        self.context_buffer
            .add_runtime_duration(request_id, metrics.duration_ms);

        // Both modes: check for buffered UniversalInstrumentationEnd by request_id first.
        // Falls back to FIFO for on-demand when the tracer does not send the header.
        if let Some(buffered_event) = self
            .context_buffer
            .take_universal_instrumentation_end_for_request_id(request_id)
        {
            debug!(
                "Found buffered UniversalInstrumentationEnd for request_id: {}",
                request_id
            );
            self.process_on_universal_instrumentation_end(
                request_id.clone(),
                buffered_event.headers,
                buffered_event.payload_value,
            );
        } else if !self.aws_config.is_managed_instance_mode() {
            // ON-DEMAND MODE FIFO fallback: for tracers that do not send request_id headers.
            if let Some((headers, payload)) = self
                .context_buffer
                .pair_platform_runtime_done_event(request_id)
            {
                self.process_on_universal_instrumentation_end(request_id.clone(), headers, payload);
            }
        }

        self.process_on_platform_runtime_done(request_id, status, tags_provider, trace_sender)
            .await;
    }

    /// When the invocation's metric window opened too late to measure the run (see
    /// `metric_window_is_late`), discards its `/proc` snapshots so that the `/proc` enhanced
    /// metrics are skipped, and returns true so that the caller skips the usage metrics too.
    ///
    /// This happens when the invocation's first event is handled after the function has finished:
    /// a late Invoke, or a `PlatformStart` that arrives in the same telemetry batch as
    /// `PlatformRuntimeDone`.
    fn discard_late_metric_window(
        &mut self,
        request_id: &String,
        runtime_duration_ms: f64,
    ) -> bool {
        let Some(context) = self.context_buffer.get_mut(request_id) else {
            return false;
        };
        let Some(window) = &context.enhanced_metric_data else {
            return false;
        };
        let open_for = window.start_time.elapsed();
        if !metric_window_is_late(open_for, runtime_duration_ms) {
            return false;
        }
        debug!(
            "Invocation Processor | PlatformRuntimeDone | Skipping usage and /proc enhanced metrics for {request_id}: the metric window was open for {open_for:?}, and the run took {runtime_duration_ms} ms"
        );
        context.enhanced_metric_data = None;
        true
    }

    async fn process_on_platform_runtime_done(
        &mut self,
        request_id: &String,
        status: Status,
        tags_provider: Arc<provider::Provider>,
        trace_sender: Arc<SendingTraceProcessor>,
    ) {
        let context = self.enrich_ctx_at_platform_done(request_id, status);

        if self.tracer_detected {
            if let Some(ctx) = context
                && ctx.invocation_span.trace_id != 0
                && ctx.invocation_span.span_id != 0
            {
                self.send_ctx_spans(&tags_provider, &trace_sender, ctx)
                    .await;
            }
        } else {
            self.send_cold_start_span(&tags_provider, &trace_sender)
                .await;
        }
    }

    fn enrich_ctx_at_platform_done(
        &mut self,
        request_id: &String,
        status: Status,
    ) -> Option<Context> {
        let tracer_detected = self.tracer_detected;
        let Some(context) = self.context_buffer.get_mut(request_id) else {
            debug!(
                "Cannot process on platform runtime done, no invocation context found for request_id: {request_id}"
            );
            return None;
        };
        context.runtime_done_received = true;

        // Handle timeout error case
        if status == Status::Timeout {
            if context.invocation_span.trace_id == 0 {
                context.invocation_span.trace_id = generate_span_id();
            }
            if context.invocation_span.span_id == 0 {
                context.invocation_span.span_id = generate_span_id();
            }
            context.invocation_span.error = 1; // Mark as error
            context.invocation_span.meta.insert(
                "error.msg".to_string(),
                "Datadog detected a Timeout".to_string(),
            );
            context
                .invocation_span
                .meta
                .insert("error.type".to_string(), "Timeout".to_string());
        }

        // Process enhanced metrics if available
        if let Some(offsets) = &context.enhanced_metric_data {
            self.enhanced_metrics.set_cpu_utilization_enhanced_metrics(
                offsets.cpu_offset.clone(),
                offsets.uptime_offset,
            );
        }

        // Add dynamic and trigger tags
        context
            .invocation_span
            .meta
            .extend(self.dynamic_tags.clone());

        if let Some(trigger_tags) = context.inferred.get_trigger_tags() {
            context.invocation_span.meta.extend(trigger_tags);
        }

        // Ensure _dd.appsec.enabled is present on the invocation span when AAP is enabled.
        // complete_inferred_spans (called below) propagates this metric from the invocation
        // span to the inferred trigger span. AppSec's process_span will set it again from the
        // security context when it runs, but this baseline guarantees the tag is always present
        // even when the context cannot be found at flush time.
        if self.config.ext.serverless_appsec_enabled {
            context
                .invocation_span
                .metrics
                .entry("_dd.appsec.enabled".to_string())
                .or_insert(1.0);
        }

        self.inferrer
            .complete_inferred_spans(&mut context.inferred, &context.invocation_span);

        // Handle cold start span if present. Timeout handling can synthesize an
        // invocation trace ID even when no tracer is installed; that must not
        // make the cold start span sendable. Node/Python load spans set the
        // cold start trace ID directly via set_cold_start_span_trace_id.
        if let Some(cold_start_span) = &mut context.cold_start_span
            && context.invocation_span.trace_id != 0
            && tracer_detected
        {
            cold_start_span.trace_id = context.invocation_span.trace_id;
            cold_start_span.parent_id = context.invocation_span.parent_id;
        }

        // Handle snapstart restore span if present
        if let Some(snapstart_restore_span) = &mut context.snapstart_restore_span
            && context.invocation_span.trace_id != 0
        {
            snapstart_restore_span.trace_id = context.invocation_span.trace_id;
            snapstart_restore_span.parent_id = context.invocation_span.parent_id;
        }
        Some(context.clone())
    }

    pub async fn send_ctx_spans(
        &mut self,
        tags_provider: &Arc<provider::Provider>,
        trace_sender: &Arc<SendingTraceProcessor>,
        context: Context,
    ) {
        // Capture before `get_ctx_spans` consumes `context`.
        let client_computed_stats = context.client_computed_stats;
        let span_pointers = context.inferred.span_pointers.clone();
        let (traces, body_size) = Self::get_ctx_spans(context);
        self.send_spans(
            traces,
            body_size,
            tags_provider,
            trace_sender,
            client_computed_stats,
            span_pointers,
        )
        .await;
    }

    fn release_invocation_context(&mut self, request_id: &String) {
        // Release the context now that all processing for this invocation is complete.
        // This prevents unbounded memory growth across warm invocations.
        self.context_buffer.remove(request_id);
        // Prune DSM idempotency state at the same lifecycle boundary as the context,
        // not on flush. A flush can happen while an invocation is still active.
        self.dsm_processed_request_ids.remove(request_id);
        // Prune the corresponding reparenting entry so that update_reparenting does not
        // warn about a missing context for already-completed invocations.
        self.context_buffer
            .sorted_reparenting_info
            .retain(|info| info.request_id != *request_id);
        trace!(
            "Context released (buffer size after remove: {})",
            self.context_buffer.size()
        );
    }

    fn get_ctx_spans(context: Context) -> (Vec<Span>, usize) {
        let mut body_size = std::mem::size_of_val(&context.invocation_span);
        let mut traces = vec![context.invocation_span.clone()];

        if let Some(inferred_span) = &context.inferred.inferred_span {
            body_size += std::mem::size_of_val(inferred_span);
            traces.push(inferred_span.clone());
        }

        if let Some(ws) = &context.inferred.wrapped_inferred_span {
            body_size += std::mem::size_of_val(ws);
            traces.push(ws.clone());
        }

        // SnapStart includes telemetry events from Init (Cold Start).
        // However, these Init events are from when the snapshot was created and
        // not when the lambda sandbox is actually created.
        // So, if we have a snapstart restore span, use it instead of cold start span.
        if let Some(snapstart_restore_span) = &context.snapstart_restore_span {
            body_size += std::mem::size_of_val(snapstart_restore_span);
            traces.push(snapstart_restore_span.clone());
        } else if let Some(cold_start_span) = &context.cold_start_span {
            body_size += std::mem::size_of_val(cold_start_span);
            traces.push(cold_start_span.clone());
        }

        (traces, body_size)
    }

    /// For Node/Python: Updates the cold start span with the given trace ID.
    /// Returns the Span ID of the cold start span so we can reparent the `aws.lambda.load` span.
    pub fn set_cold_start_span_trace_id(&mut self, trace_id: u64) -> Option<u64> {
        if let Some(cold_start_context) = self.context_buffer.get_context_with_cold_start()
            && let Some(cold_start_span) = &mut cold_start_context.cold_start_span
        {
            if cold_start_span.trace_id == 0 {
                cold_start_span.trace_id = trace_id;
            }

            return Some(cold_start_span.span_id);
        }

        None
    }

    /// For Node/Python: Sends the cold start span to the trace agent.
    async fn send_cold_start_span(
        &mut self,
        tags_provider: &Arc<provider::Provider>,
        trace_sender: &Arc<SendingTraceProcessor>,
    ) {
        if let Some(cold_start_context) = self.context_buffer.get_context_with_cold_start()
            && let Some(cold_start_span) = &mut cold_start_context.cold_start_span
        {
            if cold_start_span.trace_id == 0 {
                debug!("Not sending cold start span because trace ID is unset.");
                return;
            }

            let traces = vec![cold_start_span.clone()];
            let body_size = size_of_val(cold_start_span);

            // The cold start span is extension-generated and not tied to a tracer's stats
            // signal, so the backend should compute its stats unless the extension does.
            self.send_spans(traces, body_size, tags_provider, trace_sender, false, None)
                .await;
        }
    }

    /// Used by universally instrumented runtimes to send context spans:
    /// invocation span, inferred span(s), & cold start span.
    /// Used by Node+Python to send cold start span.
    async fn send_spans(
        &mut self,
        traces: Vec<Span>,
        body_size: usize,
        tags_provider: &Arc<provider::Provider>,
        trace_sender: &Arc<SendingTraceProcessor>,
        client_computed_stats: bool,
        span_pointers: Option<Vec<SpanPointer>>,
    ) {
        // todo: figure out what to do here
        // `client_computed_stats` is propagated from the tracer's placeholder span so the
        // downstream `ChunkProcessor` (reused via `send_processed_traces` -> `process_traces`)
        // stamps `_dd.compute_stats` on these extension-generated spans consistently with Path A.
        let header_tags = tracer_header_tags::TracerHeaderTags {
            lang: "",
            lang_version: "",
            lang_interpreter: "",
            lang_vendor: "",
            tracer_version: "",
            container_id: "",
            generic: tracer_header_tags::TracerGenericTags {
                client_computed_stats,
                ..Default::default()
            },
        };

        if let Err(e) = trace_sender
            .send_processed_traces(
                self.config.clone(),
                tags_provider.clone(),
                header_tags,
                vec![traces],
                body_size,
                span_pointers,
            )
            .await
        {
            debug!("Failed to send context spans to agent: {e}");
        }
    }

    /// Given a `request_id` and the duration in milliseconds of the platform report,
    /// calculate the duration of the runtime if the `request_id` is found in the context buffer.
    ///
    /// If the `request_id` is not found in the context buffer, return `None`.
    /// If the `runtime_duration_ms` hasn't been seen, return `None`.
    ///
    #[allow(clippy::too_many_arguments)]
    pub async fn on_platform_report(
        &mut self,
        request_id: &String,
        metrics: ReportMetrics,
        timestamp: i64,
        status: Status,
        error_type: Option<String>,
        spans: Option<Vec<crate::extension::telemetry::events::TelemetrySpan>>,
        tags_provider: Arc<provider::Provider>,
        trace_sender: Arc<SendingTraceProcessor>,
    ) {
        // Set the report log metrics
        self.enhanced_metrics
            .set_report_log_metrics(&metrics, timestamp);

        match metrics {
            ReportMetrics::ManagedInstance(metric) => {
                self.handle_managed_instance_report(
                    request_id,
                    metric,
                    timestamp,
                    status,
                    error_type,
                    spans,
                    tags_provider,
                    trace_sender,
                )
                .await;
            }
            ReportMetrics::OnDemand(metrics) => {
                self.handle_ondemand_report(request_id, metrics, timestamp, status);
            }
        }

        // Set Network and CPU time metrics
        if let Some(context) = self.context_buffer.get(request_id)
            && let Some(offsets) = &context.enhanced_metric_data
        {
            self.enhanced_metrics
                .set_network_enhanced_metrics(offsets.network_offset);
            self.enhanced_metrics
                .set_cpu_time_enhanced_metrics(offsets.cpu_offset.clone());
        }

        self.release_invocation_context(request_id);
    }

    /// Handles Managed Instance mode platform report processing.
    ///
    /// In Managed Instance mode, platform.runtimeDone events are not sent, so this function
    /// synthesizes a `RuntimeDone` event from the platform.report metrics.
    #[allow(clippy::too_many_arguments)]
    async fn handle_managed_instance_report(
        &mut self,
        request_id: &String,
        metric: ManagedInstanceReportMetrics,
        timestamp: i64,
        status: Status,
        error_type: Option<String>,
        spans: Option<Vec<crate::extension::telemetry::events::TelemetrySpan>>,
        tags_provider: Arc<provider::Provider>,
        trace_sender: Arc<SendingTraceProcessor>,
    ) {
        // Managed Instance mode doesn't have platform.runtimeDone event, so we synthesize it from platform.report
        // Try to get duration from responseLatency span, otherwise fall back to metric.duration_ms
        let duration_ms = spans
            .as_ref()
            .and_then(|span_vec| {
                span_vec
                    .iter()
                    .find(|span| span.name == "responseLatency")
                    .map(|span| span.duration_ms)
            })
            .unwrap_or(metric.duration_ms);

        let runtime_done_metrics = RuntimeDoneMetrics {
            duration_ms,
            produced_bytes: None,
        };

        // Track concurrent invocations - decrement after handling report
        if self.active_invocations > 0 {
            self.active_invocations -= 1;
        } else {
            debug!("Active invocations already at 0, not updating active invocations");
        }

        // Only pause monitoring when there are no active invocations
        if self.active_invocations == 0 {
            debug!("No active invocations, pausing usage metrics monitoring");
            self.enhanced_metrics.pause_usage_metrics_monitoring();
        }

        // Only process if we have context for this request
        if self.context_buffer.get(request_id).is_some() {
            self.on_platform_runtime_done(
                request_id,
                runtime_done_metrics,
                status,
                error_type,
                tags_provider,
                trace_sender,
                timestamp,
            )
            .await;
        } else {
            debug!(
                "Received platform report for unknown request_id: {}",
                request_id
            );
        }
    }

    /// Handles `OnDemand` mode platform report processing.
    ///
    /// Processes OnDemand-specific metrics including OOM detection by memory-size
    /// equality and post-runtime duration calculation.
    fn handle_ondemand_report(
        &mut self,
        request_id: &String,
        metrics: OnDemandReportMetrics,
        timestamp: i64,
        status: Status,
    ) {
        // If the invocation hit the memory limit, increment the OOM metric. This catches
        // OOM-induced failures that don't surface through a runtime-specific log line or a
        // `Runtime.OutOfMemory` error_type — most notably the suppressed-init / timeout-at-cap
        // pattern reported in datadog-lambda-extension#1237 (Node). Best-effort dedup
        // against the other two detection paths is handled by `try_increment_oom_metric`
        // (it can still double-count in edge cases — see that function's doc).
        // A successful invocation can sit at the limit without running out of memory, for
        // example a JVM whose heap fills the memory size, so it is not counted.
        if status != Status::Success && metrics.max_memory_used_mb == metrics.memory_size_mb {
            debug!(
                "Invocation Processor | PlatformReport | Last invocation hit memory limit. Incrementing OOM metric."
            );
            self.try_increment_oom_metric(Some(request_id), timestamp);
        }

        // Calculate and set post-runtime duration if context is available
        if let Some(context) = self.context_buffer.get(request_id)
            && context.runtime_duration_ms != 0.0
        {
            let post_runtime_duration_ms = metrics.duration_ms - context.runtime_duration_ms;
            self.enhanced_metrics
                .set_post_runtime_duration_metric(post_runtime_duration_ms, timestamp);
        }

        // Fallback for the init duration metric. The `platform.initReport` event is the primary source for the init duration metric,
        // but in case it does not arrive / arrives late, we fall back to the `init_duration_ms` field on `platform.report`.
        // If the init duration metric has already been emitted on the init report event, we skip emitting the metric here, to prevent double counting.
        if !self.init_duration_metric_emitted
            && let Some(init_duration_ms) = metrics.init_duration_ms
        {
            self.enhanced_metrics.set_init_duration_metric(
                InitType::OnDemand,
                init_duration_ms,
                timestamp,
            );
            self.init_duration_metric_emitted = true;
        }
    }

    pub fn on_shutdown_event(&mut self) {
        // Fallback flush in case the sandbox shuts down before it's otherwise flushed.
        self.flush_pending_first_invocation_metric();

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("unable to poll clock, unrecoverable")
            .as_secs();
        self.enhanced_metrics
            .set_shutdown_metric(i64::try_from(now).expect("can't convert now to i64"));
        self.enhanced_metrics
            .set_unused_init_metric(i64::try_from(now).expect("can't convert now to i64"));

        // In managed instance mode, emit sandbox-level usage metrics at shutdown
        if self.aws_config.is_managed_instance_mode() {
            self.enhanced_metrics.set_max_enhanced_metrics(); // Emit system limits (fd_max, threads_max, tmp_max)
            self.enhanced_metrics.set_usage_enhanced_metrics(); // Emit sandbox-wide peak usage
        }
    }

    /// If this method is called, it means that we are operating in a Universally Instrumented
    /// runtime. Therefore, we need to set the `tracer_detected` flag to `true`.
    ///
    pub fn on_universal_instrumentation_start(
        &mut self,
        headers: HashMap<String, String>,
        payload_value: Value,
        request_id: Option<String>,
    ) {
        self.tracer_detected = true;

        // Both modes: use request_id-based pairing when the tracer sends the header.
        if let Some(req_id) = request_id {
            debug!(
                "Processing UniversalInstrumentationStart for request_id: {}",
                req_id
            );
            if self.aws_config.is_managed_instance_mode()
                && self.context_buffer.get(&req_id).is_some()
            {
                // Managed Instance mode creates the invocation context from the
                // platform invoke event without enqueueing the request id in the
                // FIFO pairing queue. If the request-id-addressed context already
                // exists, process immediately instead of buffering forever.
                self.process_on_universal_instrumentation_start(req_id, headers, payload_value);
            } else if self
                .context_buffer
                .pair_universal_instrumentation_start_with_request_id(
                    &req_id,
                    &headers,
                    &payload_value,
                )
            {
                // Invoke event already happened, process immediately
                self.process_on_universal_instrumentation_start(req_id, headers, payload_value);
            } else {
                // Buffered for later pairing when Invoke event arrives
                debug!(
                    "Buffered UniversalInstrumentationStart for request_id: {}",
                    req_id
                );
            }
            return;
        }

        // Missing request_id: warn in Managed Instance mode (concurrent invocations make FIFO
        // unsafe), fall back to FIFO for on-demand.
        if self.aws_config.is_managed_instance_mode() {
            warn!(
                "Managed Instance: UniversalInstrumentationStart missing request_id header. \
                Falling back to FIFO pairing (may cause incorrect pairing with concurrent invocations)"
            );
        }

        // ON-DEMAND MODE FIFO fallback: for tracers that do not send request_id headers.
        if let Some(request_id) = self
            .context_buffer
            .pair_universal_instrumentation_start_event(&headers, &payload_value)
        {
            self.process_on_universal_instrumentation_start(request_id, headers, payload_value);
        }
    }

    fn process_on_universal_instrumentation_start(
        &mut self,
        request_id: String,
        headers: HashMap<String, String>,
        payload_value: Value,
    ) {
        // Infer the span for this specific invocation and store it on its own
        // Context. Computed before borrowing the context mutably.
        let inferred = self.inferrer.infer_span(&payload_value, &self.aws_config);

        let Some(context) = self.context_buffer.get_mut(&request_id) else {
            debug!("Cannot process on invocation start, no context for request_id: {request_id}");
            return;
        };
        context.inferred = inferred;

        // Tag the invocation span with the request payload
        if self.config.ext.capture_lambda_payload {
            let metadata = get_metadata_from_value(
                "function.request",
                &payload_value,
                0,
                self.config.ext.capture_lambda_payload_max_depth,
            );
            context.invocation_span.meta.extend(metadata);
        }

        context.extracted_span_context =
            Self::extract_span_context(&headers, &payload_value, Arc::clone(&self.propagator));

        // Set the extracted trace context to the spans
        if let Some(sc) = &context.extracted_span_context {
            #[allow(clippy::cast_possible_truncation)] // Datadog protocol uses lower 64 bits
            {
                context.invocation_span.trace_id = sc.trace_id as u64;
            }
            context.invocation_span.parent_id = sc.span_id;

            // Set the right data to the correct root level span,
            // If there's an inferred span, then that should be the root.
            if context.inferred.inferred_span.is_some() {
                context.inferred.set_parent_id(sc.span_id);
                context.inferred.extend_meta(sc.tags.clone());
            } else {
                context.invocation_span.meta.extend(sc.tags.clone());
            }
        }

        // If we have an inferred span, set the invocation span parent id
        // to be the inferred span id, even if we don't have an extracted trace context
        if let Some(inferred_span) = &context.inferred.inferred_span {
            context.invocation_span.parent_id = inferred_span.span_id;
        }

        self.record_dsm_consume_from_payload(request_id, &payload_value);
    }

    pub fn record_dsm_consume_from_payload(&mut self, request_id: String, payload_value: &Value) {
        // Extension-side DSM: record a consume (`direction:in`) checkpoint for
        // DSM-eligible event sources, continuing any inbound pathway context.
        if let Some(dsm) = self.dsm_processor.as_ref() {
            if self.dsm_processed_request_ids.insert(request_id.clone()) {
                debug!("DSM: extraction hook fired for request {request_id}");
                let identified =
                    crate::lifecycle::invocation::triggers::IdentifiedTrigger::from_value(
                        payload_value,
                    );
                if let Some(trigger) = SpanInferrer::get_trigger_type(identified) {
                    // Batched sources (SQS/SNS/Kinesis) yield one checkpoint per
                    // record so every message's pathway context is captured.
                    let checkpoints = trigger.get_dsm_checkpoints(payload_value);
                    if checkpoints.is_empty() {
                        debug!(
                            "DSM: identified trigger is not DSM-eligible, skipping consume checkpoint"
                        );
                    } else {
                        debug!(
                            "DSM: trigger is DSM-eligible, {} record(s)",
                            checkpoints.len()
                        );
                        for mut checkpoint in checkpoints {
                            resolve_dsm_eventbridge_exchange(
                                &mut checkpoint.edge_tags,
                                self.config.ext.dsm_exchange_name.as_deref(),
                            );
                            apply_dsm_kafka_group_fallback(
                                &mut checkpoint.edge_tags,
                                self.config.ext.dsm_kafka_group.as_deref(),
                            );
                            debug!(
                                "DSM: recording consume checkpoint edge_tags={:?}",
                                checkpoint.edge_tags
                            );
                            dsm.record_consume(
                                &checkpoint.edge_tags,
                                &checkpoint.carrier,
                                checkpoint.payload_size_bytes,
                            );
                        }
                    }
                } else {
                    debug!("DSM: no trigger identified for payload, skipping consume checkpoint");
                }
            } else {
                debug!(
                    "DSM: consume checkpoint already recorded for request {request_id}, skipping"
                );
            }
        } else {
            debug!("DSM: no DSM processor available, skipping consume checkpoint");
        }
    }

    pub fn add_reparenting(&mut self, request_id: String, span_id: u64, parent_id: u64) {
        for rep_info in &self.context_buffer.sorted_reparenting_info {
            if rep_info.request_id == request_id {
                warn!("Reparenting already exists for request_id: {request_id}, ignoring new one");
                return;
            }
        }
        if self.context_buffer.sorted_reparenting_info.len()
            == self.context_buffer.sorted_reparenting_info.capacity()
        {
            self.context_buffer.sorted_reparenting_info.pop_front();
        }

        self.context_buffer
            .sorted_reparenting_info
            .push_back(ReparentingInfo {
                request_id: request_id.clone(),
                invocation_span_id: span_id,
                parent_id_to_reparent: parent_id,
                guessed_trace_id: 0,
                needs_trace_id: true,
            });
    }

    #[must_use]
    pub fn get_reparenting_info(&self) -> VecDeque<ReparentingInfo> {
        self.context_buffer.sorted_reparenting_info.clone()
    }

    pub fn update_reparenting(
        &mut self,
        reparenting_info: VecDeque<ReparentingInfo>,
    ) -> Vec<Context> {
        let mut ctx_to_send = Vec::new();
        for rep_info in reparenting_info {
            if let Some(ctx) = self.context_buffer.get_mut(&rep_info.request_id) {
                let mut span_updated = false;
                if ctx.invocation_span.span_id == 0 {
                    ctx.invocation_span.span_id = rep_info.invocation_span_id;
                    debug!(
                        "Set invocation span id to {} for request_id: {}",
                        rep_info.guessed_trace_id, rep_info.request_id
                    );
                    span_updated = true;
                }
                if ctx.invocation_span.trace_id == 0 {
                    ctx.invocation_span.trace_id = rep_info.guessed_trace_id;
                    debug!(
                        "Set trace id to {} for request_id: {}",
                        rep_info.guessed_trace_id, rep_info.request_id
                    );
                    span_updated = true;
                }
                if span_updated
                    && ctx.invocation_span.span_id != 0
                    && ctx.invocation_span.trace_id != 0
                    && ctx.runtime_done_received
                {
                    ctx_to_send.push(ctx.clone());
                }
            } else {
                warn!(
                    "Mismatched request info. Context not found for request_id: {}",
                    rep_info.request_id
                );
            }

            if let Some(existing_info) = self
                .context_buffer
                .sorted_reparenting_info
                .iter_mut()
                .find(|info| info.request_id == rep_info.request_id)
            {
                existing_info.needs_trace_id = rep_info.needs_trace_id;
                existing_info.guessed_trace_id = rep_info.guessed_trace_id;
            }
        }
        ctx_to_send
    }

    pub fn extract_span_context(
        headers: &HashMap<String, String>,
        payload_value: &Value,
        propagator: Arc<DatadogCompositePropagator>,
    ) -> Option<SpanContext> {
        if let Some(sc) =
            span_inferrer::extract_span_context(payload_value, Arc::clone(&propagator))
        {
            return Some(sc);
        }

        if let Some(sc) = payload_value
            .get("request")
            .and_then(|req| req.get("headers"))
            .and_then(|headers| propagator.extract(&JsonCarrier(headers)))
        {
            debug!("Extracted trace context from event.request.headers");
            return Some(sc);
        }

        if let Some(payload_headers) = payload_value.get("headers")
            && let Some(sc) = propagator.extract(&JsonCarrier(payload_headers))
        {
            debug!("Extracted trace context from event headers");
            return Some(sc);
        }

        if let Some(sc) = propagator.extract(headers) {
            debug!("Extracted trace context from headers");
            return Some(sc);
        }

        None
    }

    /// Given trace context information, set it to the current span.
    ///
    pub fn on_universal_instrumentation_end(
        &mut self,
        headers: HashMap<String, String>,
        payload_value: Value,
        request_id: Option<String>,
    ) {
        // Both modes: use request_id-based pairing when the tracer sends the header.
        if let Some(req_id) = request_id {
            debug!(
                "Processing UniversalInstrumentationEnd for request_id: {}",
                req_id
            );
            if self
                .context_buffer
                .pair_universal_instrumentation_end_with_request_id(
                    &req_id,
                    &headers,
                    &payload_value,
                )
            {
                // PlatformRuntimeDone already happened, process immediately
                self.process_on_universal_instrumentation_end(req_id, headers, payload_value);
            } else {
                // Buffered for later pairing when PlatformRuntimeDone arrives
                debug!(
                    "Buffered UniversalInstrumentationEnd for request_id: {}",
                    req_id
                );
            }
            return;
        }

        // Missing request_id: warn in Managed Instance mode (concurrent invocations make FIFO
        // unsafe), fall back to FIFO for on-demand.
        if self.aws_config.is_managed_instance_mode() {
            warn!(
                "Managed Instance: UniversalInstrumentationEnd missing request_id header. \
                Falling back to FIFO pairing (may cause incorrect pairing with concurrent invocations)"
            );
        }

        // ON-DEMAND MODE FIFO fallback: for tracers that do not send request_id headers.
        // If `PlatformRuntimeDone` event happened first, process
        if let Some(request_id) = self
            .context_buffer
            .pair_universal_instrumentation_end_event(&headers, &payload_value)
        {
            self.process_on_universal_instrumentation_end(request_id, headers, payload_value);
        }
    }

    fn process_on_universal_instrumentation_end(
        &mut self,
        request_id: String,
        headers: HashMap<String, String>,
        payload_value: Value,
    ) {
        let Some(context) = self.context_buffer.get_mut(&request_id) else {
            debug!("Cannot process on invocation end, no context for request_id: {request_id}");
            return;
        };

        // Tag the invocation span with the request payload
        if self.config.ext.capture_lambda_payload {
            let metadata = get_metadata_from_value(
                "function.response",
                &payload_value,
                0,
                self.config.ext.capture_lambda_payload_max_depth,
            );
            context.invocation_span.meta.extend(metadata);
        }

        if let Some(status_code) = payload_value.get("statusCode").and_then(Value::as_i64) {
            let status_code_as_string = status_code.to_string();
            context.invocation_span.meta.insert(
                "http.status_code".to_string(),
                status_code_as_string.clone(),
            );

            if status_code_as_string.len() == 3 && status_code_as_string.starts_with('5') {
                context.invocation_span.error = 1;
            }

            // If we have an inferred span, set the status code to it
            context.inferred.set_status_code(status_code_as_string);
        }

        let mut trace_id: u64 = 0;
        let mut parent_id: u64 = 0;
        let mut tags: HashMap<String, String> = HashMap::new();

        // If we have a trace context, this means we got it from
        // distributed tracing
        if let Some(sc) = &context.extracted_span_context {
            #[allow(clippy::cast_possible_truncation)] // Datadog protocol uses lower 64 bits
            {
                trace_id = sc.trace_id as u64;
            }
            parent_id = sc.span_id;
            tags.extend(sc.tags.clone());
        }

        // We are the root span, so we should extract the trace context
        // from the tracer, which has sent it through end invocation headers
        if trace_id == 0 {
            // Extract trace context from headers manually
            if let Some(header) = headers.get(DATADOG_TRACE_ID_KEY) {
                trace_id = header.parse::<u64>().unwrap_or(0);
            }

            if let Some(header) = headers.get(DATADOG_PARENT_ID_KEY) {
                parent_id = header.parse::<u64>().unwrap_or(0);
            }

            if let Some(priority_str) = headers.get(DATADOG_SAMPLING_PRIORITY_KEY)
                && let Ok(priority) = priority_str.parse::<f64>()
            {
                context
                    .invocation_span
                    .metrics
                    .insert(TAG_SAMPLING_PRIORITY.to_string(), priority);
            }

            // Extract _dd.p.* propagation tags from x-datadog-tags header
            let carrier_tags = headers.get(DATADOG_TAGS_KEY).map_or("", String::as_str);
            tags = crate::traces::propagation::extract_propagation_tags(carrier_tags);
        }

        // We should always use the generated span id from the tracer
        if let Some(header) = headers.get(DATADOG_SPAN_ID_KEY) {
            context.invocation_span.span_id = header.parse::<u64>().unwrap_or(0);
        }

        if trace_id == 0 {
            trace_id = context.invocation_span.trace_id;
        }
        context.invocation_span.trace_id = trace_id;

        if context.inferred.inferred_span.is_some() {
            context.inferred.extend_meta(tags);
        } else {
            context.invocation_span.parent_id = parent_id;
            context.invocation_span.meta.extend(tags);
        }

        if let Some(error_tags) =
            Self::get_error_tags_from_headers(headers, context.invocation_span.error == 1)
        {
            context.invocation_span.meta.extend(error_tags);
            context.invocation_span.error = 1;
        }

        if context.invocation_span.error == 1 {
            let now = std::time::UNIX_EPOCH
                .elapsed()
                .expect("can't poll clock")
                .as_secs()
                .try_into()
                .unwrap_or_default();
            self.enhanced_metrics.increment_errors_metric(now);
        }
    }

    /// Given a set of end invocation headers, get error metadata from them.
    ///
    #[must_use]
    pub fn get_error_tags_from_headers(
        headers: HashMap<String, String>,
        has_error: bool,
    ) -> Option<HashMap<String, String>> {
        let message = headers.get(DATADOG_INVOCATION_ERROR_MESSAGE_KEY);
        let r#type = headers.get(DATADOG_INVOCATION_ERROR_TYPE_KEY);
        let stack = headers.get(DATADOG_INVOCATION_ERROR_STACK_KEY);

        let is_error = headers
            .get(DATADOG_INVOCATION_ERROR_KEY)
            .is_some_and(|v| v.to_lowercase() == "true")
            || message.is_some()
            || stack.is_some()
            || r#type.is_some()
            || has_error;

        if !is_error {
            return None;
        }

        let mut error_tags = HashMap::<String, String>::new();
        if let Some(m) = message {
            let decoded_message = base64_to_string(m).unwrap_or_else(|_| {
                debug!("Error message header may not be encoded, setting as is");
                m.clone()
            });

            error_tags.insert(String::from("error.msg"), decoded_message);
        }

        if let Some(t) = r#type {
            let decoded_type = base64_to_string(t).unwrap_or_else(|_| {
                debug!("Error type header may not be encoded, setting as is");
                t.clone()
            });

            error_tags.insert(String::from("error.type"), decoded_type);
        }

        if let Some(s) = stack {
            let decoded_stack = base64_to_string(s).unwrap_or_else(|e| {
                debug!("Failed to decode error stack: {e}");
                s.clone()
            });

            error_tags.insert(String::from("error.stack"), decoded_stack);
        }

        Some(error_tags)
    }

    pub fn on_out_of_memory_error(&mut self, request_id: Option<&String>, timestamp: i64) {
        self.try_increment_oom_metric(request_id, timestamp);
    }

    /// Best-effort dedup wrapper around `enhanced_metrics.increment_oom_metric`.
    /// The metric MAY be double-counted in edge cases — see below.
    ///
    /// Several detection paths can fire for the same invocation:
    /// 1. A runtime-specific OOM log line (logs processor → `Event::OutOfMemory`)
    /// 2. `error_type == "Runtime.OutOfMemory"` in `PlatformRuntimeDone`
    /// 3. `max_memory_used_mb == memory_size_mb` in `PlatformReport`, for an invocation
    ///    that did not succeed
    ///
    /// When `request_id` is supplied AND the matching context is still in the
    /// buffer, the per-invocation `Context::oom_emitted` flag guarantees one
    /// emission per `request_id`. The metric is double-counted when either:
    ///   - `request_id` is `None` (log line beat `PlatformStart` to
    ///     `LambdaProcessor`, or it landed after `PlatformRuntimeDone` cleared
    ///     the slot) and another path subsequently emits with `Some(rid)`; or
    ///   - the context has been evicted from the buffer (capacity is fixed —
    ///     see `MAX_CONTEXT_BUFFER_SIZE`) between `PlatformStart` and this
    ///     call, so the flag has nowhere to live.
    ///
    /// Both branches still emit (so OOMs are never under-counted) and log a
    /// `debug!` line.
    fn try_increment_oom_metric(&mut self, request_id: Option<&String>, timestamp: i64) {
        if let Some(rid) = request_id {
            if let Some(ctx) = self.context_buffer.get_mut(rid) {
                if ctx.oom_emitted {
                    debug!(
                        "Invocation Processor | OOM metric already emitted for request_id {}, skipping",
                        rid
                    );
                    return;
                }
                ctx.oom_emitted = true;
            } else {
                debug!(
                    "Invocation Processor | Emitting OOM metric without dedup: context not found for request_id {} (likely evicted from context buffer)",
                    rid
                );
            }
        } else {
            debug!(
                "Invocation Processor | Emitting OOM metric without dedup: no request_id available (OOM log processed before PlatformStart or after PlatformRuntimeDone)"
            );
        }
        self.enhanced_metrics.increment_oom_metric(timestamp);
    }

    /// Add a tracer span to the context buffer for the given `request_id`, if present.
    ///
    /// This is used to enrich the invocation span with additional metadata from the tracers
    /// top level span, since we discard the tracer span when we create the invocation span.
    pub fn add_tracer_span(&mut self, span: &Span, client_computed_stats: bool) {
        if let Some(request_id) = span.meta.get("request_id") {
            self.context_buffer
                .add_tracer_span(request_id, span, client_computed_stats);
        }
    }

    /// Forwards durable execution context extracted from an `aws.lambda` span to the logs
    /// pipeline so it can release held logs and tag them with durable execution metadata.
    pub async fn forward_durable_context(
        &mut self,
        request_id: &str,
        execution_id: &str,
        execution_name: &str,
        first_invocation: Option<bool>,
        execution_status: Option<String>,
    ) {
        if let Err(e) = self
            .durable_context_tx
            .send(DurableContextUpdate {
                request_id: request_id.to_owned(),
                execution_id: execution_id.to_owned(),
                execution_name: execution_name.to_owned(),
                first_invocation,
                execution_status,
            })
            .await
        {
            error!("Invocation Processor | Failed to forward durable context to logs agent: {e}");
        }
    }
}

/// Whether a metric window that was open for `open_for` when `PlatformRuntimeDone` was handled
/// opened too late to measure a run that took `runtime_duration_ms`: it is shorter than half the
/// run. `PlatformRuntimeDone` is handled after the run ends, so such a window opened after more
/// than half of the run had passed.
fn metric_window_is_late(open_for: Duration, runtime_duration_ms: f64) -> bool {
    open_for.as_secs_f64() * 1000.0 < runtime_duration_ms / 2.0
}

/// Resolve the `exchange` (event bus) tag for `EventBridge` (`type:eventbridge`)
/// DSM consume edge tags, with precedence: configured `DD_DSM_EXCHANGE_NAME` >
/// payload-derived bus (rule ARN) > `default`. The resolved tag always replaces
/// any payload-derived `exchange:` tag; other sources are never affected.
fn resolve_dsm_eventbridge_exchange(edge_tags: &mut Vec<String>, configured: Option<&str>) {
    if !edge_tags.iter().any(|t| t == "type:eventbridge") {
        return;
    }
    // Precedence: configured `DD_DSM_EXCHANGE_NAME` > payload-derived bus (rule
    // ARN) > `default`. EventBridge consume checkpoints always carry an
    // `exchange:` tag so the node hashes consistently across invocations.
    let payload_exchange = edge_tags
        .iter()
        .find_map(|t| t.strip_prefix("exchange:").map(ToString::to_string));
    let exchange = configured
        .map(ToString::to_string)
        .or(payload_exchange)
        .unwrap_or_else(|| "default".to_string());
    edge_tags.retain(|t| !t.starts_with("exchange:"));
    edge_tags.push(format!("exchange:{exchange}"));
}

/// Apply the configured `DD_DSM_KAFKA_GROUP` fallback to DSM consume edge tags.
/// The Kafka/`MSK` consumer group is not present in the Lambda event payload, so
/// it can only be supplied via config. Applies only to `type:kafka` tags that do
/// not already carry a `group:` tag.
fn apply_dsm_kafka_group_fallback(edge_tags: &mut Vec<String>, group: Option<&str>) {
    if let Some(group) = group
        && edge_tags.iter().any(|t| t == "type:kafka")
        && !edge_tags.iter().any(|t| t.starts_with("group:"))
    {
        edge_tags.push(format!("group:{group}"));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::LAMBDA_RUNTIME_SLUG;
    use crate::extension::telemetry::events::ManagedInstanceReportMetrics;
    use crate::traces::stats_concentrator_service::StatsConcentratorService;
    use crate::traces::stats_generator::StatsGenerator;
    use crate::traces::trace_processor;
    use base64::{Engine, engine::general_purpose::STANDARD};
    use dogstatsd::aggregator::AggregatorService;
    use dogstatsd::metric::EMPTY_TAGS;
    use serde_json::json;

    fn sqs_payload() -> Value {
        json!({
            "Records": [{
                "messageId": "msg-1",
                "receiptHandle": "handle",
                "attributes": {
                    "ApproximateFirstReceiveTimestamp": "1700000000000",
                    "ApproximateReceiveCount": "1",
                    "SentTimestamp": "1700000000000",
                    "SenderId": "sender",
                    "AWSTraceHeader": null
                },
                "messageAttributes": {},
                "md5OfBody": "5d41402abc4b2a76b9719d911017c592",
                "eventSource": "aws:sqs",
                "eventSourceARN": "arn:aws:sqs:us-east-1:123456789012:test-queue",
                "awsRegion": "us-east-1",
                "body": "hello"
            }]
        })
    }

    fn sqs_payload_for_queue(queue_name: &str) -> Value {
        json!({
            "Records": [{
                "messageId": "msg-1",
                "receiptHandle": "handle",
                "attributes": {
                    "ApproximateFirstReceiveTimestamp": "1700000000000",
                    "ApproximateReceiveCount": "1",
                    "SentTimestamp": "1700000000000",
                    "SenderId": "sender",
                    "AWSTraceHeader": null
                },
                "messageAttributes": {},
                "md5OfBody": "5d41402abc4b2a76b9719d911017c592",
                "eventSource": "aws:sqs",
                "eventSourceARN": format!("arn:aws:sqs:us-east-1:123456789012:{queue_name}"),
                "awsRegion": "us-east-1",
                "body": "hello"
            }]
        })
    }

    fn attach_test_dsm_processor(processor: &mut Processor) {
        let proxy = Arc::new(tokio::sync::Mutex::new(
            crate::traces::proxy_aggregator::Aggregator::default(),
        ));
        processor.set_dsm_processor(Arc::new(crate::traces::data_streams::DsmProcessor::new(
            "svc".into(),
            "env".into(),
            "1.0".into(),
            "2.0".into(),
            Vec::new(),
            "https://trace.agent.datadoghq.com",
            proxy,
        )));
    }

    #[test]
    fn dsm_exchange_config_takes_priority_over_payload() {
        // Priority 1: configured DD_DSM_EXCHANGE_NAME overrides a payload-derived bus.
        let mut tags = vec![
            "direction:in".to_string(),
            "type:eventbridge".to_string(),
            "exchange:payload-bus".to_string(),
            "topic:OrderPlaced".to_string(),
        ];
        resolve_dsm_eventbridge_exchange(&mut tags, Some("config-bus"));
        assert!(tags.contains(&"exchange:config-bus".to_string()));
        assert!(!tags.contains(&"exchange:payload-bus".to_string()));
        // Exactly one exchange tag remains.
        assert_eq!(
            tags.iter().filter(|t| t.starts_with("exchange:")).count(),
            1
        );
    }

    #[test]
    fn dsm_exchange_uses_payload_bus_when_unconfigured() {
        // Priority 2: payload-derived bus is kept when no config is set.
        let mut tags = vec![
            "direction:in".to_string(),
            "type:eventbridge".to_string(),
            "exchange:payload-bus".to_string(),
            "topic:OrderPlaced".to_string(),
        ];
        resolve_dsm_eventbridge_exchange(&mut tags, None);
        assert!(tags.contains(&"exchange:payload-bus".to_string()));
        assert_eq!(
            tags.iter().filter(|t| t.starts_with("exchange:")).count(),
            1
        );
    }

    #[test]
    fn dsm_exchange_uses_config_when_no_payload_bus() {
        let mut tags = vec![
            "direction:in".to_string(),
            "type:eventbridge".to_string(),
            "topic:OrderPlaced".to_string(),
        ];
        resolve_dsm_eventbridge_exchange(&mut tags, Some("config-bus"));
        assert!(tags.contains(&"exchange:config-bus".to_string()));
    }

    #[test]
    fn dsm_exchange_defaults_when_nothing_found() {
        // Priority 3: no config and no payload bus => `default` floor.
        let mut tags = vec![
            "direction:in".to_string(),
            "type:eventbridge".to_string(),
            "topic:OrderPlaced".to_string(),
        ];
        resolve_dsm_eventbridge_exchange(&mut tags, None);
        assert!(tags.contains(&"exchange:default".to_string()));
    }

    #[test]
    fn dsm_exchange_ignored_for_non_eventbridge_sources() {
        // SQS consume tags must never receive an exchange.
        let mut tags = vec![
            "direction:in".to_string(),
            "topic:my-queue".to_string(),
            "type:sqs".to_string(),
        ];
        let before = tags.clone();
        resolve_dsm_eventbridge_exchange(&mut tags, Some("config-bus"));
        assert_eq!(tags, before);
    }

    #[test]
    fn dsm_kafka_group_fallback_injects_for_kafka_without_group() {
        let mut tags = vec![
            "direction:in".to_string(),
            "topic:my-topic".to_string(),
            "type:kafka".to_string(),
        ];
        apply_dsm_kafka_group_fallback(&mut tags, Some("my-group"));
        assert_eq!(
            tags,
            vec![
                "direction:in".to_string(),
                "topic:my-topic".to_string(),
                "type:kafka".to_string(),
                "group:my-group".to_string(),
            ]
        );
    }

    #[test]
    fn dsm_kafka_group_fallback_does_not_override_existing_group() {
        let mut tags = vec![
            "direction:in".to_string(),
            "group:payload-group".to_string(),
            "topic:my-topic".to_string(),
            "type:kafka".to_string(),
        ];
        let before = tags.clone();
        apply_dsm_kafka_group_fallback(&mut tags, Some("my-group"));
        assert_eq!(tags, before);
    }

    #[test]
    fn dsm_kafka_group_fallback_ignored_for_non_kafka_sources() {
        // SQS consume tags must never receive an injected group.
        let mut tags = vec![
            "direction:in".to_string(),
            "topic:my-queue".to_string(),
            "type:sqs".to_string(),
        ];
        let before = tags.clone();
        apply_dsm_kafka_group_fallback(&mut tags, Some("my-group"));
        assert_eq!(tags, before);
    }

    #[test]
    fn dsm_kafka_group_fallback_noop_when_unconfigured() {
        let mut tags = vec![
            "direction:in".to_string(),
            "topic:my-topic".to_string(),
            "type:kafka".to_string(),
        ];
        let before = tags.clone();
        apply_dsm_kafka_group_fallback(&mut tags, None);
        assert_eq!(tags, before);
    }

    fn setup() -> Processor {
        setup_with_initialization_type("on-demand")
    }

    #[tokio::test]
    async fn test_concurrent_invocations_do_not_share_inferred_span() {
        // Regression: Managed Instance mode runs concurrent invocations. Inferred
        // span data must live on each invocation's Context, not on the shared
        // Processor, otherwise a later invocation's inference overwrites an earlier
        // one before it is emitted, and the earlier span completes with the wrong
        // trigger/inference data.
        let mut p = setup_managed_instance();

        let req_a = String::from("req-a");
        let req_b = String::from("req-b");

        // Two invocations start; each creates its own context.
        p.on_invoke_event(req_a.clone());
        p.on_invoke_event(req_b.clone());

        // Universal instrumentation start arrives for each, with a distinct SQS queue.
        // B arrives after A, which under the old shared-state design overwrote A.
        p.on_universal_instrumentation_start(
            HashMap::new(),
            sqs_payload_for_queue("queue-a"),
            Some(req_a.clone()),
        );
        p.on_universal_instrumentation_start(
            HashMap::new(),
            sqs_payload_for_queue("queue-b"),
            Some(req_b.clone()),
        );

        let ctx_a = p.context_buffer.get(&req_a).expect("context a not found");
        let ctx_b = p.context_buffer.get(&req_b).expect("context b not found");

        let span_a = ctx_a
            .inferred
            .inferred_span
            .as_ref()
            .expect("inferred span a missing");
        let span_b = ctx_b
            .inferred
            .inferred_span
            .as_ref()
            .expect("inferred span b missing");

        assert_eq!(span_a.resource, "queue-a");
        assert_eq!(span_b.resource, "queue-b");
    }

    fn setup_managed_instance() -> Processor {
        setup_with_initialization_type(config::aws::LAMBDA_MANAGED_INSTANCES_INIT_TYPE)
    }

    fn setup_with_initialization_type(initialization_type: &str) -> Processor {
        let aws_config = Arc::new(AwsConfig {
            region: "us-east-1".into(),
            aws_lwa_proxy_lambda_runtime_api: Some("***".into()),
            function_name: "test-function".into(),
            sandbox_init_time: Instant::now(),
            runtime_api: "***".into(),
            exec_wrapper: None,
            initialization_type: initialization_type.into(),
        });

        let config = Arc::new(config::Config {
            service: Some("test-service".to_string()),
            tags: HashMap::from([("test".to_string(), "tags".to_string())]),
            ..config::Config::default()
        });

        let tags_provider = Arc::new(provider::Provider::new(
            Arc::clone(&config),
            LAMBDA_RUNTIME_SLUG.to_string(),
            &HashMap::from([("function_arn".to_string(), "test-arn".to_string())]),
        ));

        let (service, handle) =
            AggregatorService::new(EMPTY_TAGS, 1024).expect("failed to create aggregator service");

        tokio::spawn(service.run());

        let propagator = Arc::new(DatadogCompositePropagator::new(Arc::clone(&config)));
        let (durable_context_tx, _) = tokio::sync::mpsc::channel(1);
        Processor::new(
            tags_provider,
            config,
            aws_config,
            handle,
            propagator,
            durable_context_tx,
        )
    }

    #[test]
    fn test_get_error_tags_from_headers_base64_encoded_headers() {
        let mut headers = HashMap::<String, String>::new();

        let error_message = "Error message";
        let error_type = "System.Exception";
        let error_stack =
            "System.Exception: Error message \n at TestFunction.Handle(ILambdaContext context)";

        headers.insert(DATADOG_INVOCATION_ERROR_KEY.into(), "true".into());
        headers.insert(
            DATADOG_INVOCATION_ERROR_MESSAGE_KEY.into(),
            STANDARD.encode(error_message),
        );
        headers.insert(
            DATADOG_INVOCATION_ERROR_TYPE_KEY.into(),
            STANDARD.encode(error_type),
        );
        headers.insert(
            DATADOG_INVOCATION_ERROR_STACK_KEY.into(),
            STANDARD.encode(error_stack),
        );

        let error_tags =
            Processor::get_error_tags_from_headers(headers, false).expect("error tags not found");

        assert_eq!(error_tags["error.msg"], error_message);
        assert_eq!(error_tags["error.type"], error_type);
        assert_eq!(error_tags["error.stack"], error_stack);
    }

    #[test]
    fn test_get_error_tags_from_headers_non_encoded_headers() {
        let mut headers = HashMap::<String, String>::new();

        let error_message = "Error message";
        let error_type = "System.Exception";
        let error_stack =
            "System.Exception: Error message \n at TestFunction.Handle(ILambdaContext context)";

        headers.insert(DATADOG_INVOCATION_ERROR_KEY.into(), "true".into());
        headers.insert(
            DATADOG_INVOCATION_ERROR_MESSAGE_KEY.into(),
            error_message.into(),
        );
        headers.insert(DATADOG_INVOCATION_ERROR_TYPE_KEY.into(), error_type.into());
        headers.insert(
            DATADOG_INVOCATION_ERROR_STACK_KEY.into(),
            error_stack.into(),
        );

        let error_tags =
            Processor::get_error_tags_from_headers(headers, false).expect("error tags not found");

        assert_eq!(error_tags["error.msg"], error_message);
        assert_eq!(error_tags["error.type"], error_type);
        assert_eq!(error_tags["error.stack"], error_stack);
    }

    #[tokio::test]
    async fn test_process_on_universal_instrumentation_end_headers_with_sampling_priority() {
        let mut p = setup();
        let mut headers = HashMap::new();

        headers.insert(DATADOG_TRACE_ID_KEY.to_string(), "999".to_string());
        headers.insert(DATADOG_PARENT_ID_KEY.to_string(), "1000".to_string());
        headers.insert(DATADOG_SAMPLING_PRIORITY_KEY.to_string(), "-1".to_string());

        let request_id = String::from("request_id");
        p.context_buffer.start_context(&request_id, Span::default());

        p.process_on_universal_instrumentation_end(request_id.clone(), headers, json!({}));

        let context = p
            .context_buffer
            .get(&request_id)
            .expect("context not found");

        assert_eq!(context.invocation_span.trace_id, 999);
        assert_eq!(context.invocation_span.parent_id, 1000);
        let priority = context
            .invocation_span
            .metrics
            .get(TAG_SAMPLING_PRIORITY)
            .copied();
        assert_eq!(priority, Some(-1.0));
    }

    #[tokio::test]
    async fn test_process_on_universal_instrumentation_end_headers_with_invalid_priority() {
        let mut p = setup();
        let mut headers = HashMap::new();

        headers.insert(DATADOG_TRACE_ID_KEY.to_string(), "888".to_string());
        headers.insert(DATADOG_PARENT_ID_KEY.to_string(), "999".to_string());
        headers.insert(
            DATADOG_SAMPLING_PRIORITY_KEY.to_string(),
            "not-a-number".to_string(),
        );

        let request_id = String::from("request_id");
        p.context_buffer.start_context(&request_id, Span::default());

        p.process_on_universal_instrumentation_end(request_id.clone(), headers, json!({}));

        let context = p.context_buffer.get(&request_id).unwrap();

        assert!(
            !context
                .invocation_span
                .metrics
                .contains_key(TAG_SAMPLING_PRIORITY)
        );
        assert_eq!(context.invocation_span.trace_id, 888);
        assert_eq!(context.invocation_span.parent_id, 999);
    }

    #[tokio::test]
    async fn test_process_on_universal_instrumentation_end_headers_no_sampling_priority() {
        let mut p = setup();
        let mut headers = HashMap::new();

        headers.insert(DATADOG_TRACE_ID_KEY.to_string(), "111".to_string());
        headers.insert(DATADOG_PARENT_ID_KEY.to_string(), "222".to_string());

        let request_id = String::from("request_id");
        p.context_buffer.start_context(&request_id, Span::default());

        p.process_on_universal_instrumentation_end(request_id.clone(), headers, json!({}));

        let context = p.context_buffer.get(&request_id).unwrap();

        assert!(
            !context
                .invocation_span
                .metrics
                .contains_key(TAG_SAMPLING_PRIORITY)
        );
        assert_eq!(context.invocation_span.trace_id, 111);
        assert_eq!(context.invocation_span.parent_id, 222);
    }

    #[tokio::test]
    async fn test_process_on_invocation_end_tags_response_with_status_code() {
        let mut p = setup();

        let response = r#"
       {
           "statusCode": 200,
           "headers": {
               "Content-Type": "application/json"
           },
           "isBase64Encoded": false,
           "multiValueHeaders": {
               "X-Custom-Header": ["My value", "My other value"]
           },
           "body": "{\n  \"TotalCodeSize\": 104330022,\n  \"FunctionCount\": 26\n}"
       }
       "#;

        let request_id = String::from("request_id");
        p.context_buffer.start_context(&request_id, Span::default());
        p.context_buffer.add_start_time(&request_id, 1);
        let parsed_response = serde_json::from_str(response).unwrap();
        p.process_on_universal_instrumentation_end(
            request_id.clone(),
            HashMap::new(),
            parsed_response,
        );

        let context = p.context_buffer.get(&request_id).unwrap();

        assert_eq!(
            context
                .invocation_span
                .meta
                .get("http.status_code")
                .expect("Status code not parsed!"),
            "200"
        );
    }

    #[tokio::test]
    async fn test_on_shutdown_event_creates_unused_init_metrics() {
        let mut processor = setup();

        let now1 = i64::try_from(std::time::UNIX_EPOCH.elapsed().unwrap().as_secs()).unwrap();
        let ts1 = (now1 / 10) * 10;
        processor.on_shutdown_event();
        let now2 = i64::try_from(std::time::UNIX_EPOCH.elapsed().unwrap().as_secs()).unwrap();
        let ts2 = (now2 / 10) * 10;

        let handle = &processor.enhanced_metrics.aggr_handle;

        assert!(
            handle
                .get_entry_by_id(
                    crate::metrics::enhanced::constants::UNUSED_INIT.into(),
                    None,
                    ts1
                )
                .await
                .unwrap()
                .is_some()
                || handle
                    .get_entry_by_id(
                        crate::metrics::enhanced::constants::UNUSED_INIT.into(),
                        None,
                        ts2
                    )
                    .await
                    .unwrap()
                    .is_some(),
            "UNUSED_INIT metric should be created when invoked_received=false"
        );
    }

    macro_rules! platform_report_managed_instance_tests {
        ($($name:ident: $value:expr,)*) => {
            $(
                #[tokio::test]
                async fn $name() {
                    use libdd_trace_obfuscation::obfuscation_config::ObfuscationConfig;

                    let (
                        request_id,
                        setup_context,
                        duration_ms,
                        status,
                        error_type,
                    ): (&str, bool, f64, Status, Option<String>) = $value;

                    let mut processor = setup();

                    // Setup context if needed
                    if setup_context {
                        processor.on_invoke_event(request_id.to_string());
                        let start_time = chrono::Utc::now();
                        processor.on_platform_start(request_id.to_string(), start_time);
                    }

                    let metrics = ReportMetrics::ManagedInstance(ManagedInstanceReportMetrics {
                        duration_ms,
                    });

                    // Create tags_provider
                    let config = Arc::new(config::Config {
                        service: Some("test-service".to_string()),
                        tags: HashMap::from([("test".to_string(), "tags".to_string())]),
                        ..config::Config::default()
                    });
                    let tags_provider = Arc::new(provider::Provider::new(
                        Arc::clone(&config),
                        LAMBDA_RUNTIME_SLUG.to_string(),
                        &HashMap::from([("function_arn".to_string(), "test-arn".to_string())]),
                    ));

                    // Create stats concentrator for test
                    let (stats_concentrator_service, stats_concentrator_handle) =
                        StatsConcentratorService::new(Arc::clone(&config));
                    tokio::spawn(stats_concentrator_service.run());

                    // Create trace sender
                    let trace_sender = Arc::new(SendingTraceProcessor {
                        appsec: None,
                        processor: Arc::new(trace_processor::ServerlessTraceProcessor {
                            obfuscation_config: Arc::new(ObfuscationConfig::default()),
                            error_sampler: trace_processor::default_error_sampler(),
                            error_rare_sample_tracer_drop: false,
                        }),
                        trace_tx: tokio::sync::mpsc::channel(1).0,
                        stats_generator: Arc::new(StatsGenerator::new(stats_concentrator_handle)),
                    });

                    // Verify context state before on_platform_report
                    let request_id_string_for_get = request_id.to_string();
                    assert_eq!(
                        processor.context_buffer.get(&request_id_string_for_get).is_some(),
                        // Use setup_context because it dictates whether the request is handled up front,
                        // which in turn signals whether the request is valid/processed.
                        setup_context,
                        "Context existence mismatch for request_id: {}",
                        request_id
                    );

                    // Call on_platform_report
                    let request_id_string = request_id.to_string();
                    processor.on_platform_report(
                        &request_id_string,
                        metrics,
                        chrono::Utc::now().timestamp(),
                        status,
                        error_type,
                        None, // spans
                        tags_provider,
                        trace_sender,
                    ).await;

                    // Verify context state
                    let request_id_string_for_get = request_id.to_string();
                    assert_eq!(
                        processor.context_buffer.get(&request_id_string_for_get).is_some(),
                        false,
                        "Context existence mismatch for request_id: {}",
                        request_id
                    );
                }
            )*
        }
    }

    platform_report_managed_instance_tests! {
        // (request_id, setup_context, duration_ms, status, error_type)
        test_on_platform_report_managed_instance_mode_with_valid_context: (
            "test-request-id",
            true,  // setup context
            123.45,
            Status::Success,
            None,
        ),

        test_on_platform_report_managed_instance_mode_without_context: (
            "unknown-request-id",
            false, // no context setup
            123.45,
            Status::Success,
            None,
        ),

        test_on_platform_report_managed_instance_mode_with_error_status: (
            "test-request-id-error",
            true,  // setup context
            200.0,
            Status::Error,
            Some("RuntimeError".to_string()),
        ),

        test_on_platform_report_managed_instance_mode_with_timeout: (
            "test-request-id-timeout",
            true,  // setup context
            30000.0,
            Status::Timeout,
            None,
        ),
    }

    #[tokio::test]
    async fn test_context_removed_after_on_platform_report_on_demand() {
        use libdd_trace_obfuscation::obfuscation_config::ObfuscationConfig;

        let mut p = setup();
        let request_id = String::from("test-request-id");

        p.on_invoke_event(request_id.clone());
        let start_time = chrono::Utc::now();
        p.on_platform_start(request_id.clone(), start_time);
        assert!(
            p.context_buffer.get(&request_id).is_some(),
            "context must exist before report"
        );

        let config = Arc::new(config::Config {
            service: Some("test-service".to_string()),
            ..config::Config::default()
        });
        let tags_provider = Arc::new(provider::Provider::new(
            Arc::clone(&config),
            LAMBDA_RUNTIME_SLUG.to_string(),
            &HashMap::from([("function_arn".to_string(), "test-arn".to_string())]),
        ));
        let (stats_concentrator_service, stats_concentrator_handle) =
            StatsConcentratorService::new(Arc::clone(&config));
        tokio::spawn(stats_concentrator_service.run());
        let trace_sender = Arc::new(SendingTraceProcessor {
            appsec: None,
            processor: Arc::new(trace_processor::ServerlessTraceProcessor {
                obfuscation_config: Arc::new(ObfuscationConfig::default()),
                error_sampler: trace_processor::default_error_sampler(),
                error_rare_sample_tracer_drop: false,
            }),
            trace_tx: tokio::sync::mpsc::channel(1).0,
            stats_generator: Arc::new(StatsGenerator::new(stats_concentrator_handle)),
        });

        p.on_platform_report(
            &request_id,
            ReportMetrics::OnDemand(OnDemandReportMetrics {
                duration_ms: 123.45,
                billed_duration_ms: 124,
                memory_size_mb: 256,
                max_memory_used_mb: 128,
                init_duration_ms: None,
                restore_duration_ms: None,
            }),
            chrono::Utc::now().timestamp(),
            Status::Success,
            None,
            None,
            tags_provider,
            trace_sender,
        )
        .await;

        assert!(
            p.context_buffer.get(&request_id).is_none(),
            "context must be removed after on_platform_report completes"
        );
        assert_eq!(p.context_buffer.size(), 0);
    }

    #[tokio::test]
    async fn test_on_platform_init_start_sets_durable_function_tag() {
        let mut processor = setup();
        let time = Utc::now();

        processor.on_platform_init_start(time, Some("python:3.14.DurableFunction.v6".to_string()));

        let now: i64 = std::time::UNIX_EPOCH
            .elapsed()
            .expect("unable to poll clock, unrecoverable")
            .as_secs()
            .try_into()
            .unwrap_or_default();
        processor.enhanced_metrics.increment_invocation_metric(now);

        let ts = (now / 10) * 10;
        let durable_tags = dogstatsd::metric::SortedTags::parse("durable_function:true").ok();
        let entry = processor
            .enhanced_metrics
            .aggr_handle
            .get_entry_by_id(
                crate::metrics::enhanced::constants::INVOCATIONS_METRIC.into(),
                durable_tags,
                ts,
            )
            .await
            .unwrap();
        assert!(
            entry.is_some(),
            "Expected durable_function:true tag on enhanced metric"
        );
    }

    #[tokio::test]
    async fn test_on_platform_init_start_no_durable_function_tag_for_regular_runtime() {
        let mut processor = setup();
        let time = Utc::now();

        processor.on_platform_init_start(time, Some("python:3.12.v10".to_string()));

        let now: i64 = std::time::UNIX_EPOCH
            .elapsed()
            .expect("unable to poll clock, unrecoverable")
            .as_secs()
            .try_into()
            .unwrap_or_default();
        processor.enhanced_metrics.increment_invocation_metric(now);

        let ts = (now / 10) * 10;
        let durable_tags = dogstatsd::metric::SortedTags::parse("durable_function:true").ok();
        let entry = processor
            .enhanced_metrics
            .aggr_handle
            .get_entry_by_id(
                crate::metrics::enhanced::constants::INVOCATIONS_METRIC.into(),
                durable_tags,
                ts,
            )
            .await
            .unwrap();
        assert!(
            entry.is_none(),
            "Expected no durable_function:true tag for regular runtime"
        );
    }

    #[tokio::test]
    async fn test_on_platform_init_start_no_durable_function_tag_when_runtime_version_is_none() {
        let mut processor = setup();
        let time = Utc::now();

        processor.on_platform_init_start(time, None);

        let now: i64 = std::time::UNIX_EPOCH
            .elapsed()
            .expect("unable to poll clock, unrecoverable")
            .as_secs()
            .try_into()
            .unwrap_or_default();
        processor.enhanced_metrics.increment_invocation_metric(now);

        let ts = (now / 10) * 10;
        let durable_tags = dogstatsd::metric::SortedTags::parse("durable_function:true").ok();
        let entry = processor
            .enhanced_metrics
            .aggr_handle
            .get_entry_by_id(
                crate::metrics::enhanced::constants::INVOCATIONS_METRIC.into(),
                durable_tags,
                ts,
            )
            .await
            .unwrap();
        assert!(
            entry.is_none(),
            "Expected no durable_function:true tag when runtime_version is None"
        );
    }

    #[tokio::test]
    async fn test_tracer_span_before_invoke_event_is_merged() {
        let mut processor = setup();
        let request_id = "req-1".to_string();

        // After a thaw the tracer can send its span before the Invoke event is processed.
        let mut tracer_span = Span::default();
        tracer_span
            .meta
            .insert("request_id".to_string(), request_id.clone());
        tracer_span
            .meta
            .insert("language".to_string(), "jvm".to_string());
        processor.add_tracer_span(&tracer_span, true);

        processor.on_invoke_event(request_id.clone());

        let context = processor.context_buffer.get(&request_id).unwrap();
        assert_eq!(
            context.invocation_span.meta.get("language"),
            Some(&"jvm".to_string())
        );
        assert!(context.tracer_span.is_some());
        assert!(context.client_computed_stats);
    }

    #[tokio::test]
    async fn test_on_invoke_event_cold_start_holds_invocation_metric_until_init_start() {
        let mut processor = setup();

        // Simulate the On-Demand race: the Invoke event reaches the processor before
        // `platform.initStart`. The invocation metric must not be emitted yet.
        processor.on_invoke_event("req-1".to_string());
        let FirstInvocationMetricStatus::HeldBack(held_back_timestamp) =
            processor.first_invocation_metric_status
        else {
            panic!("Expected the cold start invocation metric to be held back")
        };

        // `platform.initStart` arrives afterwards and reports a durable runtime.
        processor.on_platform_init_start(
            Utc::now(),
            Some("python:3.14.DurableFunction.v6".to_string()),
        );

        assert!(
            matches!(
                processor.first_invocation_metric_status,
                FirstInvocationMetricStatus::Resolved
            ),
            "Expected the held-back invocation metric to be flushed by on_platform_init_start"
        );

        let runtime = processor
            .runtime
            .clone()
            .expect("runtime should have been resolved by on_invoke_event");
        let ts = (held_back_timestamp / 10) * 10;
        let expected_tags = dogstatsd::metric::SortedTags::parse(&format!(
            "cold_start:true,durable_function:true,runtime:{runtime}"
        ))
        .ok();
        let entry = processor
            .enhanced_metrics
            .aggr_handle
            .get_entry_by_id(
                crate::metrics::enhanced::constants::INVOCATIONS_METRIC.into(),
                expected_tags,
                ts,
            )
            .await
            .unwrap();
        assert!(
            entry.is_some(),
            "Expected the flushed invocation metric to carry the durable_function:true tag"
        );
    }

    #[tokio::test]
    async fn test_on_invoke_event_does_not_hold_metric_if_init_start_already_processed() {
        let mut processor = setup();

        // Simulate the reverse order: `platform.initStart` arrives before the Invoke event
        // and reports a durable runtime.
        processor.on_platform_init_start(
            Utc::now(),
            Some("python:3.14.DurableFunction.v6".to_string()),
        );

        // The durable tag is already known, so the metric must be emitted immediately
        // instead of being held back.
        let now: i64 = std::time::UNIX_EPOCH
            .elapsed()
            .expect("unable to poll clock, unrecoverable")
            .as_secs()
            .try_into()
            .unwrap_or_default();
        processor.on_invoke_event("req-1".to_string());
        assert!(
            matches!(
                processor.first_invocation_metric_status,
                FirstInvocationMetricStatus::Resolved
            ),
            "Expected the invocation metric to be emitted immediately, not held back"
        );

        let runtime = processor
            .runtime
            .clone()
            .expect("runtime should have been resolved by on_invoke_event");
        let ts = (now / 10) * 10;
        let expected_tags = dogstatsd::metric::SortedTags::parse(&format!(
            "cold_start:true,durable_function:true,runtime:{runtime}"
        ))
        .ok();
        let entry = processor
            .enhanced_metrics
            .aggr_handle
            .get_entry_by_id(
                crate::metrics::enhanced::constants::INVOCATIONS_METRIC.into(),
                expected_tags,
                ts,
            )
            .await
            .unwrap();
        assert!(
            entry.is_some(),
            "Expected the invocation metric to carry the durable_function:true tag"
        );
    }

    #[tokio::test]
    async fn test_init_duration_emitted_from_init_report() {
        let mut processor = setup();
        let timestamp = 1_000_000_i64;

        // Processor receives the platform init report event
        processor.on_platform_init_report(InitType::OnDemand, 200.0, timestamp);

        // Check that the init duration metric was inserted into the aggregator
        let tags = dogstatsd::metric::SortedTags::parse("init_type:on-demand").ok();
        let entry = processor
            .enhanced_metrics
            .aggr_handle
            .get_entry_by_id(
                crate::metrics::enhanced::constants::INIT_DURATION_METRIC.into(),
                tags,
                timestamp,
            )
            .await
            .unwrap();

        assert!(
            entry.is_some(),
            "init duration should be emitted when platform.initReport is received"
        );

        // Check that the init duration metric emitted flag is set to true
        assert!(
            processor.init_duration_metric_emitted,
            "init duration metric emitted flag should be set to true"
        );
    }

    #[tokio::test]
    async fn test_init_duration_emitted_from_report() {
        let mut processor = setup();
        let timestamp = 1_000_000_i64;
        let report_metrics = OnDemandReportMetrics {
            duration_ms: 100.0,
            billed_duration_ms: 100,
            memory_size_mb: 128,
            max_memory_used_mb: 50,
            init_duration_ms: Some(200.0), // init duration is present in the report on a cold start invocation
            restore_duration_ms: None,
        };

        // Processor receives the platform report event
        // This should set the init duration metric as the processor is initalized
        // with init_duration_metric_emitted set to false
        processor.handle_ondemand_report(
            &"req-1".to_string(),
            report_metrics,
            timestamp,
            Status::Success,
        );

        // Check that the init duration metric was inserted into the aggregator
        let tags = dogstatsd::metric::SortedTags::parse("init_type:on-demand").ok();
        let entry = processor
            .enhanced_metrics
            .aggr_handle
            .get_entry_by_id(
                crate::metrics::enhanced::constants::INIT_DURATION_METRIC.into(),
                tags,
                timestamp,
            )
            .await
            .unwrap();
        assert!(
            entry.is_some(),
            "init duration should be emitted from the report fallback"
        );

        // Check that the init duration metric emitted flag is set to true
        assert!(
            processor.init_duration_metric_emitted,
            "init duration metric emitted flag should be set to true"
        );
    }

    #[tokio::test]
    async fn test_init_duration_not_emitted_for_warm_invocation_report() {
        let mut processor = setup();
        let timestamp = 1_000_000_i64;
        let report_metrics = OnDemandReportMetrics {
            duration_ms: 100.0,
            billed_duration_ms: 100,
            memory_size_mb: 128,
            max_memory_used_mb: 50,
            init_duration_ms: None, // init duration is None for a non-cold start invocation
            restore_duration_ms: None,
        };

        // A warm invocation has no init_duration_ms, so nothing should be emitted
        processor.handle_ondemand_report(
            &"req-1".to_string(),
            report_metrics,
            timestamp,
            Status::Success,
        );

        // Check that an init duration metric was NOT inserted into the aggregator
        assert!(!processor.init_duration_metric_emitted);
        let tags = dogstatsd::metric::SortedTags::parse("init_type:on-demand").ok();
        let entry = processor
            .enhanced_metrics
            .aggr_handle
            .get_entry_by_id(
                crate::metrics::enhanced::constants::INIT_DURATION_METRIC.into(),
                tags,
                timestamp,
            )
            .await
            .unwrap();
        assert!(
            entry.is_none(),
            "no init duration metric should be inserted on a warm report"
        );
    }

    #[tokio::test]
    async fn test_report_does_not_re_emit_init_duration_after_init_report() {
        let mut processor = setup();
        // Give the init report and the platform report different timestamps so they fall in different aggregation buckets
        let init_report_timestamp = 1_000_000_i64;
        let platform_report_timestamp = 1_000_100_i64;
        let report_metrics = OnDemandReportMetrics {
            duration_ms: 100.0,
            billed_duration_ms: 100,
            memory_size_mb: 128,
            max_memory_used_mb: 50,
            init_duration_ms: Some(200.0), // init duration is present in the report on a cold start invocation
            restore_duration_ms: None,
        };

        // Processor receives the platform init report event, which emits the init duration metric.
        processor.on_platform_init_report(InitType::OnDemand, 200.0, init_report_timestamp);

        // Processor then receives the platform report event; the fallback must not emit again.
        processor.handle_ondemand_report(
            &"req-1".to_string(),
            report_metrics,
            platform_report_timestamp,
            Status::Success,
        );

        // Filter for metrics with the "on-demand" init type
        let on_demand = dogstatsd::metric::SortedTags::parse("init_type:on-demand").ok();

        // Check that the init duration metric was emitted with the init report timestamp
        let from_init_report = processor
            .enhanced_metrics
            .aggr_handle
            .get_entry_by_id(
                crate::metrics::enhanced::constants::INIT_DURATION_METRIC.into(),
                on_demand.clone(),
                init_report_timestamp,
            )
            .await
            .unwrap();
        assert!(
            from_init_report.is_some(),
            "platform.initReport should have emitted the init duration metric"
        );

        // Check that the init duration metric was not also emitted with the platform report timestamp
        let from_report = processor
            .enhanced_metrics
            .aggr_handle
            .get_entry_by_id(
                crate::metrics::enhanced::constants::INIT_DURATION_METRIC.into(),
                on_demand,
                platform_report_timestamp,
            )
            .await
            .unwrap();
        assert!(
            from_report.is_none(),
            "platform.report should not emit a second init duration metric after platform.initReport"
        );
    }

    #[tokio::test]
    async fn test_is_managed_instance_mode_returns_true() {
        use crate::config::aws::LAMBDA_MANAGED_INSTANCES_INIT_TYPE;

        let aws_config = Arc::new(AwsConfig {
            region: "us-east-1".into(),
            aws_lwa_proxy_lambda_runtime_api: Some("***".into()),
            function_name: "test-function".into(),
            sandbox_init_time: Instant::now(),
            runtime_api: "***".into(),
            exec_wrapper: None,
            initialization_type: LAMBDA_MANAGED_INSTANCES_INIT_TYPE.into(), // Managed Instance mode
        });

        let config = Arc::new(config::Config::default());
        let tags_provider = Arc::new(provider::Provider::new(
            Arc::clone(&config),
            LAMBDA_RUNTIME_SLUG.to_string(),
            &HashMap::new(),
        ));

        let (service, handle) =
            AggregatorService::new(EMPTY_TAGS, 1024).expect("failed to create aggregator service");
        tokio::spawn(service.run());

        let propagator = Arc::new(DatadogCompositePropagator::new(Arc::clone(&config)));

        let (durable_context_tx, _) = tokio::sync::mpsc::channel(1);
        let processor = Processor::new(
            tags_provider,
            config,
            aws_config,
            handle,
            propagator,
            durable_context_tx,
        );

        assert!(
            processor.is_managed_instance_mode(),
            "Should be in Managed Instance mode"
        );
    }

    #[tokio::test]
    async fn test_is_managed_instance_mode_returns_false() {
        let processor = setup(); // Uses "on-demand" initialization_type
        assert!(
            !processor.is_managed_instance_mode(),
            "Should not be in managed instance mode"
        );
    }

    #[tokio::test]
    async fn test_on_platform_restore_start_creates_snapstart_span() {
        let mut processor = setup();
        let request_id = String::from("test-request-id");

        // Create a context first
        processor
            .context_buffer
            .start_context(&request_id, Span::default());

        // Simulate platform restore start
        let time = Utc::now();
        processor.on_platform_restore_start(time);

        // Get the closest context (should be our test context)
        let start_time: i64 = SystemTime::from(time)
            .duration_since(UNIX_EPOCH)
            .expect("time went backwards")
            .as_nanos()
            .try_into()
            .unwrap_or_default();

        let context = processor
            .context_buffer
            .get_closest_mut(start_time)
            .unwrap();

        // Assert that snapstart_restore_span was created
        assert!(context.snapstart_restore_span.is_some());

        let snapstart_span = context.snapstart_restore_span.as_ref().unwrap();
        assert_eq!(snapstart_span.name, "aws.lambda.snapstart_restore");
        assert_eq!(snapstart_span.start, start_time);
        assert_ne!(snapstart_span.span_id, 0);
    }

    #[tokio::test]
    async fn test_on_platform_restore_start_no_context() {
        let mut processor = setup();

        // Call on_platform_restore_start without creating a context first
        let time = Utc::now();
        processor.on_platform_restore_start(time);

        // Should not panic, just log a debug message
        // Test passes if no panic occurs
    }

    #[tokio::test]
    async fn test_get_ctx_spans_prioritizes_snapstart_over_cold_start() {
        let request_id = String::from("test-request-id");

        // Create invocation span
        let invocation_span = Span {
            name: "aws.lambda".to_string(),
            span_id: 1,
            trace_id: 100,
            ..Default::default()
        };

        // Create cold start span
        let cold_start_span = Span {
            name: "aws.lambda.cold_start".to_string(),
            span_id: 2,
            trace_id: 100,
            ..Default::default()
        };

        // Create snapstart restore span
        let snapstart_span = Span {
            name: "aws.lambda.snapstart_restore".to_string(),
            span_id: 3,
            trace_id: 100,
            ..Default::default()
        };

        // Build context with both cold start and snapstart spans
        let mut context = Context::from_request_id(&request_id);
        context.invocation_span = invocation_span.clone();
        context.cold_start_span = Some(cold_start_span.clone());
        context.snapstart_restore_span = Some(snapstart_span.clone());

        // Call get_ctx_spans to get the spans that would be sent
        let (spans, _body_size) = Processor::get_ctx_spans(context);

        // Verify that exactly 2 spans are returned:
        // 1. invocation_span
        // 2. snapstart_restore_span (NOT cold_start_span)
        assert_eq!(spans.len(), 2, "Expected 2 spans (invocation + snapstart)");

        // Verify the first span is the invocation span
        assert_eq!(spans[0].name, "aws.lambda");
        assert_eq!(spans[0].span_id, 1);

        // Verify the second span is the snapstart span, NOT the cold start span
        assert_eq!(spans[1].name, "aws.lambda.snapstart_restore");
        assert_eq!(
            spans[1].span_id, 3,
            "Should be snapstart span (id=3), not cold start span (id=2)"
        );
    }

    #[test]
    fn test_extract_span_context_priority_order() {
        let config = Arc::new(config::Config {
            trace_propagation_style_extract: vec![
                config::TracePropagationStyle::Datadog,
                config::TracePropagationStyle::TraceContext,
            ],
            ..config::Config::default()
        });
        let propagator = Arc::new(DatadogCompositePropagator::new(Arc::clone(&config)));

        let mut headers = HashMap::new();
        headers.insert(DATADOG_TRACE_ID_KEY.to_string(), "111".to_string());
        headers.insert(DATADOG_PARENT_ID_KEY.to_string(), "222".to_string());

        let payload = json!({
            "headers": {
                "x-datadog-trace-id": "333",
                "x-datadog-parent-id": "444"
            },
            "request": {
                "headers": {
                    "x-datadog-trace-id": "555",
                    "x-datadog-parent-id": "666"
                }
            }
        });

        let result = Processor::extract_span_context(&headers, &payload, propagator);

        assert!(result.is_some());
        let context = result.unwrap();
        assert_eq!(
            context.trace_id, 555,
            "Should prioritize event.request.headers as service-specific extraction"
        );
    }

    #[test]
    fn test_extract_span_context_no_request_headers() {
        let config = Arc::new(config::Config {
            trace_propagation_style_extract: vec![
                config::TracePropagationStyle::Datadog,
                config::TracePropagationStyle::TraceContext,
            ],
            ..config::Config::default()
        });
        let propagator = Arc::new(DatadogCompositePropagator::new(Arc::clone(&config)));
        let headers = HashMap::new();

        let payload = json!({
            "argumentsMap": {
                "id": "123"
            },
            "request": {
                "body": "some body"
            }
        });

        let result = Processor::extract_span_context(&headers, &payload, propagator);

        assert!(
            result.is_none(),
            "Should return None when no trace context found"
        );
    }

    fn make_trace_sender(config: Arc<config::Config>) -> Arc<SendingTraceProcessor> {
        use libdd_trace_obfuscation::obfuscation_config::ObfuscationConfig;
        let (stats_concentrator_service, stats_concentrator_handle) =
            StatsConcentratorService::new(Arc::clone(&config));
        tokio::spawn(stats_concentrator_service.run());
        Arc::new(SendingTraceProcessor {
            appsec: None,
            processor: Arc::new(trace_processor::ServerlessTraceProcessor {
                obfuscation_config: Arc::new(ObfuscationConfig::default()),
                error_sampler: trace_processor::default_error_sampler(),
                error_rare_sample_tracer_drop: false,
            }),
            trace_tx: tokio::sync::mpsc::channel(1).0,
            stats_generator: Arc::new(StatsGenerator::new(stats_concentrator_handle)),
        })
    }

    // Regression test for SLES-2810: sorted_reparenting_info must be pruned when the
    // context is released in on_platform_report, so that update_reparenting does not
    // emit spurious warnings for already-completed invocations.
    #[tokio::test]
    async fn test_reparenting_info_pruned_after_on_platform_report() {
        let mut p = setup();
        let request_id = String::from("test-request-id");

        p.on_invoke_event(request_id.clone());
        p.add_reparenting(request_id.clone(), 42, 0);
        assert_eq!(
            p.context_buffer.sorted_reparenting_info.len(),
            1,
            "reparenting entry must exist before report"
        );

        let config = Arc::new(config::Config::default());
        let tags_provider = Arc::new(provider::Provider::new(
            Arc::clone(&config),
            LAMBDA_RUNTIME_SLUG.to_string(),
            &HashMap::from([("function_arn".to_string(), "test-arn".to_string())]),
        ));
        let trace_sender = make_trace_sender(config);

        p.on_platform_report(
            &request_id,
            ReportMetrics::OnDemand(OnDemandReportMetrics {
                duration_ms: 10.0,
                billed_duration_ms: 11,
                memory_size_mb: 128,
                max_memory_used_mb: 64,
                init_duration_ms: None,
                restore_duration_ms: None,
            }),
            chrono::Utc::now().timestamp(),
            Status::Success,
            None,
            None,
            tags_provider,
            trace_sender,
        )
        .await;

        assert!(
            p.context_buffer.sorted_reparenting_info.is_empty(),
            "reparenting entry must be pruned after on_platform_report"
        );
    }

    // Regression test for SLES-2810: update_reparenting must not visit stale entries
    // whose context has already been released, preventing the warning flood.
    #[tokio::test]
    async fn test_update_reparenting_ignores_completed_invocations() {
        let mut p = setup();

        // Invocation A completes fully.
        let request_id_a = String::from("request-a");
        p.on_invoke_event(request_id_a.clone());
        p.add_reparenting(request_id_a.clone(), 11, 0);

        let config = Arc::new(config::Config::default());
        let tags_provider = Arc::new(provider::Provider::new(
            Arc::clone(&config),
            LAMBDA_RUNTIME_SLUG.to_string(),
            &HashMap::from([("function_arn".to_string(), "test-arn".to_string())]),
        ));
        let trace_sender = make_trace_sender(Arc::clone(&config));

        p.on_platform_report(
            &request_id_a,
            ReportMetrics::OnDemand(OnDemandReportMetrics {
                duration_ms: 10.0,
                billed_duration_ms: 11,
                memory_size_mb: 128,
                max_memory_used_mb: 64,
                init_duration_ms: None,
                restore_duration_ms: None,
            }),
            chrono::Utc::now().timestamp(),
            Status::Success,
            None,
            None,
            tags_provider,
            trace_sender,
        )
        .await;

        // Invocation B is in-flight (context still live).
        let request_id_b = String::from("request-b");
        p.on_invoke_event(request_id_b.clone());
        p.add_reparenting(request_id_b.clone(), 22, 0);

        // Simulate the trace agent path: clone reparenting_info, then call update_reparenting.
        // Before the fix this clone contained the stale entry for request-a, causing a warning.
        let reparenting_info = p.get_reparenting_info();

        // Only the live invocation B should be present.
        assert_eq!(
            reparenting_info.len(),
            1,
            "only the in-flight invocation must remain in reparenting_info"
        );
        assert_eq!(reparenting_info[0].request_id, request_id_b);

        // update_reparenting must return no contexts to send (span IDs still unset).
        let ctx_to_send = p.update_reparenting(reparenting_info);
        assert!(
            ctx_to_send.is_empty(),
            "no contexts should be ready to send yet"
        );
    }

    #[tokio::test]
    async fn timeout_without_tracer_does_not_send_cold_start_span() {
        let mut p = setup();
        let request_id = String::from("timeout-no-tracer");
        let mut cold_start_span = create_empty_span(
            "aws.lambda.cold_start".to_string(),
            "test-resource",
            "test-service",
        );
        cold_start_span.span_id = 42;

        p.context_buffer.start_context(&request_id, Span::default());
        p.context_buffer
            .get_mut(&request_id)
            .expect("context must exist")
            .cold_start_span = Some(cold_start_span);

        let config = Arc::clone(&p.config);
        let tags_provider = Arc::new(provider::Provider::new(
            Arc::clone(&config),
            LAMBDA_RUNTIME_SLUG.to_string(),
            &HashMap::from([("function_arn".to_string(), "test-arn".to_string())]),
        ));
        // Keep `trace_sender` owned by the test (pass a clone) so the channel stays
        // connected through the assertion below; otherwise try_recv would report
        // Disconnected instead of Empty.
        let (trace_sender, mut trace_rx) = make_trace_sender_with_rx(config);

        p.on_platform_runtime_done(
            &request_id,
            RuntimeDoneMetrics {
                duration_ms: 100.0,
                produced_bytes: None,
            },
            Status::Timeout,
            None,
            tags_provider,
            Arc::clone(&trace_sender),
            chrono::Utc::now().timestamp(),
        )
        .await;

        let context = p
            .context_buffer
            .get(&request_id)
            .expect("context must exist");
        assert_ne!(
            context.invocation_span.trace_id, 0,
            "timeout handling should still give the invocation span a trace ID"
        );
        assert_eq!(
            context
                .cold_start_span
                .as_ref()
                .expect("cold start span must exist")
                .trace_id,
            0,
            "timeout-generated trace IDs must not make cold start spans eligible to send"
        );
        assert!(
            matches!(
                trace_rx.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty)
            ),
            "cold start span must not be sent when no tracer set its trace ID"
        );
        drop(trace_sender);
    }

    #[tokio::test]
    async fn enrich_ctx_keeps_tracer_set_cold_start_trace_id_without_tracer_detected() {
        let mut p = setup();
        let request_id = String::from("node-python-cold-start");
        let mut cold_start_span = create_empty_span(
            "aws.lambda.cold_start".to_string(),
            "test-resource",
            "test-service",
        );
        cold_start_span.span_id = 42;
        cold_start_span.trace_id = 123;

        p.context_buffer.start_context(&request_id, Span::default());
        p.context_buffer
            .get_mut(&request_id)
            .expect("context must exist")
            .cold_start_span = Some(cold_start_span);

        let context = p
            .enrich_ctx_at_platform_done(&request_id, Status::Timeout)
            .expect("context must be present");

        assert_ne!(
            context.invocation_span.trace_id, 0,
            "timeout handling should still give the invocation span a trace ID"
        );
        assert_eq!(
            context
                .cold_start_span
                .as_ref()
                .expect("cold start span must exist")
                .trace_id,
            123,
            "a trace ID already set from aws.lambda.load must be preserved"
        );
    }

    fn setup_appsec() -> Processor {
        let aws_config = Arc::new(AwsConfig {
            region: "us-east-1".into(),
            aws_lwa_proxy_lambda_runtime_api: Some("***".into()),
            function_name: "test-function".into(),
            sandbox_init_time: Instant::now(),
            runtime_api: "***".into(),
            exec_wrapper: None,
            initialization_type: "on-demand".into(),
        });
        let config = Arc::new(config::Config {
            service: Some("test-service".to_string()),
            ext: config::LambdaConfig {
                serverless_appsec_enabled: true,
                ..Default::default()
            },
            ..config::Config::default()
        });
        let tags_provider = Arc::new(provider::Provider::new(
            Arc::clone(&config),
            LAMBDA_RUNTIME_SLUG.to_string(),
            &HashMap::from([("function_arn".to_string(), "test-arn".to_string())]),
        ));
        let (service, handle) =
            dogstatsd::aggregator::AggregatorService::new(dogstatsd::metric::EMPTY_TAGS, 1024)
                .expect("failed to create aggregator service");
        tokio::spawn(service.run());
        let propagator = Arc::new(DatadogCompositePropagator::new(Arc::clone(&config)));
        let (durable_context_tx, _) = tokio::sync::mpsc::channel(1);
        Processor::new(
            tags_provider,
            config,
            aws_config,
            handle,
            propagator,
            durable_context_tx,
        )
    }

    #[tokio::test]
    async fn enrich_ctx_sets_appsec_enabled_when_aap_enabled() {
        let mut p = setup_appsec();
        let request_id = String::from("req-appsec");
        p.on_invoke_event(request_id.clone());
        p.on_platform_start(request_id.clone(), chrono::Utc::now());

        let ctx = p
            .enrich_ctx_at_platform_done(&request_id, Status::Success)
            .expect("context must be present");

        assert_eq!(
            ctx.invocation_span.metrics.get("_dd.appsec.enabled"),
            Some(&1.0),
            "_dd.appsec.enabled must be 1.0 when AAP is enabled"
        );
    }

    #[tokio::test]
    async fn enrich_ctx_does_not_set_appsec_enabled_when_aap_disabled() {
        let mut p = setup();
        let request_id = String::from("req-no-appsec");
        p.on_invoke_event(request_id.clone());
        p.on_platform_start(request_id.clone(), chrono::Utc::now());

        let ctx = p
            .enrich_ctx_at_platform_done(&request_id, Status::Success)
            .expect("context must be present");

        assert!(
            !ctx.invocation_span
                .metrics
                .contains_key("_dd.appsec.enabled"),
            "_dd.appsec.enabled must not be set when AAP is disabled"
        );
    }

    #[tokio::test]
    async fn enrich_ctx_does_not_override_existing_appsec_enabled() {
        let mut p = setup_appsec();
        let request_id = String::from("req-appsec-preset");
        p.on_invoke_event(request_id.clone());
        p.on_platform_start(request_id.clone(), chrono::Utc::now());

        // Pre-set a different value to verify or_insert does not overwrite it.
        p.context_buffer
            .get_mut(&request_id)
            .expect("context must exist")
            .invocation_span
            .metrics
            .insert("_dd.appsec.enabled".to_string(), 0.0);

        let ctx = p
            .enrich_ctx_at_platform_done(&request_id, Status::Success)
            .expect("context must be present");

        assert_eq!(
            ctx.invocation_span.metrics.get("_dd.appsec.enabled"),
            Some(&0.0),
            "pre-existing _dd.appsec.enabled value must not be overwritten"
        );
    }

    #[tokio::test]
    async fn managed_instance_start_processes_immediately_when_context_exists() {
        let mut p = setup_managed_instance();
        attach_test_dsm_processor(&mut p);
        let request_id = String::from("req-lmi-dsm");

        p.on_invoke_event(request_id.clone());
        p.on_universal_instrumentation_start(
            HashMap::new(),
            sqs_payload(),
            Some(request_id.clone()),
        );

        assert!(
            p.dsm_processed_request_ids.contains(&request_id),
            "LMI UniversalInstrumentationStart must process immediately when the context already exists"
        );
    }

    #[tokio::test]
    async fn dsm_proxy_payload_extraction_does_not_mark_tracer_detected_or_reparent() {
        let mut p = setup();
        attach_test_dsm_processor(&mut p);
        let request_id = String::from("req-dsm-proxy-only");

        p.record_dsm_consume_from_payload(request_id.clone(), &sqs_payload());

        assert!(p.dsm_processed_request_ids.contains(&request_id));
        assert!(
            !p.tracer_detected,
            "DSM-only proxy extraction must not be treated as tracer universal instrumentation"
        );
        assert!(
            p.context_buffer.sorted_reparenting_info.is_empty(),
            "DSM-only proxy extraction must not add LWA reparenting"
        );
    }

    #[tokio::test]
    async fn dsm_consume_is_idempotent_per_request_id() {
        let mut p = setup();
        attach_test_dsm_processor(&mut p);
        let request_id = String::from("req-dsm-dedupe");
        p.context_buffer.start_context(&request_id, Span::default());

        p.process_on_universal_instrumentation_start(
            request_id.clone(),
            HashMap::new(),
            sqs_payload(),
        );
        p.process_on_universal_instrumentation_start(
            request_id.clone(),
            HashMap::new(),
            sqs_payload(),
        );

        assert_eq!(p.dsm_processed_request_ids.len(), 1);
        assert!(p.dsm_processed_request_ids.contains(&request_id));
    }

    #[tokio::test]
    async fn dsm_idempotency_state_is_cleared_with_invocation_context() {
        let mut p = setup();
        let request_id = String::from("req-dsm-cleanup");
        p.context_buffer.start_context(&request_id, Span::default());
        p.dsm_processed_request_ids.insert(request_id.clone());

        p.release_invocation_context(&request_id);

        assert!(!p.dsm_processed_request_ids.contains(&request_id));
    }

    /// Two OOM signals for the same `request_id` increment the metric exactly once.
    /// Exercises the `Context::oom_emitted` dedup flag.
    #[tokio::test]
    async fn test_try_increment_oom_metric_dedupes_same_request_id() {
        let mut p = setup();
        // Insert the context directly so we don't go through `on_invoke_event`, which
        // would populate dynamic tags (`cold_start:true`) and complicate the query.
        let request_id = String::from("req-dedup");
        p.context_buffer.start_context(&request_id, Span::default());

        let now: i64 = std::time::UNIX_EPOCH
            .elapsed()
            .expect("clock")
            .as_secs()
            .try_into()
            .unwrap_or_default();

        p.on_out_of_memory_error(Some(&request_id), now);
        p.on_out_of_memory_error(Some(&request_id), now);

        let ts = (now / 10) * 10;
        let entry = p
            .enhanced_metrics
            .aggr_handle
            .get_entry_by_id(
                crate::metrics::enhanced::constants::OUT_OF_MEMORY_METRIC.into(),
                None,
                ts,
            )
            .await
            .unwrap()
            .expect("OOM metric must be emitted at least once");

        let sketch = entry.value.get_sketch().expect("distribution sketch");
        let sum = sketch.sum().expect("sketch sum");
        assert!(
            (sum - 1.0).abs() < f64::EPSILON,
            "OOM sum must be 1.0 (deduped), got {sum}"
        );

        // And the context flag should now reflect that we emitted.
        assert!(
            p.context_buffer
                .get(&request_id)
                .expect("context")
                .oom_emitted,
            "oom_emitted flag must be set after the first emission"
        );
    }

    /// OOM signals for different `request_id`s each emit a metric — dedup is scoped
    /// per request, not globally.
    #[tokio::test]
    async fn test_try_increment_oom_metric_distinct_request_ids_emit_separately() {
        let mut p = setup();
        let req1 = String::from("req-a");
        let req2 = String::from("req-b");
        p.context_buffer.start_context(&req1, Span::default());
        p.context_buffer.start_context(&req2, Span::default());

        let now: i64 = std::time::UNIX_EPOCH
            .elapsed()
            .expect("clock")
            .as_secs()
            .try_into()
            .unwrap_or_default();

        p.on_out_of_memory_error(Some(&req1), now);
        p.on_out_of_memory_error(Some(&req2), now);

        let ts = (now / 10) * 10;
        let entry = p
            .enhanced_metrics
            .aggr_handle
            .get_entry_by_id(
                crate::metrics::enhanced::constants::OUT_OF_MEMORY_METRIC.into(),
                None,
                ts,
            )
            .await
            .unwrap()
            .expect("OOM metric must be emitted");

        let sketch = entry.value.get_sketch().expect("distribution sketch");
        let sum = sketch.sum().expect("sketch sum");
        assert!(
            (sum - 2.0).abs() < f64::EPSILON,
            "OOM sum must be 2.0 (one per request_id), got {sum}"
        );
    }

    /// In `handle_ondemand_report`, when a failed invocation has
    /// `max_memory_used_mb == memory_size_mb`, the OOM metric should be incremented
    /// exactly once for that invocation.
    #[tokio::test]
    async fn test_handle_ondemand_report_emits_oom_on_memory_equality() {
        let mut p = setup();
        let request_id = String::from("req-eq");
        p.context_buffer.start_context(&request_id, Span::default());

        let now: i64 = std::time::UNIX_EPOCH
            .elapsed()
            .expect("clock")
            .as_secs()
            .try_into()
            .unwrap_or_default();

        let metrics = OnDemandReportMetrics {
            duration_ms: 100.0,
            billed_duration_ms: 100,
            memory_size_mb: 1024,
            max_memory_used_mb: 1024,
            init_duration_ms: None,
            restore_duration_ms: None,
        };
        p.handle_ondemand_report(&request_id, metrics, now, Status::Error);

        let ts = (now / 10) * 10;
        assert!(
            p.enhanced_metrics
                .aggr_handle
                .get_entry_by_id(
                    crate::metrics::enhanced::constants::OUT_OF_MEMORY_METRIC.into(),
                    None,
                    ts
                )
                .await
                .unwrap()
                .is_some(),
            "OOM must be emitted when max_memory_used_mb == memory_size_mb"
        );
    }

    /// A successful invocation at the memory limit is not an OOM. A JVM heap can fill
    /// the memory size and keep working.
    #[tokio::test]
    async fn test_handle_ondemand_report_skips_oom_on_memory_equality_for_success() {
        let mut p = setup();
        let request_id = String::from("req-eq-success");
        p.context_buffer.start_context(&request_id, Span::default());

        let now: i64 = std::time::UNIX_EPOCH
            .elapsed()
            .expect("clock")
            .as_secs()
            .try_into()
            .unwrap_or_default();

        let metrics = OnDemandReportMetrics {
            duration_ms: 100.0,
            billed_duration_ms: 100,
            memory_size_mb: 512,
            max_memory_used_mb: 512,
            init_duration_ms: None,
            restore_duration_ms: None,
        };
        p.handle_ondemand_report(&request_id, metrics, now, Status::Success);

        let ts = (now / 10) * 10;
        assert!(
            p.enhanced_metrics
                .aggr_handle
                .get_entry_by_id(
                    crate::metrics::enhanced::constants::OUT_OF_MEMORY_METRIC.into(),
                    None,
                    ts
                )
                .await
                .unwrap()
                .is_none(),
            "OOM must not be emitted for a successful invocation at the memory limit"
        );
    }

    /// Build a [`Processor`] with a caller-supplied config (for toggling
    /// `lambda_extension_compute_stats`).
    fn setup_with_config(config: Arc<config::Config>) -> Processor {
        let aws_config = Arc::new(AwsConfig {
            region: "us-east-1".into(),
            aws_lwa_proxy_lambda_runtime_api: Some("***".into()),
            function_name: "test-function".into(),
            sandbox_init_time: Instant::now(),
            runtime_api: "***".into(),
            exec_wrapper: None,
            initialization_type: "on-demand".into(),
        });
        let tags_provider = Arc::new(provider::Provider::new(
            Arc::clone(&config),
            LAMBDA_RUNTIME_SLUG.to_string(),
            &HashMap::from([("function_arn".to_string(), "test-arn".to_string())]),
        ));
        let (service, handle) =
            AggregatorService::new(EMPTY_TAGS, 1024).expect("failed to create aggregator service");
        tokio::spawn(service.run());
        let propagator = Arc::new(DatadogCompositePropagator::new(Arc::clone(&config)));
        let (durable_context_tx, _) = tokio::sync::mpsc::channel(1);
        Processor::new(
            tags_provider,
            config,
            aws_config,
            handle,
            propagator,
            durable_context_tx,
        )
    }

    /// Like [`make_trace_sender`], but returns the receiver so the test can inspect the
    /// processed payload that Path B sends downstream.
    fn make_trace_sender_with_rx(
        config: Arc<config::Config>,
    ) -> (
        Arc<SendingTraceProcessor>,
        tokio::sync::mpsc::Receiver<crate::traces::trace_aggregator::SendDataBuilderInfo>,
    ) {
        use libdd_trace_obfuscation::obfuscation_config::ObfuscationConfig;
        let (stats_concentrator_service, stats_concentrator_handle) =
            StatsConcentratorService::new(Arc::clone(&config));
        tokio::spawn(stats_concentrator_service.run());
        let (trace_tx, trace_rx) = tokio::sync::mpsc::channel(8);
        let sender = Arc::new(SendingTraceProcessor {
            appsec: None,
            processor: Arc::new(trace_processor::ServerlessTraceProcessor {
                obfuscation_config: Arc::new(ObfuscationConfig::default()),
                error_sampler: trace_processor::default_error_sampler(),
                error_rare_sample_tracer_drop: false,
            }),
            trace_tx,
            stats_generator: Arc::new(StatsGenerator::new(stats_concentrator_handle)),
        });
        (sender, trace_rx)
    }

    /// APMSVLS-487 Tier 2: the extension-generated `aws.lambda` span (Path B) stamps
    /// `_dd.compute_stats="1"` only when neither the extension nor the tracer computes stats;
    /// otherwise the key is absent. `client_computed_stats` is propagated from the context.
    #[tokio::test]
    #[allow(clippy::unwrap_used)]
    async fn test_send_ctx_spans_stamps_compute_stats() {
        use crate::tags::lambda::tags::COMPUTE_STATS_KEY;
        use libdd_trace_utils::tracer_payload::TracerPayloadCollection;

        crate::traces::http_client::ensure_crypto_provider_initialized();

        // (compute_on_extension, client_computed_stats) -> expected meta value on aws.lambda span
        let cases = [
            (false, false, Some("1")),
            (false, true, None),
            (true, false, None),
            (true, true, None),
        ];

        for (compute_on_extension, client_computed_stats, expected) in cases {
            let config = Arc::new(config::Config {
                apm_dd_url: "https://trace.agent.datadoghq.com".to_string(),
                service: Some("test-service".to_string()),
                ext: config::LambdaConfig {
                    lambda_extension_compute_stats: compute_on_extension,
                    ..Default::default()
                },
                ..config::Config::default()
            });
            let mut processor = setup_with_config(Arc::clone(&config));
            let (trace_sender, mut trace_rx) = make_trace_sender_with_rx(Arc::clone(&config));

            let mut context = Context::from_request_id("req-1");
            context.client_computed_stats = client_computed_stats;
            context.invocation_span = Span {
                name: "aws.lambda".to_string(),
                resource: "test-resource".to_string(),
                service: "test-service".to_string(),
                span_id: 1,
                trace_id: 100,
                ..Default::default()
            };

            let tags_provider = Arc::new(provider::Provider::new(
                Arc::clone(&config),
                LAMBDA_RUNTIME_SLUG.to_string(),
                &HashMap::from([("function_arn".to_string(), "test-arn".to_string())]),
            ));
            processor
                .send_ctx_spans(&tags_provider, &trace_sender, context)
                .await;

            let info = trace_rx.recv().await.expect("expected a sent payload");
            let send_data = info.builder.build();
            let TracerPayloadCollection::V07(payloads) = send_data.get_payloads() else {
                panic!("expected V07 payload");
            };
            let aws_lambda_span = payloads
                .iter()
                .flat_map(|p| &p.chunks)
                .flat_map(|c| &c.spans)
                .find(|s| s.name == "aws.lambda")
                .expect("aws.lambda span should be present");

            assert_eq!(
                aws_lambda_span
                    .meta
                    .get(COMPUTE_STATS_KEY)
                    .map(String::as_str),
                expected,
                "compute_on_extension={compute_on_extension}, client_computed_stats={client_computed_stats}"
            );
        }
    }

    /// An event that reaches the processor during one API Gateway request. The main loop handles
    /// telemetry while it waits for its `/next` response, so `PlatformStart` and
    /// `PlatformRuntimeDone` can arrive before the Invoke event, and the tracer's calls can arrive
    /// before either.
    #[derive(Clone, Copy, Debug)]
    enum Event {
        /// The Invoke event from `/next`.
        Invoke,
        /// `platform.start`, 28 ms after API Gateway received the request.
        PlatformStart,
        /// The tracer's start-invocation call, with the API Gateway event.
        TracerStart,
        /// The tracer's end-invocation call.
        TracerEnd,
        /// `platform.runtimeDone`, after the function ran for 53 ms. The spans are sent here.
        RuntimeDone,
    }

    /// Sends one API Gateway request's events to the processor in the given order, and returns
    /// each span sent as "name start..end ms", in ms after API Gateway received the request.
    /// Without `tracer_sends_request_id`, the tracer's calls are paired by order, as for older
    /// tracers.
    async fn replay(events: &[Event], tracer_sends_request_id: bool) -> Vec<String> {
        crate::traces::http_client::ensure_crypto_provider_initialized();

        let config = Arc::new(config::Config {
            apm_dd_url: "https://trace.agent.datadoghq.com".to_string(),
            service: Some("test-service".to_string()),
            ..config::Config::default()
        });
        let mut p = setup_with_config(Arc::clone(&config));
        let tags_provider = Arc::new(provider::Provider::new(
            Arc::clone(&config),
            LAMBDA_RUNTIME_SLUG.to_string(),
            &HashMap::from([("function_arn".to_string(), "test-arn".to_string())]),
        ));
        let (trace_sender, mut trace_rx) = make_trace_sender_with_rx(Arc::clone(&config));

        let request_ms: i64 = 1_800_000_000_000;
        let request_id = String::from("req-A");
        let header_request_id = tracer_sends_request_id.then(|| request_id.clone());
        for event in events {
            match event {
                Event::Invoke => p.on_invoke_event(request_id.clone()),
                Event::PlatformStart => p.on_platform_start(
                    request_id.clone(),
                    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(request_ms + 28)
                        .expect("valid timestamp"),
                ),
                Event::TracerStart => {
                    let api_gateway_event =
                        crate::lifecycle::invocation::triggers::test_utils::read_json_file(
                            "api_gateway_rest_event.json",
                        )
                        .replace("1583349317135", &request_ms.to_string());
                    p.on_universal_instrumentation_start(
                        HashMap::new(),
                        serde_json::from_str(&api_gateway_event).expect("valid json"),
                        header_request_id.clone(),
                    );
                }
                Event::TracerEnd => p.on_universal_instrumentation_end(
                    HashMap::from([
                        ("x-datadog-trace-id".to_string(), "1".to_string()),
                        ("x-datadog-parent-id".to_string(), "0".to_string()),
                        ("x-datadog-span-id".to_string(), "2".to_string()),
                        ("x-datadog-sampling-priority".to_string(), "1".to_string()),
                    ]),
                    json!({"statusCode": 200}),
                    header_request_id.clone(),
                ),
                Event::RuntimeDone => {
                    p.on_platform_runtime_done(
                        &request_id,
                        RuntimeDoneMetrics {
                            duration_ms: 53.0,
                            produced_bytes: None,
                        },
                        Status::Success,
                        None,
                        Arc::clone(&tags_provider),
                        Arc::clone(&trace_sender),
                        request_ms / 1000,
                    )
                    .await;
                }
            }
        }

        let ms_after_request = |ns: i64| ns / 1_000_000 - request_ms;
        let mut spans = Vec::new();
        while let Ok(info) = trace_rx.try_recv() {
            let send_data = info.builder.build();
            let libdd_trace_utils::tracer_payload::TracerPayloadCollection::V07(payloads) =
                send_data.get_payloads()
            else {
                panic!("expected V07 payload");
            };
            for s in payloads
                .iter()
                .flat_map(|p| &p.chunks)
                .flat_map(|c| &c.spans)
            {
                spans.push(format!(
                    "{} {}..{} ms",
                    s.name,
                    ms_after_request(s.start),
                    ms_after_request(s.start + s.duration)
                ));
            }
        }
        spans.sort();
        spans
    }

    #[tokio::test]
    async fn test_span_times_are_the_same_in_every_event_order() {
        use Event::*;
        for events in [
            [Invoke, PlatformStart, TracerStart, TracerEnd, RuntimeDone],
            [PlatformStart, Invoke, TracerStart, TracerEnd, RuntimeDone],
            [PlatformStart, TracerStart, TracerEnd, RuntimeDone, Invoke],
            [TracerStart, PlatformStart, Invoke, TracerEnd, RuntimeDone],
        ] {
            for tracer_sends_request_id in [true, false] {
                // Each span's start and end, in ms after API Gateway received the request. The
                // Lambda span starts at `PlatformStart` and runs 53 ms; the API Gateway span ends
                // with it.
                assert_eq!(
                    replay(&events, tracer_sends_request_id).await,
                    ["aws.apigateway 0..81 ms", "aws.lambda 28..81 ms"],
                    "{events:?}, tracer_sends_request_id: {tracer_sends_request_id}"
                );
            }
        }
    }

    // Whichever of Invoke and `PlatformStart` comes second must not set up the invocation again,
    // so the invocation is counted once.
    #[tokio::test]
    async fn test_invocation_counted_once_in_either_order() {
        // Each processor gets `platform.initStart` first, so the cold start count isn't held back.
        let mut invoke_first = setup();
        invoke_first.on_platform_init_start(Utc::now(), None);
        invoke_first.on_invoke_event("req-A".to_string());
        invoke_first.on_platform_start("req-A".to_string(), Utc::now());
        assert_eq!(invocations_counted(&invoke_first).await, 1);

        let mut platform_start_first = setup();
        platform_start_first.on_platform_init_start(Utc::now(), None);
        platform_start_first.on_platform_start("req-A".to_string(), Utc::now());
        platform_start_first.on_invoke_event("req-A".to_string());
        assert_eq!(invocations_counted(&platform_start_first).await, 1);
    }

    /// The number of invocations counted in `aws.lambda.enhanced.invocations`.
    async fn invocations_counted(p: &Processor) -> i64 {
        p.enhanced_metrics
            .aggr_handle
            .flush()
            .await
            .unwrap()
            .distributions
            .iter()
            .flat_map(|payload| &payload.sketches)
            .filter(|sketch| {
                &*sketch.metric == crate::metrics::enhanced::constants::INVOCATIONS_METRIC
            })
            .flat_map(|sketch| &sketch.dogsketches)
            .map(|dogsketch| dogsketch.cnt)
            .sum()
    }

    // Managed Instance mode has no Invoke event: `PlatformStart` sets up each invocation, and
    // the first one takes over the empty context created by `platform.initStart`.
    #[tokio::test]
    async fn test_managed_instance_platform_start_sets_up_each_invocation() {
        let mut p = setup_managed_instance();
        p.on_platform_init_start(Utc::now(), None);
        let start_1 = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(1_800_000_000_000)
            .expect("valid timestamp");
        let start_2 = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(1_800_000_000_005)
            .expect("valid timestamp");
        p.on_platform_start(String::from("req-1"), start_1);
        p.on_platform_start(String::from("req-2"), start_2);

        // req-1 took over the init context, req-2 got a new one, and each has its own start time.
        assert_eq!(p.context_buffer.size(), 2);
        assert!(p.context_buffer.get(&String::new()).is_none());
        for (request_id, start_ns) in [
            ("req-1", 1_800_000_000_000_000_000),
            ("req-2", 1_800_000_000_005_000_000),
        ] {
            let context = p
                .context_buffer
                .get(&request_id.to_string())
                .unwrap_or_else(|| panic!("no context for {request_id}"));
            assert_eq!(context.invocation_span.start, start_ns, "{request_id}");
        }
    }

    #[test]
    fn test_metric_window_is_late() {
        // (how long the window was open, how long the run took in ms, whether the window is late)
        let cases = [
            // `PlatformStart` and `PlatformRuntimeDone` handled from the same telemetry batch
            (Duration::from_micros(2), 15.0, true),
            (Duration::from_millis(49), 100.0, true),
            (Duration::from_millis(50), 100.0, false),
            // Opened when the run started, and `PlatformRuntimeDone` handled 25 ms after it ended
            (Duration::from_millis(125), 100.0, false),
        ];
        for (open_for, runtime_duration_ms, late) in cases {
            assert_eq!(
                metric_window_is_late(open_for, runtime_duration_ms),
                late,
                "{open_for:?}, {runtime_duration_ms} ms"
            );
        }
    }

    // In On-Demand mode, `PlatformRuntimeDone` skips the enhanced metrics measured over a metric
    // window that opened too late; see `discard_late_metric_window`.
    #[tokio::test]
    async fn test_runtime_done_discards_a_late_metric_window() {
        // (how long before `PlatformRuntimeDone` the window opened, whether its metrics are kept)
        for (opened_before, kept) in [(Duration::ZERO, false), (Duration::from_secs(2), true)] {
            let mut p = setup();
            let config = Arc::clone(&p.config);
            let tags_provider = Arc::new(provider::Provider::new(
                Arc::clone(&config),
                LAMBDA_RUNTIME_SLUG.to_string(),
                &HashMap::from([("function_arn".to_string(), "test-arn".to_string())]),
            ));
            let request_id = String::from("req-A");
            p.on_platform_start(request_id.clone(), Utc::now());
            let window = p
                .context_buffer
                .get_mut(&request_id)
                .and_then(|context| context.enhanced_metric_data.as_mut())
                .expect("PlatformStart opened the metric window");
            window.start_time = window
                .start_time
                .checked_sub(opened_before)
                .expect("valid instant");
            // A usage peak sampled while the window was open
            p.enhanced_metrics
                .enhanced_metrics_handle
                .update_metrics(None, Some(3.0), None)
                .expect("usage metrics service is running");

            p.on_platform_runtime_done(
                &request_id,
                RuntimeDoneMetrics {
                    duration_ms: 1_000.0,
                    produced_bytes: None,
                },
                Status::Success,
                None,
                tags_provider,
                make_trace_sender(config),
                Utc::now().timestamp(),
            )
            .await;

            let context = p
                .context_buffer
                .get(&request_id)
                .expect("context must exist");
            assert_eq!(
                context.enhanced_metric_data.is_some(),
                kept,
                "/proc snapshots, {opened_before:?}"
            );

            // Let the task that sends the usage metrics finish
            tokio::time::sleep(Duration::from_millis(50)).await;
            let fd_use_sent = p
                .enhanced_metrics
                .aggr_handle
                .flush()
                .await
                .unwrap()
                .distributions
                .iter()
                .flat_map(|payload| &payload.sketches)
                .any(|sketch| {
                    &*sketch.metric == crate::metrics::enhanced::constants::FD_USE_METRIC
                });
            assert_eq!(fd_use_sent, kept, "usage metrics, {opened_before:?}");
        }
    }
}
