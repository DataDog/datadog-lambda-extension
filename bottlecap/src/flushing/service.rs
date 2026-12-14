//! `FlushingService` for coordinating flush operations across multiple flusher types.

use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tracing::{debug, error};

use dogstatsd::{
    aggregator::{AggregatorHandle as MetricsAggregatorHandle, FlushResponse},
    api_key::ApiKeyFactory,
    flusher::Flusher as MetricsFlusher,
};

use crate::flushing::handles::{FlushHandles, MetricsRetryBatch};
use crate::logs::flusher::LogsFlusher;
use crate::traces::{
    proxy_flusher::Flusher as ProxyFlusher, stats_flusher::StatsFlusher,
    trace_flusher::TraceFlusher,
};

/// Time kept free before an INVOKE deadline so the extension can still call `/next`.
const INVOKE_MARGIN: Duration = Duration::from_millis(500);
/// Time kept free before a SHUTDOWN deadline. No `/next` call follows.
const SHUTDOWN_MARGIN: Duration = Duration::from_millis(200);
/// Upper bound for one blocking flush, so an unreachable intake cannot hold
/// the Invoke phase for the flushers' full retry time.
const MAX_FLUSH_BUDGET: Duration = Duration::from_secs(5);
/// A flush with less time than this is skipped.
const MIN_FLUSH_BUDGET: Duration = Duration::from_millis(100);

/// The deadline a blocking flush must end before. Deadlines are Unix epoch
/// milliseconds from the Extensions API. When the deadline is not known, the
/// flush gets [`MAX_FLUSH_BUDGET`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Deadline {
    /// The deadline of an INVOKE.
    Invoke(Option<u64>),
    /// The deadline of a SHUTDOWN.
    Shutdown(Option<u64>),
    /// No limit. Only for the test-mode binary, which has no deadline.
    Unbounded,
}

