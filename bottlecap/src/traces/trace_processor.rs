// Copyright 2023-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use crate::appsec::processor::Processor as AppSecProcessor;
use crate::appsec::processor::context::HoldArguments;
use crate::config;
use crate::lifecycle::invocation::processor::S_TO_MS;
use crate::lifecycle::invocation::triggers::get_default_service_name;
use crate::tags::lambda::tags::COMPUTE_STATS_KEY;
use crate::tags::provider;
use crate::traces::span_pointers::{SpanPointer, attach_span_pointers_to_meta};
use crate::traces::{
    AWS_XRAY_DAEMON_ADDRESS_URL_PREFIX, DNS_LOCAL_HOST_ADDRESS_URL_PREFIX,
    DNS_NON_ROUTABLE_ADDRESS_URL_PREFIX, INVOCATION_SPAN_RESOURCE, LAMBDA_EXTENSION_URL_PREFIX,
    LAMBDA_RUNTIME_URL_PREFIX, LAMBDA_STATSD_URL_PREFIX,
};
use async_trait::async_trait;
use datadog_agent_trace_sampler::{
    ErrorSamplerConfig, ErrorSamplerMode, ErrorsSampler, SampleDecision, SpanView, TraceView,
};
use libdd_common::Endpoint;
use libdd_trace_obfuscation::obfuscate::obfuscate_pb_span;
use libdd_trace_obfuscation::obfuscation_config;
use libdd_trace_protobuf::pb;
use libdd_trace_protobuf::pb::Span;
use libdd_trace_utils::send_data::SendDataBuilder;
use libdd_trace_utils::send_with_retry::{CompressionStrategy, RetryBackoffType, RetryStrategy};
use libdd_trace_utils::trace_utils::{self};
use libdd_trace_utils::tracer_header_tags;
use libdd_trace_utils::tracer_payload::{TraceChunkProcessor, TracerPayloadCollection};
use regex::Regex;
use std::net::IpAddr;
use std::str::FromStr;
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio::sync::mpsc::Sender;
use tokio::sync::mpsc::error::SendError;
use tracing::{debug, error};

use crate::traces::stats_generator::StatsGenerator;
use crate::traces::trace_aggregator::{OwnedTracerHeaderTags, SendDataBuilderInfo};
use libdd_trace_normalization::normalizer::SamplerPriority;

/// Which party is responsible for computing trace stats for a trace, derived from
/// `lambda_extension_compute_stats` and the tracer's `Datadog-Client-Computed-Stats`
/// signal. Exactly one party computes, so the per-span `_dd.compute_stats` stamp and the
/// extension-side stats-generation guards cannot disagree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StatsComputedBy {
    Backend,
    Extension,
    Tracer,
}

impl StatsComputedBy {
    pub(crate) fn resolve(compute_on_extension: bool, client_computed_stats: bool) -> Self {
        match (compute_on_extension, client_computed_stats) {
            (_, true) => Self::Tracer, // tracer already computed client-side
            (true, false) => Self::Extension,
            (false, false) => Self::Backend,
        }
    }
}

/// Value within `DD_APM_FEATURES` that widens error rescue to include chunks the
/// tracer dropped itself, matching the Go agent feature of the same name.
pub const ERROR_RARE_SAMPLE_TRACER_DROP: &str = "error_rare_sample_tracer_drop";

/// Span meta and chunk tag carrying which party made the sampling decision.
/// "sampling mechanism" aka "decision maker"
const DECISION_MAKER_TAG: &str = "_dd.p.dm";

/// Sampling mechanism value meaning the tracer dropped the trace manually
/// (Go agent `manualSampling`).
const MANUAL_SAMPLING_DECISION_MAKER: &str = "-4";

/// Sampling priority for a tracer's explicit user (manual) drop.
const USER_DROP_PRIORITY: i32 = -1;

/// Returns true when `config.apm_features` contains
/// [`ERROR_RARE_SAMPLE_TRACER_DROP`].
///
/// `DD_APM_FEATURES` is split on commas when one is present, otherwise on
/// spaces, and matching is exact per entry.
#[must_use]
pub fn error_rare_sample_tracer_drop_enabled(config: &config::Config) -> bool {
    config
        .apm_features
        .iter()
        .any(|feature| feature == ERROR_RARE_SAMPLE_TRACER_DROP)
}

#[derive(Clone)]
#[allow(clippy::module_name_repetitions)]
pub struct ServerlessTraceProcessor {
    pub obfuscation_config: Arc<obfuscation_config::ObfuscationConfig>,
    /// Rescues errored chunks independently of stats ownership. Shared across
    /// invocations so the `RateLimited` budget and rolling window span the whole
    /// execution environment; a std Mutex rather than tokio because
    /// `process_traces` is synchronous.
    pub error_sampler: Arc<std::sync::Mutex<ErrorsSampler>>,
    /// Whether `DD_APM_FEATURES` enables [`ERROR_RARE_SAMPLE_TRACER_DROP`]. When
    /// true, chunks with a negative priority are rescued like `AutoDrop` chunks
    /// unless they are an explicit tracer manual drop (priority -1 with decision
    /// maker "-4"), matching the Go agent.
    pub error_rare_sample_tracer_drop: bool,
}

/// Borrow-only view of a span for the error sampler.
fn span_view(span: &Span) -> SpanView<'_> {
    SpanView {
        service: &span.service,
        name: &span.name,
        resource: &span.resource,
        error: span.error != 0,
        http_status_code: span.meta.get("http.status_code").map(String::as_str),
        error_type: span.meta.get("error.type").map(String::as_str),
    }
}

/// Builds the error sampler's configuration with the extension's fixed policy:
/// rate-limited rescue with the given budget and no extra sampling.
///
/// All three fields are set explicitly so a change to the crate's defaults
/// cannot silently change bottlecap behavior.
#[must_use]
pub fn error_sampler_config(target_tps: f64) -> ErrorSamplerConfig {
    ErrorSamplerConfig {
        mode: ErrorSamplerMode::RateLimited,
        target_tps,
        extra_sample_rate: 1.0,
    }
}

/// Builds the error sampler as the extension ships it: rate-limited rescue with
/// the given budget.
///
/// The rolling window is driven by the wall-clock seconds passed on each call,
/// so a freeze/thaw gap expires stale counters. Stored per-signature rates are
/// not reset by a gap: they are recomputed only when a rescue candidate arrives
/// in a new 5s bucket, a throttled signature recovers by at most 20% per
/// recomputation, and the lowest stored rate also caps unseen signatures
/// (inherited from the Go agent). A budget `<= 0` disables rescue; see
/// [`crate::config::LambdaConfig::apm_error_tps`] for the caveats.
#[must_use]
pub fn new_error_sampler(target_tps: f64) -> Arc<std::sync::Mutex<ErrorsSampler>> {
    Arc::new(std::sync::Mutex::new(ErrorsSampler::new(
        error_sampler_config(target_tps),
    )))
}

impl ServerlessTraceProcessor {
    /// Marks rescued error chunks for every stats owner. When `drop_sampled_out`
    /// is true, also removes rejected chunks and any payload left without chunks.
    /// `SamplerPriority::None` (-128) means no explicit priority was set and is kept.
    fn sample_and_filter_chunks(
        &self,
        tracer_payloads: &mut Vec<pb::TracerPayload>,
        drop_sampled_out: bool,
    ) {
        // Read once up front so non-errored and explicitly-dropped chunks never
        // touch the lock. Recover through poisoning: the sampler holds only
        // rolling-window counters, so a partially updated bucket is far cheaper
        // than disabling error rescue for the rest of the sandbox's life.
        let rescue_enabled = !self
            .error_sampler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_disabled();
        // Only RateLimited's rolling window reads the clock, and only rescue
        // candidates reach it.
        let now_secs: i64 = if rescue_enabled {
            std::time::UNIX_EPOCH
                .elapsed()
                .unwrap_or_default()
                .as_secs()
                .try_into()
                .unwrap_or_default()
        } else {
            0
        };
        for tp in tracer_payloads.iter_mut() {
            // The sampler keys its per-signature rate limits on the env the
            // tracer reported for this payload, as the Agent does.
            let env = tp.env.as_str();
            tp.chunks.retain_mut(|chunk| {
                if chunk.priority > 0 || chunk.priority == SamplerPriority::None as i32 {
                    return true;
                }
                // With `error_rare_sample_tracer_drop` only a manual drop is
                // honored; other dropped chunks become rescue candidates, as
                // the Agent does with the feature enabled.
                if chunk.priority < 0
                    && (!self.error_rare_sample_tracer_drop || Self::is_manual_tracer_drop(chunk))
                {
                    return !drop_sampled_out;
                }
                if !rescue_enabled {
                    return !drop_sampled_out;
                }
                // Consult the sampler even when rejected chunks must be forwarded.
                self.rescue_error_chunk(chunk, env, now_secs) || !drop_sampled_out
            });
        }
        if drop_sampled_out {
            tracer_payloads.retain(|tp| !tp.chunks.is_empty());
        }
    }

    /// Whether the chunk is an explicit tracer manual drop: priority exactly -1
    /// with decision maker "-4", matching the Go agent's `isManualUserDrop`.
    /// The decision maker must already be in the chunk tags; the promotion from
    /// span metadata happens in [`ChunkProcessor::process`].
    fn is_manual_tracer_drop(chunk: &pb::TraceChunk) -> bool {
        chunk.priority == USER_DROP_PRIORITY
            && chunk.tags.get(DECISION_MAKER_TAG).map(String::as_str)
                == Some(MANUAL_SAMPLING_DECISION_MAKER)
    }

    /// Consult the error sampler for a chunk that would otherwise be dropped.
    /// Returns `true` to keep (rescue) the chunk. Only errored
    /// traces are candidates; on a keep, stamps `_dd.errors_sr` on the root span.
    fn rescue_error_chunk(&self, chunk: &mut pb::TraceChunk, env: &str, now_secs: i64) -> bool {
        // Only errored traces are rescue candidates (matches the Go agent, which
        // only routes error traces through the ErrorTPS ScoreSampler). An error
        // anywhere in the chunk counts, not just on the root span. Checked before
        // the root-span search because non-errored chunks are the common case on
        // this path.
        if !chunk.spans.iter().any(|s| s.error != 0) {
            return false;
        }
        let Ok(root_idx) = trace_utils::get_root_span_index(&chunk.spans) else {
            return false; // no identifiable root span
        };

        // Scoped so the views release their borrow of chunk.spans before the
        // `_dd.errors_sr` mutation below.
        let decision = {
            let root = &chunk.spans[root_idx];
            let views = chunk.spans.iter().map(span_view).collect::<Vec<SpanView>>();
            let trace = TraceView {
                env,
                trace_id: root.trace_id,
                root_index: root_idx,
                root_global_sample_rate: root.metrics.get("_sample_rate").copied().unwrap_or(1.0),
                spans: &views,
            };
            self.error_sampler
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .sample(now_secs, &trace)
        };

        match decision {
            SampleDecision::Keep { errors_sr } => {
                if let Some(root) = chunk.spans.get_mut(root_idx) {
                    root.metrics.insert("_dd.errors_sr".to_string(), errors_sr);
                }
                true
            }
            SampleDecision::Drop => false,
        }
    }
}

struct ChunkProcessor {
    config: Arc<config::Config>,
    obfuscation_config: Arc<obfuscation_config::ObfuscationConfig>,
    tags_provider: Arc<provider::Provider>,
    span_pointers: Option<Vec<SpanPointer>>,
    /// Resolved once per request by the caller; used to decide whether to stamp
    /// `_dd.compute_stats`.
    stats_computed_by: StatsComputedBy,
}

