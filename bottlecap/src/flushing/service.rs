//! `FlushingService` for coordinating flush operations across multiple flusher types.

use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tracing::{debug, error};

use dogstatsd::{
    aggregator::{AggregatorHandle as MetricsAggregatorHandle, FlushResponse},
    flusher::Flusher as MetricsFlusher,
};

use crate::flushing::handles::{FlushHandles, MetricsRetryBatch};
use crate::logs::flusher::LogsFlusher;
use crate::traces::{
    proxy_flusher::Flusher as ProxyFlusher, stats_flusher::StatsFlusher,
    trace_flusher::TraceFlusher,
};

/// Time kept free before the deadline so the extension can still call `/next`.
const DEADLINE_MARGIN: Duration = Duration::from_millis(500);
/// Upper bound for one blocking flush, so an unreachable intake cannot hold
/// the Invoke phase for the flushers' full retry time.
const MAX_FLUSH_BUDGET: Duration = Duration::from_secs(5);
/// A flush with less time than this is skipped.
const MIN_FLUSH_BUDGET: Duration = Duration::from_millis(100);

/// Time a blocking flush may take when `deadline_ms` (Unix epoch ms, from the
/// Extensions API) is the event's deadline and `now_ms` is the current time.
/// Returns `None` when too little time is left to flush.
#[must_use]
fn flush_budget(deadline_ms: u64, now_ms: u64) -> Option<Duration> {
    let remaining = Duration::from_millis(deadline_ms.saturating_sub(now_ms));
    let budget = remaining
        .saturating_sub(DEADLINE_MARGIN)
        .min(MAX_FLUSH_BUDGET);
    (budget >= MIN_FLUSH_BUDGET).then_some(budget)
}

/// [`flush_budget`] for now. No deadline means no limit.
fn budget_until(deadline_ms: Option<u64>) -> Option<Duration> {
    let Some(deadline_ms) = deadline_ms else {
        return Some(Duration::MAX);
    };
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
    flush_budget(deadline_ms, now_ms)
}

/// Runs `flush` within the time left before `deadline_ms`. A skipped flush
/// leaves its data where it is and returns `false`. A flush that runs out of
/// time drops the payloads it holds and returns `true`.
async fn within_deadline(
    deadline_ms: Option<u64>,
    what: &str,
    flush: impl Future<Output = bool>,
) -> bool {
    let Some(budget) = budget_until(deadline_ms) else {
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

    // Pending flush handles
    handles: FlushHandles,
}

impl FlushingService {
    /// Creates a new `FlushingService` with the given flushers.
    #[must_use]
    pub fn new(
        logs_flusher: LogsFlusher,
        trace_flusher: Arc<TraceFlusher>,
        stats_flusher: Arc<StatsFlusher>,
        proxy_flusher: Arc<ProxyFlusher>,
        metrics_flushers: Arc<Vec<MetricsFlusher>>,
        metrics_aggr_handle: MetricsAggregatorHandle,
        dsm_processor: Option<Arc<crate::traces::data_streams::DsmProcessor>>,
    ) -> Self {
        Self {
            logs_flusher,
            trace_flusher,
            stats_flusher,
            proxy_flusher,
            metrics_flushers,
            dsm_processor,
            metrics_aggr_handle,
            handles: FlushHandles::new(),
        }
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
    /// Waits no longer than the budget before `deadline_ms`: at most 5 s, ending 500 ms before it.
    pub async fn await_handles(&mut self, deadline_ms: Option<u64>) -> bool {
        within_deadline(deadline_ms, "redrive", self.await_handles_inner()).await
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
    /// Takes no longer than the budget before `deadline_ms`: at most 5 s, ending 500 ms before it.
    pub async fn flush_blocking(&self, deadline_ms: Option<u64>) -> bool {
        within_deadline(
            deadline_ms,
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
    /// Takes no longer than the budget before `deadline_ms`: at most 5 s, ending 500 ms before it.
    pub async fn flush_blocking_final(&self, deadline_ms: Option<u64>) -> bool {
        within_deadline(
            deadline_ms,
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
    use crate::flushing::service::{
        MAX_FLUSH_BUDGET, MIN_FLUSH_BUDGET, flush_budget, within_deadline,
    };
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    const NOW: u64 = 1_700_000_000_000;

    fn now_ms() -> u64 {
        u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock after epoch")
                .as_millis(),
        )
        .expect("fits in u64")
    }

    #[test]
    fn budget_keeps_margin_before_deadline() {
        assert_eq!(
            flush_budget(NOW + 2_000, NOW),
            Some(Duration::from_millis(1_500))
        );
    }

    #[test]
    fn budget_is_capped() {
        assert_eq!(flush_budget(NOW + 900_000, NOW), Some(MAX_FLUSH_BUDGET));
    }

    #[test]
    fn budget_skips_when_deadline_is_close_or_past() {
        assert_eq!(flush_budget(NOW + 50, NOW), None);
        assert_eq!(flush_budget(NOW + 500, NOW), None);
        assert_eq!(flush_budget(NOW, NOW), None);
        assert_eq!(flush_budget(NOW - 1_000, NOW), None);
        assert_eq!(flush_budget(NOW + 600, NOW), Some(MIN_FLUSH_BUDGET));
        assert_eq!(flush_budget(NOW + 599, NOW), None);
    }

    #[tokio::test]
    async fn flush_that_never_finishes_ends_within_budget() {
        let start = Instant::now();
        let dropped = within_deadline(
            Some(now_ms() + 1_000),
            "flush",
            std::future::pending::<bool>(),
        )
        .await;
        assert!(dropped);
        assert!(start.elapsed() < Duration::from_millis(750));
    }

    #[tokio::test]
    async fn skipped_flush_is_not_polled() {
        let dropped = within_deadline(Some(now_ms() + 100), "flush", async {
            panic!("a skipped flush must not run")
        })
        .await;
        assert!(!dropped);
    }

    #[tokio::test]
    async fn no_deadline_means_no_limit() {
        assert!(within_deadline(None, "flush", async { true }).await);
        assert!(!within_deadline(None, "flush", async { false }).await);
    }
}