impl Deadline {
    /// Time a blocking flush may take at `now_ms`. Returns `None` when too
    /// little time is left to flush.
    fn budget(self, now_ms: u64) -> Option<Duration> {
        let (deadline_ms, margin) = match self {
            Self::Invoke(deadline_ms) => (deadline_ms, INVOKE_MARGIN),
            Self::Shutdown(deadline_ms) => (deadline_ms, SHUTDOWN_MARGIN),
            Self::Unbounded => return Some(Duration::MAX),
        };
        let Some(deadline_ms) = deadline_ms else {
            return Some(MAX_FLUSH_BUDGET);
        };
        let remaining = Duration::from_millis(deadline_ms.saturating_sub(now_ms));
        let budget = remaining.saturating_sub(margin).min(MAX_FLUSH_BUDGET);
        (budget >= MIN_FLUSH_BUDGET).then_some(budget)
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Runs `flush` within the budget of `deadline`. A skipped flush leaves its
/// data where it is and returns `false`. A flush that runs out of time drops
/// the payloads it holds and returns `true`.
async fn within_deadline(
    deadline: Deadline,
    what: &str,
    flush: impl Future<Output = bool>,
) -> bool {
    let Some(budget) = deadline.budget(now_ms()) else {
        debug!("FLUSHING_SERVICE | Skipping {what}, the deadline is too close");
        return false;
    };
    tokio::time::timeout(budget, flush)
        .await
        .unwrap_or_else(|_| {
            error!("FLUSHING_SERVICE | {what} did not finish in {budget:?}, dropping its payloads");
            true
        })
}

/// Service for coordinating flush operations across all flusher types.
///
/// This service provides a unified interface for:
/// - Spawning non-blocking flush tasks
/// - Awaiting pending flush handles with retry logic
/// - Performing blocking flushes (spawn + await)
pub struct FlushingService {
    // Flushers
    logs_flusher: LogsFlusher,
    trace_flusher: Arc<TraceFlusher>,
    stats_flusher: Arc<StatsFlusher>,
    proxy_flusher: Arc<ProxyFlusher>,
    metrics_flushers: Arc<Vec<MetricsFlusher>>,

    /// Optional extension-side DSM processor. When present, its aggregated
    /// pipeline-stats payload is drained into the proxy aggregator immediately
    /// before each proxy flush. `None` unless `DD_DATA_STREAMS_ENABLED` is set.
    dsm_processor: Option<Arc<crate::traces::data_streams::DsmProcessor>>,

    // Metrics aggregator handle for getting data to flush
    metrics_aggr_handle: MetricsAggregatorHandle,

    /// The flushers' API key factory, see [`load_api_key`](Self::load_api_key).
    api_key_factory: Arc<ApiKeyFactory>,

    // Pending flush handles
    handles: FlushHandles,
}

impl FlushingService {
    /// Creates a new `FlushingService` with the given flushers.
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        logs_flusher: LogsFlusher,
        trace_flusher: Arc<TraceFlusher>,
        stats_flusher: Arc<StatsFlusher>,
        proxy_flusher: Arc<ProxyFlusher>,
        metrics_flushers: Arc<Vec<MetricsFlusher>>,
        metrics_aggr_handle: MetricsAggregatorHandle,
        dsm_processor: Option<Arc<crate::traces::data_streams::DsmProcessor>>,
        api_key_factory: Arc<ApiKeyFactory>,
    ) -> Self {
        Self {
            logs_flusher,
            trace_flusher,
            stats_flusher,
            proxy_flusher,
            metrics_flushers,
            dsm_processor,
            metrics_aggr_handle,
            api_key_factory,
            handles: FlushHandles::new(),
        }
    }

    /// Loads the API key right before the metrics flushers read it through the
    /// factory directly, so they do not start a load that a deadline can cut.
    /// See [`get_api_key`](crate::flushing::get_api_key).
    async fn load_api_key(&self) {
        crate::flushing::get_api_key(&self.api_key_factory).await;
    }

    /// Returns `true` if any flush operation is still pending.
    #[must_use]
    pub fn has_pending_handles(&self) -> bool {
        self.handles.has_pending()
    }

    /// Spawns non-blocking flush tasks for all flushers.
    ///
    /// This method spawns async tasks for logs, traces, metrics, stats, and proxy flushers.
    /// The tasks run concurrently and their handles are stored for later awaiting.
    ///
    /// For metrics, this first fetches data from the aggregator, then spawns flush tasks
    /// for each metrics flusher (supporting multiple endpoints).
    pub async fn spawn_non_blocking(&mut self) {
        // Spawn logs flush
        let lf = self.logs_flusher.clone();
        self.handles
            .log_flush_handles
            .push(tokio::spawn(async move { lf.flush(None).await }));

        // Spawn traces flush
        let tf = self.trace_flusher.clone();
        self.handles
            .trace_flush_handles
            .push(tokio::spawn(async move {
                tf.flush(None).await.unwrap_or_default()
            }));

        // Spawn metrics flush
        // First get the data from aggregator, then spawn flush tasks for each flusher
        let flush_response = self
            .metrics_aggr_handle
            .clone()
            .flush()
            .await
            .expect("can't flush metrics handle");
        let series = flush_response.series;
        let sketches = flush_response.distributions;

        for (idx, flusher) in self.metrics_flushers.iter().enumerate() {
            let flusher = flusher.clone();
            let series_clone = series.clone();
            let sketches_clone = sketches.clone();
            let handle = tokio::spawn(async move {
                let (retry_series, retry_sketches) = flusher
                    .flush_metrics(series_clone, sketches_clone)
                    .await
                    .unwrap_or_default();
                MetricsRetryBatch {
                    flusher_id: idx,
                    series: retry_series,
                    sketches: retry_sketches,
                }
            });
            self.handles.metric_flush_handles.push(handle);
        }

        // Spawn stats flush
        let sf = Arc::clone(&self.stats_flusher);
        self.handles
            .stats_flush_handles
            .push(tokio::spawn(async move {
                sf.flush(false, None).await.unwrap_or_default()
            }));

        // Drain DSM pipeline stats into the proxy aggregator before flushing.
        if let Some(dsm) = &self.dsm_processor {
            dsm.drain_into_proxy().await;
        }

        // Spawn proxy flush
        let pf = self.proxy_flusher.clone();
        self.handles
            .proxy_flush_handles
            .push(tokio::spawn(async move {
                pf.flush(None).await.unwrap_or_default()
            }));
    }

    /// Awaits all pending flush handles and performs retry for failed flushes.
    ///
    /// This method:
    /// 1. Drains all pending handles
    /// 2. Awaits each handle's completion
    /// 3. For failed flushes that returned retry data, spawns redrive tasks
    /// 4. Waits for all redrive tasks to complete
    ///
    /// # Returns
    ///
    /// Returns `true` if any flush operation encountered an error.
    ///
    /// Waits no longer than the budget of `deadline`, at most 5 s.
    pub async fn await_handles(&mut self, deadline: Deadline) -> bool {
        within_deadline(deadline, "redrive", self.await_handles_inner()).await
    }

    #[allow(clippy::too_many_lines)]
    async fn await_handles_inner(&mut self) -> bool {
        let mut joinset = tokio::task::JoinSet::new();
        let mut flush_error = false;

        // Await stats handles with retry
        for handle in self.handles.stats_flush_handles.drain(..) {
            match handle.await {
                Ok(retry) => {
                    let sf = self.stats_flusher.clone();
                    if !retry.is_empty() {
                        debug!(
                            "FLUSHING_SERVICE | redriving {:?} stats payloads",
                            retry.len()
                        );
                        joinset.spawn(async move {
                            sf.flush(false, Some(retry)).await;
                        });
                    }
                }
                Err(e) => {
                    error!("FLUSHING_SERVICE | stats flush error {e:?}");
                    flush_error = true;
                }
            }
        }

        // Await trace handles with retry
        for handle in self.handles.trace_flush_handles.drain(..) {
            match handle.await {
                Ok(retry) => {
                    let tf = self.trace_flusher.clone();
                    if !retry.is_empty() {
                        debug!(
                            "FLUSHING_SERVICE | redriving {:?} trace payloads",
                            retry.len()
                        );
                        joinset.spawn(async move {
                            tf.flush(Some(retry)).await;
                        });
                    }
                }
                Err(e) => {
                    error!("FLUSHING_SERVICE | redrive trace error {e:?}");
                }
            }
        }

        // Await log handles with retry
        for handle in self.handles.log_flush_handles.drain(..) {
            match handle.await {
                Ok(retry) => {
                    if !retry.is_empty() {
                        debug!(
                            "FLUSHING_SERVICE | redriving {:?} log payloads",
                            retry.len()
                        );
                    }
                    for item in retry {
                        let lf = self.logs_flusher.clone();
                        match item.try_clone() {
                            Some(item_clone) => {
                                joinset.spawn(async move {
                                    lf.flush(Some(item_clone)).await;
                                });
                            }
                            None => {
                                error!("FLUSHING_SERVICE | Can't clone redrive log payloads");
                            }
                        }
                    }
                }
                Err(e) => {
                    error!("FLUSHING_SERVICE | redrive log error {e:?}");
                }
            }
        }

        // The metrics redrive reads the key through the factory directly.
        self.load_api_key().await;
        // Await metrics handles with retry
        for handle in self.handles.metric_flush_handles.drain(..) {
            let mf = self.metrics_flushers.clone();
            match handle.await {
                Ok(retry_batch) => {
                    if !retry_batch.series.is_empty() || !retry_batch.sketches.is_empty() {
                        debug!(
                            "FLUSHING_SERVICE | redriving {:?} series and {:?} sketch payloads",
                            retry_batch.series.len(),
                            retry_batch.sketches.len()
                        );
                        joinset.spawn(async move {
                            if let Some(flusher) = mf.get(retry_batch.flusher_id) {
                                flusher
                                    .flush_metrics(retry_batch.series, retry_batch.sketches)
                                    .await;
                            }
                        });
                    }
                }
                Err(e) => {
                    error!("FLUSHING_SERVICE | redrive metrics error {e:?}");
                }
            }
        }

        // Await proxy handles with retry
        for handle in self.handles.proxy_flush_handles.drain(..) {
            match handle.await {
                Ok(batch) => {
                    if !batch.is_empty() {
                        debug!(
                            "FLUSHING_SERVICE | Redriving {:?} APM proxy payloads",
                            batch.len()
                        );
                    }

                    let pf = self.proxy_flusher.clone();
                    joinset.spawn(async move {
                        pf.flush(Some(batch)).await;
                    });
                }
                Err(e) => {
                    error!("FLUSHING_SERVICE | Redrive error in APM proxy: {e:?}");
                }
            }
        }

        // Wait for all redrive operations to complete
        while let Some(result) = joinset.join_next().await {
            if let Err(e) = result {
                error!("FLUSHING_SERVICE | redrive request error {e:?}");
                flush_error = true;
            }
        }

        flush_error
    }

    /// Performs a blocking flush of all telemetry data.
    ///
    /// Flushes logs, metrics (series and distributions), traces, stats, and APM proxy
    /// data in parallel using `tokio::join!`. Unlike `spawn_non_blocking`, this waits
    /// for all flushes to complete before returning.
    ///
    /// The stats flusher respects its normal timing constraints (time-based bucketing),
    /// which may result in some stats being held back until the next flush cycle.
    ///
    /// Returns `true` when at least one flusher finished with payloads it could
    /// not deliver. See [`flush_blocking_inner`](Self::flush_blocking_inner).
    ///
    /// Takes no longer than the budget of `deadline`, at most 5 s.
    pub async fn flush_blocking(&self, deadline: Deadline) -> bool {
        within_deadline(
            deadline,
            "flush",
            Box::pin(self.flush_blocking_inner(false)),
        )
        .await
    }

    /// Performs a final blocking flush of all telemetry data before shutdown.
    ///
    /// Flushes logs, metrics (series and distributions), traces, stats, and APM proxy
    /// data in parallel. Unlike `flush_blocking`, this forces the stats flusher to
    /// flush immediately regardless of its normal timing constraints.
    ///
    /// Use this during shutdown when this is the last opportunity to send data.
    ///
    /// Returns `true` when at least one flusher finished with payloads it could
    /// not deliver. See [`flush_blocking_inner`](Self::flush_blocking_inner).
    ///
    /// Takes no longer than the budget of `deadline`, at most 5 s.
    pub async fn flush_blocking_final(&self, deadline: Deadline) -> bool {
        within_deadline(
            deadline,
            "final flush",
            Box::pin(self.flush_blocking_inner(true)),
        )
        .await
    }

    /// Internal implementation for blocking flush operations.
    ///
    /// Fetches metrics from the aggregator and flushes all data types in parallel.
    ///
    /// Returns `true` when at least one flusher handed back payloads it could
    /// not deliver after exhausting its own retries. Unlike the
    /// [`spawn_non_blocking`](Self::spawn_non_blocking) path, this one does not
    /// redrive them, so the return value is the only signal that data was
    /// drained without reaching the intake.
    async fn flush_blocking_inner(&self, force_stats: bool) -> bool {
        // Before the aggregators drain, so a slow first load that runs out of
        // time leaves their data for the next flush.
        self.load_api_key().await;
        // A failed handle means the aggregator task is gone and its buffered
        // metrics are lost, so report them as undelivered and continue with an
        // empty response rather than panicking: the release profile uses
        // panic = "abort", so a panic here would take down the process.
        let (flush_response, metrics_handle_failed) = match self.metrics_aggr_handle.flush().await {
            Ok(response) => (response, false),
            Err(e) => {
                error!("FLUSHING_SERVICE | Metrics aggregator handle failed to flush: {e}");
                (
                    FlushResponse {
                        series: Vec::new(),
                        distributions: Vec::new(),
                    },
                    true,
                )
            }
        };

        // `flush_metrics` sends from tasks it spawns. When the deadline cuts the
        // flush, those tasks are detached, not cancelled: they finish or fail on
        // their own, bounded by the client timeouts, and are not redriven.
        let metrics_futures: Vec<_> = self
            .metrics_flushers
            .iter()
            .map(|f| {
                f.flush_metrics(
                    flush_response.series.clone(),
                    flush_response.distributions.clone(),
                )
            })
            .collect();

        // Drain DSM pipeline stats into the proxy aggregator before flushing.
        if let Some(dsm) = &self.dsm_processor {
            dsm.drain_into_proxy().await;
        }

        let (logs, metrics, traces, stats, proxy) = tokio::join!(
            self.logs_flusher.flush(None),
            futures::future::join_all(metrics_futures),
            self.trace_flusher.flush(None),
            self.stats_flusher.flush(force_stats, None),
            self.proxy_flusher.flush(None),
        );

        let undelivered = [
            ("logs", !logs.is_empty()),
            (
                "metrics",
                metrics_handle_failed
                    || metrics.iter().any(|retry| {
                        retry.as_ref().is_some_and(|(series, sketches)| {
                            !series.is_empty() || !sketches.is_empty()
                        })
                    }),
            ),
            ("traces", traces.is_some_and(|t| !t.is_empty())),
            ("stats", stats.is_some_and(|s| !s.is_empty())),
            ("proxy", proxy.is_some_and(|p| !p.is_empty())),
        ];

        let failed: Vec<&str> = undelivered
            .iter()
            .filter_map(|(name, failed)| failed.then_some(*name))
            .collect();

        if !failed.is_empty() {
            error!(
                "FLUSHING_SERVICE | Dropping undelivered payloads after blocking flush: {}",
                failed.join(", ")
            );
        }

        !failed.is_empty()
    }
}

impl std::fmt::Debug for FlushingService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FlushingService")
            .field("handles", &self.handles)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use crate::config::Config;
    use crate::flushing::service::{
        Deadline, FlushingService, MAX_FLUSH_BUDGET, MIN_FLUSH_BUDGET, now_ms, within_deadline,
    };
    use crate::lifecycle::invocation::processor_service::InvocationProcessorHandle;
    use crate::logs::{aggregator_service::AggregatorService, flusher::LogsFlusher};
    use crate::startup::build_trace_agent;
    use crate::tags::provider::Provider as TagProvider;
    use dogstatsd::{
        aggregator::AggregatorService as MetricsAggregatorService, api_key::ApiKeyFactory,
        constants::CONTEXTS, metric::EMPTY_TAGS,
    };
    use httpmock::prelude::*;
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    const NOW: u64 = 1_700_000_000_000;