impl TraceChunkProcessor for ChunkProcessor {
    fn process(&mut self, chunk: &mut pb::TraceChunk, root_span_index: usize) {
        // Promote the decision maker from span metadata into chunk tags before
        // filtering can remove the span that carries it. Bottlecap's pinned
        // normalization copies priority and origin but not the decision maker;
        // the Go agent's `setChunkAttributes` performs the same promotion.
        // First span carrying the key wins; an existing chunk tag takes
        // precedence and span meta is left intact.
        if !chunk.tags.contains_key(DECISION_MAKER_TAG)
            && let Some(decision_maker) = chunk
                .spans
                .iter()
                .find_map(|span| span.meta.get(DECISION_MAKER_TAG))
        {
            chunk
                .tags
                .insert(DECISION_MAKER_TAG.to_string(), decision_maker.clone());
        }

        if let Some(root_span) = chunk.spans.get(root_span_index)
            && filter_span_by_tags(root_span, &self.config)
        {
            chunk.spans.clear();
            return;
        }

        chunk
            .spans
            .retain(|span| !filter_span_from_lambda_library_or_runtime(span));

        let stamp_compute_stats = self.stats_computed_by == StatsComputedBy::Backend;

        for span in &mut chunk.spans {
            // Service name could be incorrectly set to 'aws.lambda'
            // in datadog lambda libraries
            if span.service == "aws.lambda"
                && let Some(service) = self.tags_provider.get_tags_map().get("service")
            {
                span.service.clone_from(service);
            }

            // For inferred spans, set _dd.base_service to the resolved execution
            // span service (same get_default_service_name used in processor.rs).
            // This covers extension-only languages (Go, .NET, Java, Ruby).
            if span.meta.contains_key("_inferred_span.tag_source")
                && !span.meta.contains_key("_dd.base_service")
            {
                let base_service = get_default_service_name(
                    &self
                        .config
                        .service
                        .clone()
                        .or_else(|| self.tags_provider.get_canonical_resource_name())
                        .unwrap_or_else(|| "aws.lambda".to_string()),
                    "aws.lambda",
                    self.config.trace_aws_service_representation_enabled,
                );
                span.meta
                    .insert("_dd.base_service".to_string(), base_service);
            }

            // Function tags describe this function. A span that calls another resource uses some
            // of the same keys for that resource (`aws_account`, `region`, `functionname`), so it
            // keeps its own values. Every other span, including the invocation span, gets the
            // function's values.
            let calls_other_resource = matches!(
                span.meta.get("span.kind").map(String::as_str),
                Some("client" | "producer" | "consumer")
            );
            for (k, v) in self.tags_provider.get_tags_map() {
                if calls_other_resource {
                    span.meta.entry(k.clone()).or_insert_with(|| v.clone());
                } else {
                    span.meta.insert(k.clone(), v.clone());
                }
            }

            // Stamp `_dd.compute_stats="1"` to tell the backend to compute trace stats ONLY
            // when nobody else did: neither the extension (lambda_extension_compute_stats)
            // nor the tracer (client_computed_stats). Otherwise leave the key absent, which the
            // backend treats as "do not compute" (matching the Go agent's
            // pkg/serverless/tags/tags.go semantics, which only ever set "1" and never "0").
            if stamp_compute_stats {
                span.meta
                    .insert(COMPUTE_STATS_KEY.to_string(), "1".to_string());
            }

            // TODO(astuyve) generalize this and delegate to an enum
            span.meta.insert("origin".to_string(), "lambda".to_string());
            span.meta
                .insert("_dd.origin".to_string(), "lambda".to_string());
            obfuscate_pb_span(span, &self.obfuscation_config);
        }

        if let Some(span) = chunk.spans.get_mut(root_span_index) {
            attach_span_pointers_to_meta(&mut span.meta, &self.span_pointers);
        }
    }
}

fn filter_span_by_tags(span: &Span, config: &config::Config) -> bool {
    // Handle required tags from DD_APM_FILTER_TAGS_REQUIRE (exact match)
    if let Some(require_tags) = &config.apm_filter_tags_require
        && !require_tags.is_empty()
    {
        let matches_require = require_tags
            .iter()
            .all(|filter| span_matches_tag_exact_filter(span, filter));
        if !matches_require {
            debug!(
                "TRACE_PROCESSOR | Filtering out span '{}' - doesn't match all required tags {}",
                span.name,
                require_tags.join(", ")
            );
            return true;
        }
    }

    // Handle required regex tags from DD_APM_FILTER_TAGS_REGEX_REQUIRE (regex match)
    if let Some(require_regex_tags) = &config.apm_filter_tags_regex_require
        && !require_regex_tags.is_empty()
    {
        let matches_require_regex = require_regex_tags
            .iter()
            .all(|filter| span_matches_tag_regex_filter(span, filter));
        if !matches_require_regex {
            debug!(
                "TRACE_PROCESSOR | Filtering out span '{}' - doesn't match all required regex tags {}",
                span.name,
                require_regex_tags.join(", ")
            );
            return true;
        }
    }

    // Handle reject tags from DD_APM_FILTER_TAGS_REJECT (exact match)
    if let Some(reject_tags) = &config.apm_filter_tags_reject
        && !reject_tags.is_empty()
    {
        let matches_reject = reject_tags
            .iter()
            .any(|filter| span_matches_tag_exact_filter(span, filter));
        if matches_reject {
            debug!(
                "TRACE_PROCESSOR | Filtering out span '{}' - matches reject tags {}",
                span.name,
                reject_tags.join(", ")
            );
            return true;
        }
    }

    // Handle reject regex tags from DD_APM_FILTER_TAGS_REGEX_REJECT (regex match)
    if let Some(reject_regex_tags) = &config.apm_filter_tags_regex_reject
        && !reject_regex_tags.is_empty()
    {
        let matches_reject_regex = reject_regex_tags
            .iter()
            .any(|filter| span_matches_tag_regex_filter(span, filter));
        if matches_reject_regex {
            debug!(
                "TRACE_PROCESSOR | Filtering out span '{}' - matches reject regex tags {}",
                span.name,
                reject_regex_tags.join(", ")
            );
            return true;
        }
    }

    false
}

fn span_matches_tag_exact_filter(span: &Span, filter: &str) -> bool {
    let parts: Vec<&str> = filter.splitn(2, ':').collect();

    if parts.len() == 2 {
        let key = parts[0].trim();
        let value = parts[1].trim();
        span_matches_tag_exact(span, key, value)
    } else if parts.len() == 1 {
        let key = parts[0].trim();
        span_has_key(span, key)
    } else {
        false
    }
}

fn span_matches_tag_regex_filter(span: &Span, filter: &str) -> bool {
    let parts: Vec<&str> = filter.splitn(2, ':').collect();

    if parts.len() == 2 {
        let key = parts[0].trim();
        let value = parts[1].trim();
        span_matches_tag_regex(span, key, value)
    } else if parts.len() == 1 {
        let key = parts[0].trim();
        span_has_key(span, key)
    } else {
        false
    }
}

