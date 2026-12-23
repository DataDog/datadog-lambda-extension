use tokio::sync::{mpsc, oneshot};
use tracing::{debug, error, warn};

use crate::logs::{aggregator::Aggregator, constants};

#[derive(Debug)]
pub enum AggregatorCommand {
    InsertBatch(Vec<String>),
    /// Counts logs the processor truncated, reported once at the next flush.
    CountTruncated(usize),
    GetBatches(oneshot::Sender<Vec<Vec<u8>>>),
    Shutdown,
}

#[derive(Clone, Debug)]
pub struct AggregatorHandle {
    tx: mpsc::UnboundedSender<AggregatorCommand>,
}

impl AggregatorHandle {
    pub fn insert_batch(
        &self,
        logs: Vec<String>,
    ) -> Result<(), mpsc::error::SendError<AggregatorCommand>> {
        self.tx.send(AggregatorCommand::InsertBatch(logs))
    }

    pub fn count_truncated(
        &self,
        count: usize,
    ) -> Result<(), mpsc::error::SendError<AggregatorCommand>> {
        self.tx.send(AggregatorCommand::CountTruncated(count))
    }

    pub async fn get_batches(&self) -> Result<Vec<Vec<u8>>, String> {
        let (response_tx, response_rx) = oneshot::channel();
        self.tx
            .send(AggregatorCommand::GetBatches(response_tx))
            .map_err(|e| format!("Failed to send flush command: {e}"))?;

        response_rx
            .await
            .map_err(|e| format!("Failed to receive flush response: {e}"))
    }

    pub fn shutdown(&self) -> Result<(), mpsc::error::SendError<AggregatorCommand>> {
        self.tx.send(AggregatorCommand::Shutdown)
    }
}

pub struct AggregatorService {
    aggregator: Aggregator,
    truncated: usize,
    rx: mpsc::UnboundedReceiver<AggregatorCommand>,
}

impl AggregatorService {
    #[must_use]
    #[allow(clippy::should_implement_trait)]
    pub fn default() -> (Self, AggregatorHandle) {
        Self::new(
            constants::MAX_BATCH_ENTRIES_SIZE,
            constants::MAX_CONTENT_SIZE_BYTES,
        )
    }

    #[must_use]
    pub fn new(
        max_batch_entries_size: usize,
        max_content_size_bytes: usize,
    ) -> (Self, AggregatorHandle) {
        let (tx, rx) = mpsc::unbounded_channel();
        let aggregator = Aggregator::new(max_batch_entries_size, max_content_size_bytes);

        let service = Self {
            aggregator,
            truncated: 0,
            rx,
        };
        let handle = AggregatorHandle { tx };

        (service, handle)
    }

    pub async fn run(mut self) {
        debug!("Logs aggregator service started");

        while let Some(command) = self.rx.recv().await {
            if !self.handle_command(command) {
                debug!("Logs aggregator service shutting down");
                break;
            }
        }
    }

    /// Applies one command. Returns `false` on `Shutdown`.
    fn handle_command(&mut self, command: AggregatorCommand) -> bool {
        match command {
            AggregatorCommand::InsertBatch(logs) => {
                self.aggregator.add_batch(logs);
            }
            AggregatorCommand::CountTruncated(count) => {
                self.truncated += count;
            }
            AggregatorCommand::GetBatches(response_tx) => {
                let mut batches = Vec::new();
                let mut current_batch = self.aggregator.get_batch();
                while !current_batch.is_empty() {
                    batches.push(current_batch);
                    current_batch = self.aggregator.get_batch();
                }
                self.report_oversized();
                if response_tx.send(batches).is_err() {
                    error!("Failed to send logs flush response - receiver dropped");
                }
            }
            AggregatorCommand::Shutdown => return false,
        }
        true
    }

    /// Logs one summary line for the logs truncated or dropped since the last flush, and
    /// resets both counts. Counted instead of logged per item: the extension ingests its own
    /// logs. Returns `(truncated, dropped)`.
    fn report_oversized(&mut self) -> (usize, usize) {
        let truncated = std::mem::take(&mut self.truncated);
        let dropped = self.aggregator.take_dropped();
        if truncated > 0 || dropped > 0 {
            warn!(
                "LOGS | Since the last flush: truncated {truncated} logs to {} bytes, dropped {dropped} logs too large for any payload. The counts can include the same log.",
                constants::MAX_LOG_SIZE_BYTES
            );
        }
        (truncated, dropped)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::logs::lambda::{IntakeLog, Lambda, Message};

    #[tokio::test]
    async fn test_aggregator_service_insert_and_flush() {
        let (service, handle) = AggregatorService::default();

        let service_handle = tokio::spawn(async move {
            service.run().await;
        });

        let log = IntakeLog {
            message: Message {
                message: "test".to_string(),
                lambda: Lambda {
                    arn: "arn".to_string(),
                    request_id: Some("request_id".to_string()),
                    ..Lambda::default()
                },
                timestamp: 0,
                status: "status".to_string(),
            },
            hostname: "hostname".to_string(),
            service: "service".to_string(),
            tags: "tags".to_string(),
            source: "source".to_string(),
        };
        let serialized_log = serde_json::to_string(&log).unwrap();

        handle.insert_batch(vec![serialized_log.clone()]).unwrap();

        let batches = handle.get_batches().await.unwrap();
        assert_eq!(batches.len(), 1);
        let serialized_batch = format!("[{serialized_log}]");
        assert_eq!(batches[0], serialized_batch.as_bytes());

        handle
            .shutdown()
            .expect("Failed to shutdown aggregator service");
        service_handle
            .await
            .expect("Aggregator service task failed");
    }

    /// Fails before the fix: the 6 MiB log stayed at the head of the queue and every flush was empty.
    #[tokio::test]
    async fn test_log_too_large_for_any_payload_does_not_block_later_logs() {
        let (service, handle) = AggregatorService::default();
        tokio::spawn(async move { service.run().await });

        handle
            .insert_batch(vec![
                format!("\"{}\"", "a".repeat(6 * 1_024 * 1_024)),
                "\"after\"".to_string(),
            ])
            .unwrap();
        handle.count_truncated(1).unwrap();

        let batches = handle.get_batches().await.unwrap();
        assert_eq!(batches, vec![br#"["after"]"#.to_vec()]);
        assert!(handle.get_batches().await.unwrap().is_empty());
        handle.shutdown().unwrap();
    }

    #[test]
    fn test_report_oversized_counts_and_resets() {
        let (mut service, handle) = AggregatorService::new(10, 64);
        handle.count_truncated(2).unwrap();
        handle.count_truncated(1).unwrap();
        handle
            .insert_batch(vec![format!("\"{}\"", "a".repeat(100))])
            .unwrap();
        while let Ok(command) = service.rx.try_recv() {
            assert!(service.handle_command(command));
        }
        assert!(service.aggregator.get_batch().is_empty());

        assert_eq!(service.report_oversized(), (3, 1));
        assert_eq!(service.report_oversized(), (0, 0));
    }
}