    fn invoke(in_ms: u64) -> Deadline {
        Deadline::Invoke(Some(NOW + in_ms))
    }

    #[test]
    fn invoke_budget_keeps_500ms_margin() {
        assert_eq!(
            invoke(2_000).budget(NOW),
            Some(Duration::from_millis(1_500))
        );
    }

    #[test]
    fn shutdown_budget_keeps_200ms_margin() {
        assert_eq!(
            Deadline::Shutdown(Some(NOW + 2_000)).budget(NOW),
            Some(Duration::from_millis(1_800))
        );
    }

    #[test]
    fn budget_is_capped() {
        assert_eq!(invoke(900_000).budget(NOW), Some(MAX_FLUSH_BUDGET));
        assert_eq!(
            Deadline::Shutdown(Some(NOW + 900_000)).budget(NOW),
            Some(MAX_FLUSH_BUDGET)
        );
    }

    #[test]
    fn unknown_deadline_gets_the_cap() {
        assert_eq!(Deadline::Invoke(None).budget(NOW), Some(MAX_FLUSH_BUDGET));
        assert_eq!(Deadline::Shutdown(None).budget(NOW), Some(MAX_FLUSH_BUDGET));
        assert_eq!(Deadline::Unbounded.budget(NOW), Some(Duration::MAX));
    }