fn span_matches_tag_exact(span: &Span, key: &str, value: &str) -> bool {
    if let Some(span_value) = span.meta.get(key)
        && span_value == value
    {
        return true;
    }

    let span_property_value = match key {
        "name" => Some(&span.name),
        "service" => Some(&span.service),
        "resource" => Some(&span.resource),
        "type" => Some(&span.r#type),
        _ => None,
    };

    if let Some(prop_value) = span_property_value
        && prop_value == value
    {
        return true;
    }

    false
}

fn span_matches_tag_regex(span: &Span, key: &str, value: &str) -> bool {
    let Ok(regex) = Regex::new(value) else {
        debug!(
            "TRACE_PROCESSOR | Invalid regex pattern '{}' for key '{}', treating as non-match",
            value, key
        );
        return false;
    };

    if let Some(span_value) = span.meta.get(key)
        && regex.is_match(span_value)
    {
        return true;
    }

    let span_property_value = match key {
        "name" => Some(&span.name),
        "service" => Some(&span.service),
        "resource" => Some(&span.resource),
        "type" => Some(&span.r#type),
        _ => None,
    };
    if let Some(prop_value) = span_property_value
        && regex.is_match(prop_value)
    {
        return true;
    }

    false
}

fn span_has_key(span: &Span, key: &str) -> bool {
    if span.meta.contains_key(key) {
        return true;
    }
    match key {
        "name" => !span.name.is_empty(),
        "service" => !span.service.is_empty(),
        "resource" => !span.resource.is_empty(),
        "type" => !span.r#type.is_empty(),
        _ => false,
    }
}

fn filter_span_from_lambda_library_or_runtime(span: &Span) -> bool {
    if let Some(url) = span.meta.get("http.url")
        && (url.starts_with(LAMBDA_RUNTIME_URL_PREFIX)
            || url.starts_with(LAMBDA_EXTENSION_URL_PREFIX)
            || url.starts_with(LAMBDA_STATSD_URL_PREFIX))
    {
        return true;
    }

    if let (Some(tcp_host), Some(tcp_port)) = (
        span.meta.get("tcp.remote.host"),
        span.meta.get("tcp.remote.port"),
    ) {
        {
            let tcp_lambda_url_prefix = format!("http://{tcp_host}:{tcp_port}");
            if tcp_lambda_url_prefix.starts_with(LAMBDA_RUNTIME_URL_PREFIX)
                || tcp_lambda_url_prefix.starts_with(LAMBDA_EXTENSION_URL_PREFIX)
                || tcp_lambda_url_prefix.starts_with(LAMBDA_STATSD_URL_PREFIX)
            {
                return true;
            }
        }
    }

    if let Some(dns_address) = span.meta.get("dns.address")
        && (dns_address.starts_with(DNS_NON_ROUTABLE_ADDRESS_URL_PREFIX)
            || dns_address.starts_with(DNS_LOCAL_HOST_ADDRESS_URL_PREFIX)
            || dns_address.starts_with(AWS_XRAY_DAEMON_ADDRESS_URL_PREFIX))
    {
        return true;
    }
    if span.resource == INVOCATION_SPAN_RESOURCE {
        return true;
    }

    if span.resource == DNS_LOCAL_HOST_ADDRESS_URL_PREFIX
        || span.resource == DNS_NON_ROUTABLE_ADDRESS_URL_PREFIX
    {
        return true;
    }

    // Only lookups of internal hosts are dropped; customer lookups are kept.
    if span.name == "dns.lookup"
        && (is_internal_address(&span.resource)
            || span
                .meta
                .get("dns.address")
                .is_some_and(|address| is_internal_address(address)))
    {
        return true;
    }

    false
}

/// Loopback, unspecified, `localhost`, or the X-Ray daemon address.
fn is_internal_address(address: &str) -> bool {
    if address.eq_ignore_ascii_case("localhost") {
        return true;
    }
    address.parse::<IpAddr>().is_ok_and(|ip| {
        let ip = ip.to_canonical();
        ip.is_loopback()
            || ip.is_unspecified()
            || AWS_XRAY_DAEMON_ADDRESS_URL_PREFIX.parse::<IpAddr>().ok() == Some(ip)
    })
}

#[allow(clippy::module_name_repetitions)]
#[allow(clippy::too_many_arguments)]
#[async_trait]
pub trait TraceProcessor {
    /// Returns the payload to send, if any is left after sampling, and the pre-sampling
    /// payloads for extension-side stats. The second is empty unless the extension computes
    /// stats for this request.
    fn process_traces(
        &self,
        config: Arc<config::Config>,
        tags_provider: Arc<provider::Provider>,
        header_tags: tracer_header_tags::TracerHeaderTags<'_>,
        traces: Vec<Vec<pb::Span>>,
        body_size: usize,
        span_pointers: Option<Vec<SpanPointer>>,
    ) -> (Option<SendDataBuilderInfo>, TracerPayloadCollection);
}

#[async_trait]
impl TraceProcessor for ServerlessTraceProcessor {
    fn process_traces(
        &self,
        config: Arc<config::Config>,
        tags_provider: Arc<provider::Provider>,
        header_tags: tracer_header_tags::TracerHeaderTags<'_>,
        traces: Vec<Vec<pb::Span>>,
        body_size: usize,
        span_pointers: Option<Vec<SpanPointer>>,
    ) -> (Option<SendDataBuilderInfo>, TracerPayloadCollection) {
        // Who computes stats drives both the `_dd.compute_stats` stamp below and the
        // sampled-out filtering further down, so resolve it once for this request.
        let stats_computed_by = StatsComputedBy::resolve(
            config.ext.lambda_extension_compute_stats,
            header_tags.generic.client_computed_stats,
        );
        let mut payload = trace_utils::collect_pb_trace_chunks(
            traces,
            &header_tags,
            &mut ChunkProcessor {
                config: config.clone(),
                obfuscation_config: self.obfuscation_config.clone(),
                tags_provider: tags_provider.clone(),
                span_pointers,
                stats_computed_by,
            },
            true, // send agentless since we are the agent
        )
        .unwrap_or_else(|e| {
            error!("TRACE_PROCESSOR | Error processing traces: {:?}", e);
            TracerPayloadCollection::V07(vec![])
        });
        if let TracerPayloadCollection::V07(ref mut collection) = payload {
            // add function tags to all payloads in this TracerPayloadCollection
            let tags = tags_provider.get_function_tags_map();
            for tracer_payload in collection.iter_mut() {
                tracer_payload.tags.extend(tags.clone());
            }
        }
        let endpoint = Endpoint {
            url: hyper::Uri::from_str(&config.apm_dd_url)
                .expect("can't parse trace intake URL, exiting"),
            // Will be set at flush time
            api_key: None,
            timeout_ms: config.flush_timeout * S_TO_MS,
            test_token: None,
            use_system_resolver: false,
        };

        // Clone inner V07 payloads for stats generation (TracerPayload is Clone,
        // but TracerPayloadCollection is not).
        // This clone is done BEFORE filtering so stats always include sampled-out traces.
        // Only extension-side stats read it, so the other owners get an empty collection.
        let payloads_for_stats = match &payload {
            TracerPayloadCollection::V07(payloads) => {
                TracerPayloadCollection::V07(if stats_computed_by == StatsComputedBy::Extension {
                    payloads.clone()
                } else {
                    Vec::new()
                })
            }
            other => {
                error!("TRACE_PROCESSOR | Unexpected payload type for stats: {other:?}");
                TracerPayloadCollection::V07(vec![])
            }
        };

        // Rescue is independent of stats ownership. Preserve the pre-rescue stats
        // snapshot and existing forwarding behavior when the backend owns stats.
        let drop_sampled_out = stats_computed_by != StatsComputedBy::Backend;
        if let TracerPayloadCollection::V07(ref mut tracer_payloads) = payload {
            self.sample_and_filter_chunks(tracer_payloads, drop_sampled_out);
            if drop_sampled_out && tracer_payloads.is_empty() {
                return (None, payloads_for_stats);
            }
        }

        let body_size = match &payload {
            TracerPayloadCollection::V07(tracer_payloads) => tracer_payloads
                .iter()
                .map(prost::Message::encoded_len)
                .sum(),
            _ => body_size,
        };

        debug!("TRACES | trace payload size after enrichment: {body_size} bytes");

        let owned_header_tags = OwnedTracerHeaderTags::from(header_tags.clone());

        // Move original payload into builder (no clone needed)
        let builder = SendDataBuilder::new(body_size, payload, header_tags, &endpoint)
            .with_compression(CompressionStrategy::Zstd {
                level: config.apm_config_compression_level,
            })
            .with_retry_strategy(RetryStrategy::new(
                1,
                100,
                RetryBackoffType::Exponential,
                None,
            ));

        (
            Some(SendDataBuilderInfo::new(
                builder,
                body_size,
                owned_header_tags,
            )),
            payloads_for_stats,
        )
    }
}

/// A utility that is used to process, then send traces to the trace aggregator.
///
/// This applies [`AppSecProcessor::process_span`] on the `aws.lambda` span
/// contained in the traces (if any), and may buffer the traces if the
/// [`AppSecProcessor`] has not yet seen the corresponding response payload.
///
/// Once ready to flush, the traces are submitted to the provided [`Sender`].
#[derive(Clone)]
pub struct SendingTraceProcessor {
    /// The [`AppSecProcessor`] to use for security-processing the traces, if
    /// configured.
    pub appsec: Option<Arc<Mutex<AppSecProcessor>>>,
    /// The [`TraceProcessor`]  to use for transforming raw traces into
    /// [`SendDataBuilderInfo`]s before flushing.
    pub processor: Arc<dyn TraceProcessor + Send + Sync>,
    /// The [`Sender`] to use for flushing the traces to the trace aggregator.
    pub trace_tx: Sender<SendDataBuilderInfo>,
    /// The [`StatsGenerator`] to use for generating stats and sending them to
    /// the stats concentrator.
    pub stats_generator: Arc<StatsGenerator>,
}
impl SendingTraceProcessor {
    /// Processes the provided traces, then flushes them to the trace aggregator
    /// for sending to the backend.
    pub async fn send_processed_traces(
        &self,
        config: Arc<config::Config>,
        tags_provider: Arc<provider::Provider>,
        header_tags: tracer_header_tags::TracerHeaderTags<'_>,
        mut traces: Vec<Vec<pb::Span>>,
        body_size: usize,
        span_pointers: Option<Vec<SpanPointer>>,
    ) -> Result<(), SendError<SendDataBuilderInfo>> {
        traces = if let Some(appsec) = &self.appsec {
            let mut appsec = appsec.lock().await;
            traces.into_iter().filter_map(|mut trace| {
                let Some(span) = AppSecProcessor::service_entry_span_mut(&mut trace) else {
                    return Some(trace);
                };

                let (finalized, ctx) = appsec.process_span(span);
                if finalized {
                    Some(trace)
                } else if let Some(ctx) = ctx {
                    debug!(
                        "TRACE_PROCESSOR | Holding trace for App & API Protection additional data"
                    );
                    // Same sender, minus the App & API Protection processor, so the held
                    // trace is not re-held when it is flushed.
                    let sender = SendingTraceProcessor {
                        appsec: None,
                        ..self.clone()
                    };
                    let args = HoldArguments {
                        config: Arc::clone(&config),
                        tags_provider: Arc::clone(&tags_provider),
                        body_size,
                        span_pointers: span_pointers.clone(),
                        header_tags: OwnedTracerHeaderTags::from(header_tags.clone()),
                    };
                    ctx.hold_trace(trace, sender, args);
                    None
                } else {
                    Some(trace)
                }
            })
            .collect()
        } else {
            traces
        };

        if traces.is_empty() {
            debug!("TRACE_PROCESSOR | no traces left to be sent, skipping...");
            return Ok(());
        }

        // Capture before `header_tags` is moved into process_traces below.
        let client_computed_stats = header_tags.generic.client_computed_stats;

        let (payload, processed_traces) = self.processor.process_traces(
            config.clone(),
            tags_provider,
            header_tags,
            traces,
            body_size,
            span_pointers,
        );

        // This needs to be after process_traces() because process_traces()
        // performs obfuscation, and we need to compute stats on the obfuscated traces.
        // Skip extension-side stats generation when the tracer already computed stats
        // client-side (Datadog-Client-Computed-Stats), to avoid double-counting.
        if StatsComputedBy::resolve(
            config.ext.lambda_extension_compute_stats,
            client_computed_stats,
        ) == StatsComputedBy::Extension
            && let Err(err) = self.stats_generator.send(&processed_traces)
        {
            // Just log the error. We don't think trace stats are critical, so we don't want to
            // return an error if only stats fail to send.
            error!("TRACE_PROCESSOR | Error sending traces to the stats concentrator: {err}");
        }

        if let Some(payload) = payload {
            self.trace_tx.send(payload).await?;
        }
        Ok(())
    }
}

/// Error sampler with the default budget, for constructing
/// `ServerlessTraceProcessor` in tests.
#[cfg(test)]
pub(crate) fn default_error_sampler() -> Arc<std::sync::Mutex<ErrorsSampler>> {
    new_error_sampler(crate::config::DEFAULT_APM_ERROR_TPS)
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        time::{SystemTime, UNIX_EPOCH},
    };

    use libdd_trace_obfuscation::obfuscation_config::ObfuscationConfig;

    use crate::{LAMBDA_RUNTIME_SLUG, config::Config, tags::provider::Provider};

    use super::*;

    fn get_current_timestamp_nanos() -> i64 {
        i64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("time went backwards")
                .as_nanos(),
        )
        .expect("can't parse time")
    }

    fn create_test_config() -> Arc<Config> {
        Arc::new(Config {
            apm_dd_url: "https://trace.agent.datadoghq.com".to_string(),
            service: Some("test-service".to_string()),
            tags: HashMap::from([
                ("test".to_string(), "tag".to_string()),
                ("env".to_string(), "test-env".to_string()),
            ]),
            ..Config::default()
        })
    }

    fn create_tags_provider(config: Arc<Config>) -> Arc<Provider> {
        let mut metadata = HashMap::new();
        metadata.insert(
            "function_arn".to_string(),
            "arn:aws:lambda:us-west-2:123456789012:function:my-function".to_string(),
        );
        let provider = Provider::new(config, LAMBDA_RUNTIME_SLUG.to_string(), &metadata);
        Arc::new(provider)
    }

    fn create_compute_stats_config() -> Arc<Config> {
        create_compute_stats_config_with(true)
    }

    fn create_compute_stats_config_with(lambda_extension_compute_stats: bool) -> Arc<Config> {
        Arc::new(Config {
            apm_dd_url: "https://trace.agent.datadoghq.com".to_string(),
            ext: crate::config::LambdaConfig {
                lambda_extension_compute_stats,
                ..Default::default()
            },
            ..Config::default()
        })
    }

    fn create_test_processor(
        config: &Arc<Config>,
        error_sampler: Arc<std::sync::Mutex<ErrorsSampler>>,
        error_rare_sample_tracer_drop: bool,
    ) -> (Arc<Provider>, ServerlessTraceProcessor) {
        let tags_provider = Arc::new(Provider::new(
            config.clone(),
            LAMBDA_RUNTIME_SLUG.to_string(),
            &HashMap::from([("function_arn".to_string(), "test-arn".to_string())]),
        ));
        let processor = ServerlessTraceProcessor {
            obfuscation_config: Arc::new(ObfuscationConfig::default()),
            error_sampler,
            error_rare_sample_tracer_drop,
        };
        (tags_provider, processor)
    }

    fn create_test_header_tags() -> tracer_header_tags::TracerHeaderTags<'static> {
        tracer_header_tags::TracerHeaderTags {
            lang: "rust",
            lang_version: "1.0",
            lang_interpreter: "",
            lang_vendor: "",
            tracer_version: "1.0",
            container_id: "",
            generic: tracer_header_tags::TracerGenericTags::default(),
        }
    }

    fn create_test_span(
        trace_id: u64,
        span_id: u64,
        parent_id: u64,
        start: i64,
        is_top_level: bool,
        tags_provider: Arc<Provider>,
    ) -> pb::Span {
        let mut meta: HashMap<String, String> = tags_provider.get_tags_map().clone();
        meta.insert(
            "runtime-id".to_string(),
            "test-runtime-id-value".to_string(),
        );

        let mut span = pb::Span {
            trace_id,
            span_id,
            service: "test-service".to_string(),
            name: "test_name".to_string(),
            resource: "test-resource".to_string(),
            parent_id,
            start,
            duration: 5,
            error: 0,
            meta: meta.clone(),
            metrics: HashMap::new(),
            r#type: String::new(),
            meta_struct: HashMap::new(),
            span_links: vec![],
            span_events: vec![],
        };
        if is_top_level {
            span.metrics.insert("_top_level".to_string(), 1.0);
            span.meta
                .insert("_dd.origin".to_string(), "lambda".to_string());
            span.meta.insert("origin".to_string(), "lambda".to_string());
            span.meta
                .insert("functionname".to_string(), "my-function".to_string());
            span.r#type = String::new();
        }
        span
    }

    #[tokio::test]
    #[allow(clippy::unwrap_used)]
    #[cfg_attr(miri, ignore)]
    async fn test_process_trace() {
        crate::traces::http_client::ensure_crypto_provider_initialized();
        let start = get_current_timestamp_nanos();

        let tags_provider = create_tags_provider(create_test_config());
        let mut span = create_test_span(11, 222, 333, start, true, tags_provider);

        let traces: Vec<Vec<pb::Span>> = vec![vec![span.clone()]];

        // The trace processor stamps `_dd.compute_stats="1"` on each span's meta when neither
        // the extension nor the tracer computes stats (default test config: both false).
        // Mirror that on the expected span (input `traces` was already cloned above).
        span.meta
            .insert(COMPUTE_STATS_KEY.to_string(), "1".to_string());

        let header_tags = tracer_header_tags::TracerHeaderTags {
            lang: "nodejs",
            lang_version: "v19.7.0",
            lang_interpreter: "v8",
            lang_vendor: "vendor",
            tracer_version: "4.0.0",
            container_id: "33",
            generic: tracer_header_tags::TracerGenericTags::default(),
        };

        let trace_processor = ServerlessTraceProcessor {
            obfuscation_config: Arc::new(ObfuscationConfig::default()),
            error_sampler: default_error_sampler(),
            error_rare_sample_tracer_drop: false,
        };
        let config = create_test_config();
        let tags_provider = create_tags_provider(config.clone());
        let (tracer_payload, _processed_traces) = trace_processor.process_traces(
            config,
            tags_provider.clone(),
            header_tags,
            traces,
            100,
            None,
        );
        let tracer_payload = tracer_payload.expect("expected Some payload");

        let expected_tracer_payload = pb::TracerPayload {
            container_id: "33".to_string(),
            language_name: "nodejs".to_string(),
            language_version: "v19.7.0".to_string(),
            tracer_version: "4.0.0".to_string(),
            runtime_id: "test-runtime-id-value".to_string(),
            chunks: vec![pb::TraceChunk {
                priority: i32::from(i8::MIN),
                origin: "lambda".to_string(),
                spans: vec![span.clone()],
                tags: HashMap::new(),
                dropped_trace: false,
            }],
            tags: tags_provider.get_function_tags_map(),
            env: "test-env".to_string(),
            hostname: String::new(),
            app_version: String::new(),
            container_debug: None,
        };

        let received_payload = if let TracerPayloadCollection::V07(payload) =
            tracer_payload.builder.build().get_payloads()
        {
            Some(payload[0].clone())
        } else {
            None
        };

        assert_eq!(
            expected_tracer_payload,
            received_payload.expect("no payload received")
        );
    }

    #[test]
    fn test_function_tags_do_not_replace_client_span_tags() {
        let config = create_test_config();
        let tags_provider = create_tags_provider(config.clone());
        let processor = ServerlessTraceProcessor {
            obfuscation_config: Arc::new(ObfuscationConfig::default()),
            error_sampler: default_error_sampler(),
            error_rare_sample_tracer_drop: false,
        };
        // A client span whose tags describe the called resource: a table in another account and
        // Region, or another function.
        let mut span = make_tracer_drop_span(1, 1.0, 0, None);
        span.meta
            .insert("span.kind".to_string(), "client".to_string());
        span.meta
            .insert("aws_account".to_string(), "210987654321".to_string());
        span.meta
            .insert("region".to_string(), "eu-west-1".to_string());
        span.meta
            .insert("functionname".to_string(), "called-function".to_string());

        let (payload_info, _) = processor.process_traces(
            config,
            tags_provider,
            create_test_header_tags(),
            vec![vec![span]],
            0,
            None,
        );
        let send_data = payload_info.expect("expected Some payload").builder.build();
        let span = trace_spans(send_data.get_payloads())
            .next()
            .expect("expected a span");

        assert_eq!(span.meta["aws_account"], "210987654321");
        assert_eq!(span.meta["region"], "eu-west-1");
        assert_eq!(span.meta["functionname"], "called-function");
        // Keys the span does not set still come from the function tags.
        assert_eq!(span.meta["account_id"], "123456789012");
        assert_eq!(
            span.meta["function_arn"],
            "arn:aws:lambda:us-west-2:123456789012:function:my-function"
        );
        assert_eq!(span.meta["env"], "test-env");
        assert_eq!(span.meta["test"], "tag");
    }

    #[test]
    fn test_function_tags_replace_invocation_span_tags() {
        let config = create_test_config();
        let tags_provider = create_tags_provider(config.clone());
        let processor = ServerlessTraceProcessor {
            obfuscation_config: Arc::new(ObfuscationConfig::default()),
            error_sampler: default_error_sampler(),
            error_rare_sample_tracer_drop: false,
        };
        // Tracers set a lowercased `functionname` on the invocation span. The function's own
        // name must win, so every invocation span carries the same value.
        let mut span = make_tracer_drop_span(1, 1.0, 0, None);
        span.name = "aws.lambda".to_string();
        span.meta
            .insert("span.kind".to_string(), "server".to_string());
        span.meta.insert(
            "functionname".to_string(),
            "lowercased-function".to_string(),
        );

        let (payload_info, _) = processor.process_traces(
            config,
            tags_provider,
            create_test_header_tags(),
            vec![vec![span]],
            0,
            None,
        );
        let send_data = payload_info.expect("expected Some payload").builder.build();
        let span = trace_spans(send_data.get_payloads())
            .next()
            .expect("expected a span");

        assert_eq!(span.meta["functionname"], "my-function");
        assert_eq!(span.meta["region"], "us-west-2");
        assert_eq!(span.meta["aws_account"], "123456789012");
    }

    #[test]
    fn test_span_matches_tag_exact() {
        let span = Span {
            service: "my-service".to_string(),
            meta: {
                let mut meta = std::collections::HashMap::new();
                meta.insert("env".to_string(), "production".to_string());
                meta
            },
            ..Default::default()
        };

        assert!(span_matches_tag_exact(&span, "env", "production"));
        assert!(!span_matches_tag_exact(&span, "env", "")); // Empty string doesn't match non-empty value
        assert!(!span_matches_tag_exact(&span, "env", "development"));

        assert!(span_matches_tag_exact(&span, "service", "my-service"));
        assert!(!span_matches_tag_exact(&span, "service", "")); // Empty string doesn't match non-empty value
        assert!(!span_matches_tag_exact(&span, "service", "other-service"));
    }

    #[test]
    fn test_span_matches_tag_regex() {
        let span = Span {
            service: "user-service".to_string(),
            meta: {
                let mut meta = std::collections::HashMap::new();
                meta.insert("env".to_string(), "production".to_string());
                meta
            },
            ..Default::default()
        };

        assert!(span_matches_tag_regex(&span, "env", r"prod.*"));
        assert!(span_matches_tag_regex(&span, "env", ""));
        assert!(!span_matches_tag_regex(&span, "env", r"dev.*"));

        assert!(span_matches_tag_regex(&span, "service", r".*-service"));
        assert!(span_matches_tag_regex(&span, "service", ""));
        assert!(!span_matches_tag_regex(&span, "service", r"api-.*"));

        assert!(!span_matches_tag_regex(&span, "env", r"[unclosed"));
    }

    #[test]
    fn test_span_matches_tag_with_config() {
        let span = Span {
            service: "user-service".to_string(),
            meta: {
                let mut meta = std::collections::HashMap::new();
                meta.insert("env".to_string(), "test-environment".to_string());
                meta
            },
            ..Default::default()
        };

        assert!(span_matches_tag_exact(&span, "env", "test-environment"));
        assert!(!span_matches_tag_exact(&span, "env", "test"));

        assert!(span_matches_tag_regex(&span, "env", r"test.*"));
        assert!(!span_matches_tag_regex(&span, "env", r"prod.*"));
    }

    fn dns_lookup_span(hostname: &str, address: Option<&str>) -> Span {
        let mut span = Span {
            name: "dns.lookup".to_string(),
            resource: hostname.to_string(),
            ..Default::default()
        };
        span.meta
            .insert("dns.hostname".to_string(), hostname.to_string());
        if let Some(address) = address {
            span.meta
                .insert("dns.address".to_string(), address.to_string());
        }
        span
    }

    #[test]
    fn test_filter_span_keeps_external_dns_lookup() {
        for address in [Some("93.184.215.14"), Some("2606:2800:21f:cb07::1"), None] {
            let span = dns_lookup_span("example.com", address);
            assert!(
                !filter_span_from_lambda_library_or_runtime(&span),
                "expected dns.lookup of example.com ({address:?}) to be kept"
            );
        }

        // A hostname that only starts with the X-Ray daemon IP is external.
        let span = dns_lookup_span("169.254.79.129.example.com", None);
        assert!(!filter_span_from_lambda_library_or_runtime(&span));
    }

    #[test]
    fn test_filter_span_drops_internal_dns_lookup() {
        let cases = [
            ("localhost", Some("127.0.0.1")),
            ("localhost", Some("::1")),
            ("localhost", Some("::ffff:127.0.0.1")),
            ("localhost", None),
            ("my-host", Some("127.0.1.1")),
            ("my-host", Some("0.0.0.0")),
            ("my-host", Some("::")),
            ("my-host", Some("169.254.79.129")),
            ("my-host", Some("::ffff:169.254.79.129")),
            ("127.0.0.1", None),
            ("0.0.0.0", None),
        ];
        for (hostname, address) in cases {
            let span = dns_lookup_span(hostname, address);
            assert!(
                filter_span_from_lambda_library_or_runtime(&span),
                "expected dns.lookup of {hostname} ({address:?}) to be filtered"
            );
        }
    }

    #[test]
    fn test_filter_span_non_dns_lookup_behavior_unchanged() {
        // Dropped before and still dropped.
        let mut span = Span {
            name: "tcp.connect".to_string(),
            resource: "127.0.0.1".to_string(),
            ..Default::default()
        };
        assert!(filter_span_from_lambda_library_or_runtime(&span));
        span.resource = "example.com".to_string();
        span.meta
            .insert("dns.address".to_string(), "127.0.0.1:8126".to_string());
        assert!(filter_span_from_lambda_library_or_runtime(&span));

        // Kept before and still kept.
        let mut span = Span {
            name: "dns.resolve".to_string(),
            resource: "localhost".to_string(),
            ..Default::default()
        };
        span.meta
            .insert("dns.address".to_string(), "::1".to_string());
        assert!(!filter_span_from_lambda_library_or_runtime(&span));
    }

    #[test]
    fn test_filter_span_require_tags() {
        let config = Config {
            apm_filter_tags_require: Some(vec![
                "env:production".to_string(),
                "service:api".to_string(),
            ]),
            ..Default::default()
        };

        // Span that matches ALL of the require tags
        let mut span_match_all = Span::default();
        span_match_all
            .meta
            .insert("env".to_string(), "production".to_string());
        span_match_all
            .meta
            .insert("service".to_string(), "api".to_string());
        assert!(!filter_span_by_tags(&span_match_all, &config));

        // Span that matches only one of the require tags
        let mut span_partial_match = Span::default();
        span_partial_match
            .meta
            .insert("env".to_string(), "production".to_string());
        assert!(filter_span_by_tags(&span_partial_match, &config));

        // Span that doesn't match any require tags
        let mut span_no_match = Span::default();
        span_no_match
            .meta
            .insert("env".to_string(), "development".to_string());
        assert!(filter_span_by_tags(&span_no_match, &config));
    }

    #[test]
    fn test_filter_span_reject_tags() {
        let config = Config {
            apm_filter_tags_reject: Some(vec!["debug:true".to_string(), "env:test".to_string()]),
            ..Default::default()
        };

        // Span that matches a reject tag
        let mut span_reject = Span::default();
        span_reject
            .meta
            .insert("debug".to_string(), "true".to_string());
        span_reject
            .meta
            .insert("env".to_string(), "production".to_string());
        assert!(filter_span_by_tags(&span_reject, &config));

        // Span that doesn't match any reject tags
        let mut span_keep = Span::default();
        span_keep
            .meta
            .insert("env".to_string(), "production".to_string());
        assert!(!filter_span_by_tags(&span_keep, &config));
    }

    #[test]
    fn test_filter_span_require_and_reject_tags() {
        let config = Config {
            apm_filter_tags_require: Some(vec!["env:production".to_string()]),
            apm_filter_tags_reject: Some(vec!["debug:true".to_string()]),
            ..Default::default()
        };

        // Span that matches require but also matches reject
        let mut span_both = Span::default();
        span_both
            .meta
            .insert("env".to_string(), "production".to_string());
        span_both
            .meta
            .insert("debug".to_string(), "true".to_string());
        assert!(filter_span_by_tags(&span_both, &config));

        // Span that matches require and doesn't match reject
        let mut span_good = Span::default();
        span_good
            .meta
            .insert("env".to_string(), "production".to_string());
        assert!(!filter_span_by_tags(&span_good, &config));
    }

    #[test]
    fn test_root_span_filtering_drops_entire_trace() {
        use crate::tags::provider::Provider;
        use libdd_trace_obfuscation::obfuscation_config::ObfuscationConfig;
        use std::sync::Arc;

        let root_span = pb::Span {
            name: "lambda.invoke".to_string(),
            service: "my-service".to_string(),
            resource: "my-resource".to_string(),
            trace_id: 123,
            span_id: 456,
            parent_id: 0,
            start: 1000,
            duration: 5000,
            error: 0,
            meta: {
                let mut meta = std::collections::HashMap::new();
                meta.insert("env".to_string(), "test".to_string());
                meta
            },
            metrics: std::collections::HashMap::new(),
            r#type: String::new(),
            span_links: vec![],
            meta_struct: std::collections::HashMap::new(),
            span_events: vec![],
        };

        let child_span = pb::Span {
            name: "child.operation".to_string(),
            service: "my-service".to_string(),
            resource: "child-resource".to_string(),
            trace_id: 123,
            span_id: 789,
            parent_id: 456,
            start: 1100,
            duration: 1000,
            error: 0,
            meta: std::collections::HashMap::new(),
            metrics: std::collections::HashMap::new(),
            r#type: String::new(),
            span_links: vec![],
            meta_struct: std::collections::HashMap::new(),
            span_events: vec![],
        };

        let mut chunk = pb::TraceChunk {
            priority: 1,
            origin: "lambda".to_string(),
            spans: vec![root_span, child_span],
            tags: std::collections::HashMap::new(),
            dropped_trace: false,
        };

        let config = Arc::new(Config {
            apm_filter_tags_reject: Some(vec!["env:test".to_string()]),
            ..Default::default()
        });

        let mut processor = ChunkProcessor {
            config: config.clone(),
            obfuscation_config: Arc::new(ObfuscationConfig::default()),
            tags_provider: Arc::new(Provider::new(
                config,
                "lambda".to_string(),
                &std::collections::HashMap::from([(
                    "function_arn".to_string(),
                    "test-arn".to_string(),
                )]),
            )),
            span_pointers: None,
            stats_computed_by: StatsComputedBy::Backend,
        };

        processor.process(&mut chunk, 0);

        assert_eq!(
            chunk.spans.len(),
            0,
            "Entire trace should be dropped when root span matches filter rules"
        );
    }

    #[test]
    fn test_root_span_filtering_allows_trace_when_no_match() {
        use crate::tags::provider::Provider;
        use libdd_trace_obfuscation::obfuscation_config::ObfuscationConfig;
        use std::sync::Arc;

        let root_span = pb::Span {
            name: "lambda.invoke".to_string(),
            service: "my-service".to_string(),
            resource: "my-resource".to_string(),
            trace_id: 123,
            span_id: 456,
            parent_id: 0,
            start: 1000,
            duration: 5000,
            error: 0,
            meta: {
                let mut meta = std::collections::HashMap::new();
                meta.insert("env".to_string(), "production".to_string());
                meta
            },
            metrics: std::collections::HashMap::new(),
            r#type: String::new(),
            span_links: vec![],
            meta_struct: std::collections::HashMap::new(),
            span_events: vec![],
        };

        let child_span = pb::Span {
            name: "child.operation".to_string(),
            service: "my-service".to_string(),
            resource: "child-resource".to_string(),
            trace_id: 123,
            span_id: 789,
            parent_id: 456,
            start: 1100,
            duration: 1000,
            error: 0,
            meta: std::collections::HashMap::new(),
            metrics: std::collections::HashMap::new(),
            r#type: String::new(),
            span_links: vec![],
            meta_struct: std::collections::HashMap::new(),
            span_events: vec![],
        };

        let mut chunk = pb::TraceChunk {
            priority: 1,
            origin: "lambda".to_string(),
            spans: vec![root_span, child_span],
            tags: std::collections::HashMap::new(),
            dropped_trace: false,
        };

        let config = Arc::new(Config {
            apm_filter_tags_reject: Some(vec!["env:test".to_string()]),
            ..Default::default()
        });

        let mut processor = ChunkProcessor {
            config: config.clone(),
            obfuscation_config: Arc::new(ObfuscationConfig::default()),
            tags_provider: Arc::new(Provider::new(
                config,
                "lambda".to_string(),
                &std::collections::HashMap::from([(
                    "function_arn".to_string(),
                    "test-arn".to_string(),
                )]),
            )),
            span_pointers: None,
            stats_computed_by: StatsComputedBy::Backend,
        };

        processor.process(&mut chunk, 0);

        assert_eq!(
            chunk.spans.len(),
            2,
            "Trace should be kept when root span doesn't match filter rules"
        );
    }

    #[test]
    fn test_root_span_filtering_allows_trace_when_no_filter_tags() {
        use crate::tags::provider::Provider;
        use libdd_trace_obfuscation::obfuscation_config::ObfuscationConfig;
        use std::sync::Arc;

        let root_span = pb::Span {
            name: "lambda.invoke".to_string(),
            service: "my-service".to_string(),
            resource: "my-resource".to_string(),
            trace_id: 123,
            span_id: 456,
            parent_id: 0,
            start: 1000,
            duration: 5000,
            error: 0,
            meta: {
                let mut meta = std::collections::HashMap::new();
                meta.insert("env".to_string(), "production".to_string());
                meta
            },
            metrics: std::collections::HashMap::new(),
            r#type: String::new(),
            span_links: vec![],
            meta_struct: std::collections::HashMap::new(),
            span_events: vec![],
        };

        let child_span = pb::Span {
            name: "child.operation".to_string(),
            service: "my-service".to_string(),
            resource: "child-resource".to_string(),
            trace_id: 123,
            span_id: 789,
            parent_id: 456,
            start: 1100,
            duration: 1000,
            error: 0,
            meta: std::collections::HashMap::new(),
            metrics: std::collections::HashMap::new(),
            r#type: String::new(),
            span_links: vec![],
            meta_struct: std::collections::HashMap::new(),
            span_events: vec![],
        };

        let mut chunk = pb::TraceChunk {
            priority: 1,
            origin: "lambda".to_string(),
            spans: vec![root_span, child_span],
            tags: std::collections::HashMap::new(),
            dropped_trace: false,
        };

        let config = Arc::new(Config {
            ..Default::default()
        });

        let mut processor = ChunkProcessor {
            config: config.clone(),
            obfuscation_config: Arc::new(ObfuscationConfig::default()),
            tags_provider: Arc::new(Provider::new(
                config,
                "lambda".to_string(),
                &std::collections::HashMap::from([(
                    "function_arn".to_string(),
                    "test-arn".to_string(),
                )]),
            )),
            span_pointers: None,
            stats_computed_by: StatsComputedBy::Backend,
        };

        processor.process(&mut chunk, 0);

        assert_eq!(
            chunk.spans.len(),
            2,
            "Trace should be kept when no filter tags are set."
        );
    }

    /// Verifies that `process_traces` filters sampled-out chunks from the backend
    /// payload whenever stats are computed before the backend, by either the tracer
    /// or the extension, while preserving them in the stats collection when the
    /// extension computes stats. The backend-owned stats path preserves its existing
    /// forwarding behavior.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn test_process_traces_filters_sampled_out_chunks() {
        // (lambda_extension_compute_stats, client_computed_stats, expected_backend_span_count)
        let cases = [
            (false, false, 3), // backend owns stats: keep all chunks
            (true, false, 1),  // extension owns stats: filter
            (false, true, 1),  // tracer owns stats: filter
            (true, true, 1),   // tracer owns stats even when extension configured: filter
        ];

        for (compute_on_extension, client_computed_stats, expected_backend_span_count) in cases {
            let config = create_compute_stats_config_with(compute_on_extension);
            let (tags_provider, processor) =
                create_test_processor(&config, default_error_sampler(), false);
            let mut header_tags = create_test_header_tags();
            header_tags.generic.client_computed_stats = client_computed_stats;

            // Three traces: kept (priority 1), dropped (priority 0), dropped (priority -1)
            let traces = vec![
                vec![make_tracer_drop_span(1, 1.0, 0, None)],
                vec![make_tracer_drop_span(2, 0.0, 0, None)],
                vec![make_tracer_drop_span(3, -1.0, 0, None)],
            ];

            let (payload_info, stats_collection) =
                processor.process_traces(config, tags_provider, header_tags, traces, 0, None);
            let payload_info = payload_info.expect("expected Some payload");

            // Extension-side stats must see all three traces. No other owner reads them.
            let expected_stats_span_count =
                if StatsComputedBy::resolve(compute_on_extension, client_computed_stats)
                    == StatsComputedBy::Extension
                {
                    3
                } else {
                    0
                };
            let stats_span_count = trace_spans(&stats_collection).count();
            assert_eq!(
                stats_span_count, expected_stats_span_count,
                "compute_on_extension={compute_on_extension}, \
                 client_computed_stats={client_computed_stats}"
            );

            let backend_send_data = payload_info.builder.build();
            let backend_span_count = trace_spans(backend_send_data.get_payloads()).count();
            assert_eq!(
                backend_span_count, expected_backend_span_count,
                "compute_on_extension={compute_on_extension}, \
                 client_computed_stats={client_computed_stats}"
            );
        }
    }

    /// Error rescue stamps eligible errored P0 chunks for every stats owner.
    /// Rejected chunks are forwarded only on the backend-owned stats path.
    /// Priorities and the pre-rescue stats snapshot are never rewritten.
    #[test]
    #[allow(clippy::float_cmp)]
    fn test_error_sampler_rescues_errored_p0_chunks() {
        // (owner, extension stats enabled, tracer computed stats, forwarded count)
        let cases = [
            ("backend", false, false, 4),
            ("extension", true, false, 2),
            ("tracer", false, true, 2),
            ("tracer-precedence", true, true, 2),
        ];

        for (owner, compute_on_extension, client_computed_stats, forwarded_count) in cases {
            let config = create_compute_stats_config_with(compute_on_extension);
            let (tags_provider, processor) =
                create_test_processor(&config, default_error_sampler(), false);
            let mut header_tags = create_test_header_tags();
            header_tags.generic.client_computed_stats = client_computed_stats;

            // trace 1: kept normally (priority 1). trace 2: errored P0 (rescued).
            // Traces 3 (non-errored P0) and 4 (errored user drop) are not rescued.
            let traces = vec![
                vec![make_tracer_drop_span(1, 1.0, 0, None)],
                vec![make_tracer_drop_span(2, 0.0, 1, None)],
                vec![make_tracer_drop_span(3, 0.0, 0, None)],
                vec![make_tracer_drop_span(4, -1.0, 1, None)],
            ];

            let (payload_info, stats) =
                processor.process_traces(config, tags_provider, header_tags, traces, 0, None);
            let expected_stats_span_count =
                if StatsComputedBy::resolve(compute_on_extension, client_computed_stats)
                    == StatsComputedBy::Extension
                {
                    4
                } else {
                    0
                };
            assert_eq!(
                trace_spans(&stats).count(),
                expected_stats_span_count,
                "owner={owner}"
            );
            assert!(trace_spans(&stats).all(|s| !s.metrics.contains_key("_dd.errors_sr")));
            let payload_info = payload_info.expect("expected Some payload");
            let backend_send_data = payload_info.builder.build();
            let kept: Vec<(u64, f64)> = trace_spans(backend_send_data.get_payloads())
                .map(|s| (s.trace_id, s.metrics["_sampling_priority_v1"]))
                .collect();
            assert_eq!(
                kept.len(),
                forwarded_count,
                "unexpected forwarded count (owner={owner})"
            );
            assert!(
                kept.contains(&(1, 1.0)),
                "priority-1 trace kept (owner={owner})"
            );
            assert!(
                kept.contains(&(2, 0.0)),
                "errored P0 trace rescued with its original priority (owner={owner})"
            );

            let rescued_root = trace_spans(backend_send_data.get_payloads())
                .find(|s| s.trace_id == 2)
                .expect("rescued trace present");
            assert_eq!(
                rescued_root.metrics.get("_dd.errors_sr").copied(),
                Some(1.0),
                "_dd.errors_sr is exactly 1.0 for a cold sampler at low volume (owner={owner})"
            );
            assert!(
                trace_spans(backend_send_data.get_payloads())
                    .filter(|s| s.trace_id != 2)
                    .all(|s| !s.metrics.contains_key("_dd.errors_sr"))
            );
            if owner == "backend" {
                assert!(kept.contains(&(3, 0.0)));
                assert!(kept.contains(&(4, -1.0)));
            }
        }
    }

    /// With `error_rare_sample_tracer_drop` enabled, an errored chunk the tracer
    /// dropped itself (priority -1, no decision maker) is rescued like an
    /// `AutoDrop` chunk, matching the Go agent, regardless of stats ownership.
    #[test]
    fn test_error_rare_sample_tracer_drop_rescues_errored_user_drop() {
        // (owner label, lambda_extension_compute_stats, client_computed_stats)
        let cases = [
            ("backend", false, false),
            ("extension", true, false),
            ("tracer", false, true),
            ("tracer-precedence", true, true),
        ];

        for (owner, compute_on_extension, client_computed_stats) in cases {
            let config = create_compute_stats_config_with(compute_on_extension);
            let (tags_provider, processor) =
                create_test_processor(&config, default_error_sampler(), true);
            let mut header_tags = create_test_header_tags();
            header_tags.generic.client_computed_stats = client_computed_stats;

            let span = make_tracer_drop_span(7, -1.0, 1, None);

            let (payload_info, _stats) = processor.process_traces(
                config,
                tags_provider,
                header_tags,
                vec![vec![span]],
                0,
                None,
            );
            let payload_info = payload_info.expect("errored tracer drop must be rescued");
            let backend_send_data = payload_info.builder.build();
            let rescued = trace_spans(backend_send_data.get_payloads())
                .find(|span| span.trace_id == 7)
                .expect("rescued trace present");
            assert!(
                rescued.metrics.contains_key("_dd.errors_sr"),
                "_dd.errors_sr stamped on rescued root (owner={owner})"
            );
        }
    }

    /// Span factory for tracer-drop tests: a single-span trace with an explicit
    /// sampling priority and an optional decision maker in span meta.
    fn make_tracer_drop_span(
        trace_id: u64,
        priority: f64,
        error: i32,
        decision_maker: Option<&str>,
    ) -> pb::Span {
        let mut span = pb::Span {
            trace_id,
            span_id: trace_id,
            parent_id: 0,
            error,
            service: "svc".to_string(),
            name: "op".to_string(),
            resource: "res".to_string(),
            ..Default::default()
        };
        span.metrics
            .insert("_sampling_priority_v1".to_string(), priority);
        if let Some(decision_maker) = decision_maker {
            span.meta
                .insert("_dd.p.dm".to_string(), decision_maker.to_string());
        }
        span
    }

    fn trace_spans(collection: &TracerPayloadCollection) -> impl Iterator<Item = &pb::Span> {
        let TracerPayloadCollection::V07(payloads) = collection else {
            panic!("expected V07");
        };
        payloads
            .iter()
            .flat_map(|payload| &payload.chunks)
            .flat_map(|chunk| &chunk.spans)
    }

    /// Runs one trace through the processor and returns (backend kept trace ids,
    /// stats trace ids).
    fn run_single_trace(
        processor: &ServerlessTraceProcessor,
        config: &Arc<Config>,
        tags_provider: Arc<Provider>,
        trace: Vec<pb::Span>,
    ) -> (Vec<u64>, Vec<u64>) {
        let header_tags = create_test_header_tags();
        let (payload_info, stats) = processor.process_traces(
            config.clone(),
            tags_provider,
            header_tags,
            vec![trace],
            0,
            None,
        );

        let kept = payload_info
            .map(|info| {
                let backend_send_data = info.builder.build();
                trace_spans(backend_send_data.get_payloads())
                    .map(|span| span.trace_id)
                    .collect()
            })
            .unwrap_or_default();

        let in_stats = trace_spans(&stats).map(|span| span.trace_id).collect();
        (kept, in_stats)
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn error_sampler_config_is_rate_limited_with_given_tps() {
        for tps in [10.0, 2.5, 0.0, -1.0] {
            let config = error_sampler_config(tps);
            assert_eq!(config.mode, ErrorSamplerMode::RateLimited, "tps {tps}");
            assert_eq!(config.target_tps, tps, "tps {tps}");
            assert_eq!(config.extra_sample_rate, 1.0, "tps {tps}");
        }
    }

    #[test]
    fn new_error_sampler_builds_rate_limited() {
        let sampler = new_error_sampler(10.0);
        assert!(
            matches!(
                *sampler.lock().expect("lock"),
                ErrorsSampler::RateLimited(_)
            ),
            "a positive budget must build a RateLimited sampler"
        );
        assert!(
            !sampler.lock().expect("lock").is_disabled(),
            "10 tps must not disable rescue"
        );
        for tps in [0.0, -1.0] {
            assert!(
                new_error_sampler(tps).lock().expect("lock").is_disabled(),
                "{tps} tps must disable rescue"
            );
        }
    }

    /// Samples one single-span errored trace at `now`. Every call uses the same
    /// signature; `n` only spreads the trace id.
    fn sample_errored_trace(
        sampler: &std::sync::Mutex<ErrorsSampler>,
        now: i64,
        n: u64,
    ) -> SampleDecision {
        let spans = [SpanView {
            service: "svc",
            name: "op",
            resource: "res",
            error: true,
            http_status_code: None,
            error_type: None,
        }];
        let trace = TraceView {
            env: "test-env",
            trace_id: n.wrapping_mul(2_654_435_761),
            root_index: 0,
            root_global_sample_rate: 1.0,
            spans: &spans,
        };
        sampler.lock().expect("lock").sample(now, &trace)
    }

    /// A backward clock step, a gap longer than the 30s window, and the epoch
    /// fallback value must all be survivable; after the gap a cold signature
    /// falls back to rate 1.0.
    #[test]
    #[allow(clippy::float_cmp)]
    fn error_sampler_survives_clock_jumps() {
        let sampler = default_error_sampler();
        sample_errored_trace(&sampler, 1_700_000_000, 1);
        // Backward step.
        sample_errored_trace(&sampler, 1_699_999_000, 2);
        assert_eq!(
            sample_errored_trace(&sampler, 1_700_100_000, 3),
            SampleDecision::Keep { errors_sr: 1.0 },
            "after a long gap a cold signature falls back to rate 1.0"
        );
        // The `UNIX_EPOCH.elapsed()` fallback value.
        sample_errored_trace(&sampler, 0, 4);
    }

    /// A long freeze/thaw gap clears stale counters, but a throttled
    /// signature's stored rate recovers by at most 20% per evaluation, so
    /// rescue keeps working after the gap at a rate still below 1.0.
    #[test]
    fn error_sampler_stays_throttled_after_long_gap() {
        let sampler = new_error_sampler(1.0);
        let t0 = 1_700_000_000_i64;
        let mut n = 0_u64;
        for bucket in 0..4_i64 {
            for _ in 0..200 {
                n += 1;
                sample_errored_trace(&sampler, t0 + 5 * bucket, n);
            }
        }

        // All post-gap calls share one bucket, so the rate stays fixed. Ids are
        // deterministic, so this bounded scan is stable.
        let after_gap = t0 + 15 + 3600;
        let errors_sr = (n + 1..=n + 400)
            .find_map(|id| match sample_errored_trace(&sampler, after_gap, id) {
                SampleDecision::Keep { errors_sr } => Some(errors_sr),
                SampleDecision::Drop => None,
            })
            .expect("a throttled signature must still rescue some traces after a long gap");
        assert!(
            errors_sr < 1.0,
            "a previously throttled signature must stay below 1.0, got {errors_sr}"
        );
        // Stored rate 1/40 before the gap, capped at a 20% increase.
        assert!(
            (errors_sr - 0.025 * 1.2).abs() < 1e-9,
            "expected the capped recovery rate 0.03, got {errors_sr}"
        );
    }

    /// Runs one batch of 50 errored P0 traces with the same signature (distinct
    /// trace ids derived from `call`) through `processor`, returning how many
    /// spans were rescued. A batch whose chunks are all dropped returns 0.
    fn run_errored_p0_batch(
        processor: &ServerlessTraceProcessor,
        config: &Arc<Config>,
        tags_provider: &Arc<Provider>,
        call: usize,
    ) -> usize {
        let traces: Vec<Vec<pb::Span>> = (0..50)
            .map(|i| {
                let trace_id = ((call * 50 + i + 1) as u64).wrapping_mul(2_654_435_761);
                vec![make_tracer_drop_span(trace_id, 0.0, 1, None)]
            })
            .collect();

        processor
            .process_traces(
                config.clone(),
                tags_provider.clone(),
                create_test_header_tags(),
                traces,
                0,
                None,
            )
            .0
            .map_or(0, |info| {
                trace_spans(info.builder.build().get_payloads()).count()
            })
    }

    /// The rescue budget lives on the shared sampler, so it spans invocations:
    /// ten batches through one processor rescue far fewer traces than ten
    /// batches each with a fresh sampler.
    #[test]
    fn error_sampler_budget_is_shared_across_invocations() {
        let config = create_compute_stats_config();

        let (tags_provider, processor) =
            create_test_processor(&config, new_error_sampler(1.0), false);
        let shared: usize = (0..10)
            .map(|call| run_errored_p0_batch(&processor, &config, &tags_provider, call))
            .sum();

        let control: usize = (0..10)
            .map(|call| {
                let (tags_provider, processor) =
                    create_test_processor(&config, new_error_sampler(1.0), false);
                run_errored_p0_batch(&processor, &config, &tags_provider, call)
            })
            .sum();

        assert!(shared > 0, "the shared run must rescue some traces");
        assert!(
            shared * 2 < control,
            "one shared budget must rescue far fewer traces than a fresh sampler per batch: shared {shared}, control {control}"
        );
    }

    /// A manual tracer drop (priority -1 with decision maker "-4" in the root
    /// span meta) is never rescued, even with the feature enabled, matching the
    /// Go agent's `isManualUserDrop`.
    #[test]
    fn test_error_rare_sample_tracer_drop_excludes_manual_drop() {
        let config = create_compute_stats_config();
        let (tags_provider, processor) =
            create_test_processor(&config, default_error_sampler(), true);

        let trace = vec![make_tracer_drop_span(7, -1.0, 1, Some("-4"))];
        let (kept, in_stats) = run_single_trace(&processor, &config, tags_provider, trace);

        assert!(!kept.contains(&7), "manual tracer drop must not be rescued");
        assert!(
            in_stats.contains(&7),
            "dropped manual tracer drop must remain in stats"
        );
    }

    /// The decision maker is promoted from the first span carrying it, which
    /// need not be the root: a manual decision maker on a child span still
    /// marks the chunk as a manual drop.
    #[test]
    fn test_error_rare_sample_tracer_drop_manual_drop_on_child_span() {
        let config = create_compute_stats_config();
        let (tags_provider, processor) =
            create_test_processor(&config, default_error_sampler(), true);

        // Root is fine and carries no decision maker; the errored child does.
        let mut root = make_tracer_drop_span(7, -1.0, 0, None);
        root.span_id = 1;
        let mut child = make_tracer_drop_span(7, -1.0, 1, Some("-4"));
        child.span_id = 2;
        child.parent_id = 1;
        let (kept, _) = run_single_trace(&processor, &config, tags_provider, vec![root, child]);

        assert!(
            !kept.contains(&7),
            "manual decision maker on a child span must still exclude the trace"
        );
    }

    /// A decision maker other than "-4" is not a manual drop: the trace stays
    /// rescue-eligible.
    #[test]
    fn test_error_rare_sample_tracer_drop_nonmanual_decision_maker_rescued() {
        let config = create_compute_stats_config();
        let (tags_provider, processor) =
            create_test_processor(&config, default_error_sampler(), true);

        let trace = vec![make_tracer_drop_span(7, -1.0, 1, Some("-3"))];
        let (kept, _) = run_single_trace(&processor, &config, tags_provider, trace);

        assert!(
            kept.contains(&7),
            "nonmanual decision maker must not exclude the trace"
        );
    }

    /// Negative priorities other than -1 are rescue-eligible even with a manual
    /// decision maker, matching the Go agent which only special-cases -1.
    #[test]
    fn test_error_rare_sample_tracer_drop_other_negative_priority_rescued() {
        let config = create_compute_stats_config();
        let (tags_provider, processor) =
            create_test_processor(&config, default_error_sampler(), true);

        let trace = vec![make_tracer_drop_span(7, -2.0, 1, Some("-4"))];
        let (kept, _) = run_single_trace(&processor, &config, tags_provider, trace);

        assert!(
            kept.contains(&7),
            "priority -2 must stay rescue-eligible even with a manual decision maker"
        );
    }

    /// When several spans carry a decision maker, the first span in input order
    /// wins, mirroring the Go agent's promotion loop.
    #[test]
    fn test_error_rare_sample_tracer_drop_first_span_decision_maker_wins() {
        let config = create_compute_stats_config();

        for (first_dm, second_dm, rescued) in [("-3", "-4", true), ("-4", "-3", false)] {
            let (tags_provider, processor) =
                create_test_processor(&config, default_error_sampler(), true);
            let mut root = make_tracer_drop_span(7, -1.0, 1, Some(first_dm));
            root.span_id = 1;
            let mut child = make_tracer_drop_span(7, -1.0, 0, Some(second_dm));
            child.span_id = 2;
            let (kept, _) = run_single_trace(&processor, &config, tags_provider, vec![root, child]);

            assert_eq!(
                kept.contains(&7),
                rescued,
                "first span's decision maker {first_dm} must win over {second_dm}"
            );
        }
    }

    /// Without an error anywhere in the chunk, an eligible tracer drop is still
    /// dropped: the feature only widens eligibility, it does not keep traces.
    #[test]
    fn test_error_rare_sample_tracer_drop_nonerrored_still_dropped() {
        let config = create_compute_stats_config();
        let (tags_provider, processor) =
            create_test_processor(&config, default_error_sampler(), true);

        let trace = vec![make_tracer_drop_span(7, -1.0, 0, None)];
        let (kept, in_stats) = run_single_trace(&processor, &config, tags_provider, trace);

        assert!(
            !kept.contains(&7),
            "nonerrored tracer drop must stay dropped"
        );
        assert!(in_stats.contains(&7), "dropped trace must remain in stats");
    }

    /// The feature flag only widens eligibility: with the sampler disabled the
    /// errored tracer drop is still dropped.
    #[test]
    fn test_error_rare_sample_tracer_drop_requires_sampler_enabled() {
        let config = create_compute_stats_config();
        let (tags_provider, processor) =
            create_test_processor(&config, new_error_sampler(0.0), true);

        let trace = vec![make_tracer_drop_span(7, -1.0, 1, None)];
        let (kept, _) = run_single_trace(&processor, &config, tags_provider, trace);

        assert!(
            !kept.contains(&7),
            "sampler disabled must keep the tracer drop dropped"
        );
    }

    /// An error on a child span (root not errored) still makes the chunk a rescue
    /// candidate, matching the Go agent's `traceContainsError`.
    #[test]
    fn test_error_sampler_rescues_chunk_with_errored_child_span() {
        let config = create_compute_stats_config();
        let (tags_provider, processor) =
            create_test_processor(&config, default_error_sampler(), false);
        let header_tags = create_test_header_tags();

        let make_span = |span_id: u64, parent_id: u64, error: i32| -> pb::Span {
            let mut metrics = HashMap::new();
            metrics.insert("_sampling_priority_v1".to_string(), 0.0);
            pb::Span {
                trace_id: 1,
                span_id,
                parent_id,
                error,
                metrics,
                service: "svc".to_string(),
                name: "op".to_string(),
                resource: "res".to_string(),
                ..Default::default()
            }
        };

        // P0 trace whose root is fine but whose child failed (e.g. a caught
        // downstream call): still an error trace, so it must be rescued.
        let traces = vec![vec![make_span(1, 0, 0), make_span(2, 1, 1)]];

        let (payload_info, _stats) =
            processor.process_traces(config, tags_provider, header_tags, traces, 0, None);
        let payload_info = payload_info.expect("errored-child P0 trace rescued");
        let backend_send_data = payload_info.builder.build();
        let TracerPayloadCollection::V07(backend_payloads) = backend_send_data.get_payloads()
        else {
            panic!("expected V07");
        };

        let root = backend_payloads
            .iter()
            .flat_map(|tp| tp.chunks.iter())
            .flat_map(|c| c.spans.iter())
            .find(|s| s.span_id == 1)
            .expect("rescued trace present");
        assert!(
            root.metrics.contains_key("_dd.errors_sr"),
            "_dd.errors_sr stamped on rescued root"
        );
    }

    /// With error trace rescue disabled (`DD_APM_ERROR_TPS <= 0`), errored P0
    /// chunks are dropped: no rescue, no `_dd.errors_sr`.
    #[test]
    fn test_disabled_error_sampler_drops_errored_p0_chunks() {
        for tps in [0.0, -1.0] {
            let config = create_compute_stats_config();
            let (tags_provider, processor) =
                create_test_processor(&config, new_error_sampler(tps), false);
            let header_tags = create_test_header_tags();

            let traces = vec![vec![make_tracer_drop_span(1, 0.0, 1, None)]];

            let (payload_info, _stats) =
                processor.process_traces(config, tags_provider, header_tags, traces, 0, None);
            assert!(
                payload_info.is_none(),
                "errored P0 trace must stay dropped when rescue is disabled (tps {tps})"
            );
        }
    }

    #[test]
    fn test_backend_stats_forwards_unrescued_chunks() {
        for feature_enabled in [false, true] {
            for tps in [0.0, -1.0] {
                let config = create_compute_stats_config_with(false);
                let (tags_provider, processor) =
                    create_test_processor(&config, new_error_sampler(tps), feature_enabled);
                let traces = vec![
                    vec![make_tracer_drop_span(1, 0.0, 1, None)],
                    vec![make_tracer_drop_span(2, -1.0, 1, Some("-4"))],
                    vec![make_tracer_drop_span(3, 0.0, 0, None)],
                ];
                let (payload_info, stats) = processor.process_traces(
                    config,
                    tags_provider,
                    create_test_header_tags(),
                    traces,
                    0,
                    None,
                );
                let payload = payload_info
                    .expect("backend path must forward rejected chunks")
                    .builder
                    .build();
                assert_eq!(trace_spans(payload.get_payloads()).count(), 3);
                assert!(
                    trace_spans(payload.get_payloads())
                        .all(|s| !s.metrics.contains_key("_dd.errors_sr"))
                );
                assert_eq!(
                    trace_spans(&stats).count(),
                    0,
                    "only extension-side stats read the snapshot"
                );
            }
        }
    }

    /// With the error sampler disabled, an errored P0 chunk dropped from the
    /// backend payload must still appear in the stats collection, so its stats
    /// are counted.
    #[test]
    fn test_disabled_error_sampler_keeps_dropped_errored_p0_chunk_in_stats() {
        let config = create_compute_stats_config();
        let (tags_provider, processor) =
            create_test_processor(&config, new_error_sampler(0.0), false);
        let header_tags = create_test_header_tags();

        let make_span = |trace_id: u64, priority: f64, error: i32| -> pb::Span {
            let mut metrics = HashMap::new();
            metrics.insert("_sampling_priority_v1".to_string(), priority);
            pb::Span {
                trace_id,
                span_id: trace_id,
                parent_id: 0,
                error,
                metrics,
                service: "svc".to_string(),
                name: "op".to_string(),
                resource: "res".to_string(),
                ..Default::default()
            }
        };

        // trace 1: kept normally (priority 1). trace 2: errored P0, dropped
        // because the error sampler is disabled.
        let traces = vec![vec![make_span(1, 1.0, 0)], vec![make_span(2, 0.0, 1)]];

        let (payload_info, stats_collection) =
            processor.process_traces(config, tags_provider, header_tags, traces, 0, None);
        let payload_info = payload_info.expect("kept trace must produce a backend payload");

        // Stats collection must include both traces, including the dropped errored P0.
        let TracerPayloadCollection::V07(ref stats_payloads) = stats_collection else {
            panic!("expected V07");
        };
        let stats_trace_ids: Vec<u64> = stats_payloads
            .iter()
            .flat_map(|tp| tp.chunks.iter())
            .flat_map(|c| c.spans.iter())
            .map(|s| s.trace_id)
            .collect();
        assert_eq!(stats_trace_ids.len(), 2, "stats must include all traces");
        assert!(
            stats_trace_ids.contains(&2),
            "dropped errored P0 trace must still be counted in stats"
        );

        // Backend payload must only contain the kept trace.
        let backend_send_data = payload_info.builder.build();
        let TracerPayloadCollection::V07(backend_payloads) = backend_send_data.get_payloads()
        else {
            panic!("expected V07");
        };
        let backend_trace_ids: Vec<u64> = backend_payloads
            .iter()
            .flat_map(|tp| tp.chunks.iter())
            .flat_map(|c| c.spans.iter())
            .map(|s| s.trace_id)
            .collect();
        assert_eq!(
            backend_trace_ids,
            vec![1],
            "backend payload must exclude the dropped errored P0 trace"
        );
    }

    /// Verifies that `process_traces` returns `None` for the backend payload when all
    /// traces are sampled out and `lambda_extension_compute_stats` is true.
    #[test]
    fn test_process_traces_returns_none_when_all_sampled_out() {
        let config = create_compute_stats_config();
        let (tags_provider, processor) =
            create_test_processor(&config, default_error_sampler(), false);
        let header_tags = create_test_header_tags();

        let make_dropped_span = |trace_id: u64| -> pb::Span {
            let mut metrics = HashMap::new();
            metrics.insert("_sampling_priority_v1".to_string(), -1.0_f64);
            pb::Span {
                trace_id,
                span_id: trace_id,
                parent_id: 0,
                metrics,
                service: "svc".to_string(),
                name: "op".to_string(),
                resource: "res".to_string(),
                ..Default::default()
            }
        };

        let traces = vec![vec![make_dropped_span(1)], vec![make_dropped_span(2)]];

        let (payload, stats_collection) =
            processor.process_traces(config, tags_provider, header_tags, traces, 0, None);

        assert!(
            payload.is_none(),
            "backend payload must be None when all traces are sampled out"
        );

        // Stats collection must still include both traces
        let TracerPayloadCollection::V07(ref stats_payloads) = stats_collection else {
            panic!("expected V07");
        };
        let stats_span_count: usize = stats_payloads
            .iter()
            .flat_map(|tp| tp.chunks.iter())
            .map(|c| c.spans.len())
            .sum();
        assert_eq!(
            stats_span_count, 2,
            "stats must include all traces even when all are sampled out"
        );
    }

    /// Verifies that `body_size` in the returned `SendDataBuilderInfo` reflects the
    /// protobuf-encoded size of the filtered payload, not the original request body.
    #[test]
    fn test_process_traces_body_size_reflects_filtered_payload() {
        use prost::Message as _;

        let config = create_compute_stats_config();
        let (tags_provider, processor) =
            create_test_processor(&config, default_error_sampler(), false);
        let header_tags = create_test_header_tags();

        let make_span = |trace_id: u64, priority: f64| -> pb::Span {
            let mut metrics = HashMap::new();
            metrics.insert("_sampling_priority_v1".to_string(), priority);
            pb::Span {
                trace_id,
                span_id: trace_id,
                parent_id: 0,
                metrics,
                service: "svc".to_string(),
                name: "op".to_string(),
                resource: "res".to_string(),
                ..Default::default()
            }
        };

        // 1 kept trace, 3 dropped traces; original body_size is intentionally large
        let traces = vec![
            vec![make_span(1, 1.0)],
            vec![make_span(2, -1.0)],
            vec![make_span(3, -1.0)],
            vec![make_span(4, -1.0)],
        ];

        let (payload_info, stats_collection) =
            processor.process_traces(config, tags_provider, header_tags, traces, 999_999, None);

        let info = payload_info.expect("expected Some payload");

        // The reported size must equal the sum of encoded_len() of the kept TracerPayloads.
        // stats_collection has all 4 traces. Reconstruct the filtered payload (only trace_id=1
        // was kept with priority=1) and compute its encoded_len.
        let TracerPayloadCollection::V07(ref all_payloads) = stats_collection else {
            panic!("expected V07");
        };
        let expected_size: usize = all_payloads
            .iter()
            .filter_map(|tp| {
                let kept_chunks: Vec<pb::TraceChunk> = tp
                    .chunks
                    .iter()
                    .filter(|c| c.spans.iter().any(|s| s.trace_id == 1))
                    .cloned()
                    .collect();
                if kept_chunks.is_empty() {
                    None
                } else {
                    Some(pb::TracerPayload {
                        chunks: kept_chunks,
                        ..tp.clone()
                    })
                }
            })
            .map(|tp| tp.encoded_len())
            .sum();

        assert!(
            expected_size > 0,
            "expected_size must be non-zero for a non-empty payload"
        );
        assert_eq!(
            info.size, expected_size,
            "body_size must equal protobuf encoded_len of the filtered payload"
        );
        assert!(
            info.size < 999_999,
            "body_size must be smaller than the original unfiltered request size"
        );
    }

    /// `process_traces` enriches every span (adding the tags-provider map), so the
    /// payload it sends is larger than the raw msgpack the tracer posted. `body_size`
    /// must reflect that enriched, protobuf-encoded size — not the smaller ingress
    /// size — otherwise the aggregator/coalesce caps undercount and oversized payloads
    /// reach the backend and get a 413. This is the default config (no local stats).
    #[test]
    fn test_process_traces_body_size_reflects_enriched_payload() {
        let config = Arc::new(Config {
            apm_dd_url: "https://trace.agent.datadoghq.com".to_string(),
            ..Config::default()
        });
        let (tags_provider, processor) =
            create_test_processor(&config, default_error_sampler(), false);
        let header_tags = create_test_header_tags();

        let span = pb::Span {
            trace_id: 1,
            span_id: 1,
            parent_id: 0,
            service: "svc".to_string(),
            name: "op".to_string(),
            resource: "res".to_string(),
            ..Default::default()
        };
        let traces = vec![vec![span]];

        // Ingress size smaller than any real enriched payload, as it always is in
        // production (raw msgpack < enriched protobuf).
        let ingress_size = 1;
        let (payload_info, _) = processor.process_traces(
            config,
            tags_provider,
            header_tags,
            traces,
            ingress_size,
            None,
        );

        let info = payload_info.expect("expected Some payload");
        let body_size = info.size;
        let send_data = info.builder.build();
        let TracerPayloadCollection::V07(payloads) = send_data.get_payloads() else {
            panic!("expected V07");
        };
        let enriched_size: usize = payloads.iter().map(prost::Message::encoded_len).sum();

        assert_eq!(
            body_size, enriched_size,
            "body_size must equal the protobuf encoded_len of the sent payload"
        );
        assert!(
            body_size > ingress_size,
            "enrichment inflates the payload, so body_size must exceed the ingress size"
        );
    }

    fn create_inferred_span() -> pb::Span {
        let mut meta = HashMap::new();
        meta.insert("_inferred_span.tag_source".to_string(), "self".to_string());
        pb::Span {
            name: "aws.sqs".to_string(),
            service: "sqs".to_string(),
            resource: "my-queue".to_string(),
            trace_id: 1,
            span_id: 2,
            parent_id: 0,
            start: 1000,
            duration: 500,
            error: 0,
            meta,
            metrics: HashMap::new(),
            r#type: "web".to_string(),
            span_links: vec![],
            meta_struct: HashMap::new(),
            span_events: vec![],
        }
    }

    fn create_chunk_processor(config: Arc<Config>) -> ChunkProcessor {
        create_chunk_processor_with(config, false)
    }

    fn create_chunk_processor_with(
        config: Arc<Config>,
        client_computed_stats: bool,
    ) -> ChunkProcessor {
        let tags_provider = create_tags_provider(config.clone());
        let stats_computed_by = StatsComputedBy::resolve(
            config.ext.lambda_extension_compute_stats,
            client_computed_stats,
        );
        ChunkProcessor {
            config,
            obfuscation_config: Arc::new(ObfuscationConfig::default()),
            tags_provider,
            span_pointers: None,
            stats_computed_by,
        }
    }

    /// Builds a trace chunk for decision-maker promotion tests.
    fn dm_chunk(spans: Vec<pb::Span>, chunk_tags: HashMap<String, String>) -> pb::TraceChunk {
        pb::TraceChunk {
            priority: -1,
            origin: "lambda".to_string(),
            spans,
            tags: chunk_tags,
            dropped_trace: false,
        }
    }

    fn dm_span(span_id: u64, decision_maker: Option<&str>) -> pb::Span {
        let mut span = pb::Span {
            trace_id: 7,
            span_id,
            parent_id: 0,
            service: "svc".to_string(),
            name: "op".to_string(),
            resource: "res".to_string(),
            ..Default::default()
        };
        if let Some(decision_maker) = decision_maker {
            span.meta
                .insert(DECISION_MAKER_TAG.to_string(), decision_maker.to_string());
        }
        span
    }

    /// The decision maker is promoted from span meta into chunk tags, and the
    /// source span meta is left intact.
    #[test]
    fn test_decision_maker_promoted_to_chunk_tags() {
        let mut processor = create_chunk_processor(Arc::new(Config::default()));
        let mut chunk = dm_chunk(vec![dm_span(1, Some("-4"))], HashMap::new());

        processor.process(&mut chunk, 0);

        assert_eq!(
            chunk.tags.get(DECISION_MAKER_TAG).map(String::as_str),
            Some("-4"),
            "decision maker must be promoted into chunk tags"
        );
        assert_eq!(
            chunk.spans[0]
                .meta
                .get(DECISION_MAKER_TAG)
                .map(String::as_str),
            Some("-4"),
            "source span meta must be left intact"
        );
    }

    /// An existing chunk tag takes precedence over span meta and is never
    /// overwritten.
    #[test]
    fn test_existing_chunk_decision_maker_tag_takes_precedence() {
        let mut processor = create_chunk_processor(Arc::new(Config::default()));
        let mut chunk = dm_chunk(
            vec![dm_span(1, Some("-4"))],
            HashMap::from([(DECISION_MAKER_TAG.to_string(), "-3".to_string())]),
        );

        processor.process(&mut chunk, 0);

        assert_eq!(
            chunk.tags.get(DECISION_MAKER_TAG).map(String::as_str),
            Some("-3"),
            "existing chunk tag must win over span meta"
        );
        assert_eq!(
            chunk.spans[0]
                .meta
                .get(DECISION_MAKER_TAG)
                .map(String::as_str),
            Some("-4"),
            "source span meta must be left intact"
        );
    }

    /// The first span in input order carrying the key wins, even when it is a
    /// child span and the root carries a different decision maker.
    #[test]
    fn test_decision_maker_first_span_in_input_order_wins() {
        let mut processor = create_chunk_processor(Arc::new(Config::default()));
        let mut child = dm_span(1, Some("-4"));
        child.parent_id = 2;
        let root = dm_span(2, Some("-3"));
        let mut chunk = dm_chunk(vec![child, root], HashMap::new());

        processor.process(&mut chunk, 1);

        assert_eq!(
            chunk.tags.get(DECISION_MAKER_TAG).map(String::as_str),
            Some("-4"),
            "first span in input order must win over the root"
        );
    }

    /// A decision maker on a child span is promoted when the root carries none.
    #[test]
    fn test_decision_maker_promoted_from_child_span() {
        let mut processor = create_chunk_processor(Arc::new(Config::default()));
        let root = dm_span(1, None);
        let mut child = dm_span(2, Some("-4"));
        child.parent_id = 1;
        let mut chunk = dm_chunk(vec![root, child], HashMap::new());

        processor.process(&mut chunk, 0);

        assert_eq!(
            chunk.tags.get(DECISION_MAKER_TAG).map(String::as_str),
            Some("-4"),
            "child-span decision maker must be promoted"
        );
    }

    /// No chunk tag is invented when no span carries a decision maker.
    #[test]
    fn test_no_decision_maker_leaves_chunk_tags_untouched() {
        let mut processor = create_chunk_processor(Arc::new(Config::default()));
        let mut chunk = dm_chunk(vec![dm_span(1, None)], HashMap::new());

        processor.process(&mut chunk, 0);

        assert!(
            !chunk.tags.contains_key(DECISION_MAKER_TAG),
            "no decision maker tag must be invented"
        );
    }

    /// Promotion happens before filtering: the chunk tag survives even when the
    /// span that carried the decision maker is removed by runtime-span
    /// filtering.
    #[test]
    fn test_decision_maker_promoted_before_span_filtering() {
        let mut processor = create_chunk_processor(Arc::new(Config::default()));
        let mut filtered_child = dm_span(2, Some("-4"));
        filtered_child.meta.insert(
            "http.url".to_string(),
            "http://127.0.0.1:9001/2018-06-01/runtime/invocation/next".to_string(),
        );
        let root = dm_span(1, None);
        let mut chunk = dm_chunk(vec![root, filtered_child], HashMap::new());

        processor.process(&mut chunk, 0);

        assert!(
            !chunk.spans.iter().any(|s| s.span_id == 2),
            "the runtime span must have been filtered out"
        );
        assert_eq!(
            chunk.tags.get(DECISION_MAKER_TAG).map(String::as_str),
            Some("-4"),
            "promoted chunk tag must survive the span filtering"
        );
    }

    #[test]
    fn test_base_service_uses_function_name_when_no_dd_service() {
        let config = Arc::new(Config {
            service: None,
            trace_aws_service_representation_enabled: true,
            ..Config::default()
        });
        let mut processor = create_chunk_processor(config);

        let inferred_span = create_inferred_span();
        let mut chunk = pb::TraceChunk {
            priority: 1,
            origin: "lambda".to_string(),
            spans: vec![inferred_span],
            tags: HashMap::new(),
            dropped_trace: false,
        };

        processor.process(&mut chunk, 0);

        assert_eq!(
            chunk.spans[0]
                .meta
                .get("_dd.base_service")
                .expect("_dd.base_service should be present"),
            "my-function",
            "base_service should be the function name when DD_SERVICE is not set"
        );
    }

    #[test]
    fn test_base_service_uses_dd_service_when_set() {
        let config = Arc::new(Config {
            service: Some("my-payments-api".to_string()),
            trace_aws_service_representation_enabled: true,
            ..Config::default()
        });
        let mut processor = create_chunk_processor(config);

        let inferred_span = create_inferred_span();
        let mut chunk = pb::TraceChunk {
            priority: 1,
            origin: "lambda".to_string(),
            spans: vec![inferred_span],
            tags: HashMap::new(),
            dropped_trace: false,
        };

        processor.process(&mut chunk, 0);

        assert_eq!(
            chunk.spans[0]
                .meta
                .get("_dd.base_service")
                .expect("_dd.base_service should be present"),
            "my-payments-api",
            "base_service should be DD_SERVICE when set"
        );
    }

    #[test]
    fn test_base_service_is_aws_lambda_when_representation_disabled() {
        let config = Arc::new(Config {
            service: Some("my-payments-api".to_string()),
            trace_aws_service_representation_enabled: false,
            ..Config::default()
        });
        let mut processor = create_chunk_processor(config);

        let inferred_span = create_inferred_span();
        let mut chunk = pb::TraceChunk {
            priority: 1,
            origin: "lambda".to_string(),
            spans: vec![inferred_span],
            tags: HashMap::new(),
            dropped_trace: false,
        };

        processor.process(&mut chunk, 0);

        assert_eq!(
            chunk.spans[0]
                .meta
                .get("_dd.base_service")
                .expect("_dd.base_service should be present"),
            "aws.lambda",
            "base_service should be 'aws.lambda' when representation is disabled"
        );
    }

    /// `processor.rs` builds the invocation span with
    /// `get_default_service_name(.., "aws.lambda", representation_enabled)`, so when
    /// AWS service representation is disabled the invocation span starts out named
    /// `aws.lambda` even though `DD_SERVICE` is set. This normalization step is what
    /// puts it back on `DD_SERVICE`, and it is the reason the inferred-span base
    /// service override in `span_inferrer.rs` stays consistent with the invocation
    /// span in that configuration rather than diverging from it.
    #[test]
    fn test_invocation_span_normalized_to_dd_service_when_representation_disabled() {
        let config = Arc::new(Config {
            service: Some("My-Payments-API".to_string()),
            trace_aws_service_representation_enabled: false,
            ..Config::default()
        });
        let mut processor = create_chunk_processor(config);

        let invocation_span = pb::Span {
            name: "aws.lambda".to_string(),
            service: "aws.lambda".to_string(),
            resource: "my-function".to_string(),
            ..create_inferred_span()
        };
        let mut chunk = pb::TraceChunk {
            priority: 1,
            origin: "lambda".to_string(),
            spans: vec![invocation_span],
            tags: HashMap::new(),
            dropped_trace: false,
        };

        processor.process(&mut chunk, 0);

        assert_eq!(
            chunk.spans[0].service, "my-payments-api",
            "invocation span should be normalized to the lowercased DD_SERVICE, \
             matching what apply_base_service_override puts on inferred spans"
        );
    }

    #[test]
    fn test_base_service_not_set_on_non_inferred_spans() {
        let config = Arc::new(Config {
            service: Some("my-service".to_string()),
            trace_aws_service_representation_enabled: true,
            ..Config::default()
        });
        let mut processor = create_chunk_processor(config);

        let regular_span = pb::Span {
            name: "http.request".to_string(),
            service: "my-service".to_string(),
            resource: "GET /users".to_string(),
            trace_id: 1,
            span_id: 3,
            parent_id: 0,
            start: 1000,
            duration: 500,
            error: 0,
            meta: HashMap::new(),
            metrics: HashMap::new(),
            r#type: "web".to_string(),
            span_links: vec![],
            meta_struct: HashMap::new(),
            span_events: vec![],
        };
        let mut chunk = pb::TraceChunk {
            priority: 1,
            origin: "lambda".to_string(),
            spans: vec![regular_span],
            tags: HashMap::new(),
            dropped_trace: false,
        };

        processor.process(&mut chunk, 0);

        assert!(
            !chunk.spans[0].meta.contains_key("_dd.base_service"),
            "base_service should not be set on non-inferred spans"
        );
    }

    #[test]
    fn test_base_service_not_overwritten_when_already_set() {
        let config = Arc::new(Config {
            service: Some("my-service".to_string()),
            trace_aws_service_representation_enabled: true,
            ..Config::default()
        });
        let mut processor = create_chunk_processor(config);

        let mut inferred_span = create_inferred_span();
        inferred_span.meta.insert(
            "_dd.base_service".to_string(),
            "tracer-set-value".to_string(),
        );
        let mut chunk = pb::TraceChunk {
            priority: 1,
            origin: "lambda".to_string(),
            spans: vec![inferred_span],
            tags: HashMap::new(),
            dropped_trace: false,
        };

        processor.process(&mut chunk, 0);

        assert_eq!(
            chunk.spans[0]
                .meta
                .get("_dd.base_service")
                .expect("_dd.base_service should be present"),
            "tracer-set-value",
            "base_service should not be overwritten when already set by the tracer"
        );
    }

    /// APMSVLS-487 Tier 1: `ChunkProcessor::process` stamps `_dd.compute_stats="1"` on each
    /// span's meta IFF neither the extension nor the tracer computes stats; otherwise the key
    /// is absent. Assert directly on `Span.meta` (NOT `TracerPayload.tags`) — guards #1118.
    #[test]
    fn test_compute_stats_truth_table() {
        // (lambda_extension_compute_stats, client_computed_stats) -> expected meta value
        let cases = [
            (false, false, Some("1")), // nobody computed -> tell backend to compute
            (false, true, None),       // tracer computed -> absent
            (true, false, None),       // extension computes -> absent
            (true, true, None),        // both -> absent
        ];

        for (compute_on_extension, client_computed_stats, expected) in cases {
            let config = Arc::new(Config {
                ext: crate::config::LambdaConfig {
                    lambda_extension_compute_stats: compute_on_extension,
                    ..Default::default()
                },
                ..Config::default()
            });
            let mut processor = create_chunk_processor_with(config, client_computed_stats);

            let span = pb::Span {
                name: "http.request".to_string(),
                service: "my-service".to_string(),
                resource: "GET /users".to_string(),
                trace_id: 1,
                span_id: 2,
                parent_id: 0,
                start: 1000,
                duration: 500,
                error: 0,
                meta: HashMap::new(),
                metrics: HashMap::new(),
                r#type: "web".to_string(),
                meta_struct: HashMap::new(),
                span_links: vec![],
                span_events: vec![],
            };
            let mut chunk = pb::TraceChunk {
                priority: 1,
                origin: "lambda".to_string(),
                spans: vec![span],
                tags: HashMap::new(),
                dropped_trace: false,
            };

            processor.process(&mut chunk, 0);

            let actual = chunk.spans[0]
                .meta
                .get(COMPUTE_STATS_KEY)
                .map(String::as_str);
            assert_eq!(
                actual, expected,
                "compute_on_extension={compute_on_extension}, client_computed_stats={client_computed_stats}"
            );
        }
    }

    /// APMSVLS-487 Tier 1: `send_processed_traces` only generates extension-side stats when
    /// `lambda_extension_compute_stats == true AND client_computed_stats == false`. Drive the
    /// real concentrator and assert a flushed payload is present/absent accordingly.
    #[tokio::test]
    #[allow(clippy::unwrap_used)]
    #[cfg_attr(miri, ignore)]
    async fn test_stats_skip_guard_via_send_processed_traces() {
        use crate::traces::stats_concentrator_service::StatsConcentratorService;

        crate::traces::http_client::ensure_crypto_provider_initialized();

        // (compute_on_extension, client_computed_stats) -> stats payload expected?
        let cases = [
            (true, false, true),   // extension computes, tracer didn't -> stats generated
            (true, true, false),   // tracer computed -> skip
            (false, false, false), // extension doesn't compute -> skip
            (false, true, false),  // both off / tracer computed -> skip
        ];

        for (compute_on_extension, client_computed_stats, expect_stats) in cases {
            let config = Arc::new(Config {
                apm_dd_url: "https://trace.agent.datadoghq.com".to_string(),
                service: Some("test-service".to_string()),
                ext: crate::config::LambdaConfig {
                    lambda_extension_compute_stats: compute_on_extension,
                    ..Default::default()
                },
                ..Config::default()
            });

            let (concentrator_service, concentrator_handle) =
                StatsConcentratorService::new(config.clone());
            tokio::spawn(concentrator_service.run());

            let (trace_tx, mut trace_rx) = tokio::sync::mpsc::channel(8);
            // Drain the trace channel so send() never blocks.
            tokio::spawn(async move { while trace_rx.recv().await.is_some() {} });

            let sender = SendingTraceProcessor {
                appsec: None,
                processor: Arc::new(ServerlessTraceProcessor {
                    obfuscation_config: Arc::new(ObfuscationConfig::default()),
                    error_sampler: default_error_sampler(),
                    error_rare_sample_tracer_drop: false,
                }),
                trace_tx,
                stats_generator: Arc::new(StatsGenerator::new(concentrator_handle.clone())),
            };

            let start = get_current_timestamp_nanos();
            let tags_provider = create_tags_provider(config.clone());
            let span = create_test_span(1, 2, 0, start, true, tags_provider.clone());
            let header_tags = tracer_header_tags::TracerHeaderTags {
                lang: "nodejs",
                lang_version: "v19.7.0",
                lang_interpreter: "v8",
                lang_vendor: "vendor",
                tracer_version: "4.0.0",
                container_id: "33",
                generic: tracer_header_tags::TracerGenericTags {
                    client_computed_stats,
                    ..Default::default()
                },
            };

            sender
                .send_processed_traces(
                    config,
                    tags_provider,
                    header_tags,
                    vec![vec![span]],
                    100,
                    None,
                )
                .await
                .expect("send_processed_traces failed");

            let payload = concentrator_handle.flush(true).await.expect("flush failed");

            assert_eq!(
                payload.is_some(),
                expect_stats,
                "compute_on_extension={compute_on_extension}, client_computed_stats={client_computed_stats}"
            );
        }
    }
}