    #[test]
    fn budget_skips_when_deadline_is_close_or_past() {
        assert_eq!(invoke(50).budget(NOW), None);
        assert_eq!(invoke(500).budget(NOW), None);
        assert_eq!(invoke(0).budget(NOW), None);
        assert_eq!(Deadline::Invoke(Some(NOW - 1_000)).budget(NOW), None);
        assert_eq!(invoke(600).budget(NOW), Some(MIN_FLUSH_BUDGET));
        assert_eq!(invoke(599).budget(NOW), None);
        assert_eq!(
            Deadline::Shutdown(Some(NOW + 300)).budget(NOW),
            Some(MIN_FLUSH_BUDGET)
        );
        assert_eq!(Deadline::Shutdown(Some(NOW + 299)).budget(NOW), None);
    }

    #[tokio::test]
    async fn flush_that_never_finishes_ends_within_budget() {
        let start = Instant::now();
        let dropped = within_deadline(
            Deadline::Invoke(Some(now_ms() + 1_000)),
            "flush",
            std::future::pending::<bool>(),
        )
        .await;
        assert!(dropped);
        assert!(start.elapsed() < Duration::from_millis(750));
    }

    #[tokio::test]
    async fn skipped_flush_is_not_polled() {
        let dropped = within_deadline(Deadline::Invoke(Some(now_ms() + 100)), "flush", async {
            panic!("a skipped flush must not run")
        })
        .await;
        assert!(!dropped);
    }

    #[tokio::test]
    async fn unbounded_flush_returns_its_result() {
        assert!(within_deadline(Deadline::Unbounded, "flush", async { true }).await);
        assert!(!within_deadline(Deadline::Unbounded, "flush", async { false }).await);
    }

    /// A flush that its deadline drops while the API key loads must not wedge
    /// the key factory: a later flush still gets the key and sends.
    #[tokio::test]
    async fn flush_timed_out_during_key_load_does_not_block_later_flushes() {
        let server = MockServer::start_async().await;
        let mock = server
            .mock_async(|when, then| {
                when.method(POST)
                    .path("/api/v2/logs")
                    .header("DD-API-KEY", "slow-key");
                then.status(202);
            })
            .await;
        let api_key_factory = Arc::new(ApiKeyFactory::new_from_resolver(
            Arc::new(|| {
                Box::pin(async {
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    Some("slow-key".to_string())
                })
            }),
            None,
        ));
        let config = Arc::new(Config {
            logs_config_logs_dd_url: server.base_url(),
            logs_config_use_compression: false,
            http_protocol: Some("http1".to_string()),
            ..Config::default()
        });
        let client = crate::http::get_client(&config);
        let tags_provider = Arc::new(TagProvider::new(
            Arc::clone(&config),
            crate::LAMBDA_RUNTIME_SLUG.to_string(),
            &HashMap::new(),
        ));
        let (_, pipeline) = build_trace_agent(
            &config,
            &api_key_factory,
            &tags_provider,
            InvocationProcessorHandle::noop(),
            None,
            &client,
            Arc::default(),
            None,
        );
        let (logs_service, logs_handle) = AggregatorService::default();
        tokio::spawn(logs_service.run());
        let (metrics_service, metrics_handle) =
            MetricsAggregatorService::new(EMPTY_TAGS, CONTEXTS).expect("metrics aggregator");
        tokio::spawn(metrics_service.run());
        let flushing_service = FlushingService::new(
            LogsFlusher::new(
                Arc::clone(&api_key_factory),
                logs_handle.clone(),
                Arc::clone(&config),
                client,
            ),
            pipeline.trace_flusher,
            pipeline.stats_flusher,
            pipeline.proxy_flusher,
            Arc::new(Vec::new()),
            metrics_handle,
            None,
            api_key_factory,
        );

        // A 300 ms budget ends while the 400 ms key load runs.
        let dropped = flushing_service
            .flush_blocking(Deadline::Invoke(Some(now_ms() + 800)))
            .await;
        assert!(dropped, "the first flush must run out of time");

        logs_handle
            .insert_batch(vec![r#"{"message":"after the timeout"}"#.to_string()])
            .expect("insert log");
        tokio::time::timeout(
            Duration::from_secs(5),
            flushing_service.flush_blocking(Deadline::Unbounded),
        )
        .await
        .expect("the key load never finished, so the flush waits forever");
        mock.assert_async().await;
    }
}
