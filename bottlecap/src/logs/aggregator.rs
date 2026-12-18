use std::collections::VecDeque;

use crate::logs::constants;

/// Takes in log payloads and aggregates them into larger batches to be flushed to Datadog.
#[derive(Debug, Clone)]
pub struct Aggregator {
    messages: VecDeque<String>,
    max_batch_entries_size: usize,
    max_content_size_bytes: usize,
    buffer: Vec<u8>,
    // Logs dropped because they cannot fit in any payload
    dropped: usize,
}

impl Default for Aggregator {
    fn default() -> Self {
        Self::new(
            constants::MAX_BATCH_ENTRIES_SIZE,
            constants::MAX_CONTENT_SIZE_BYTES,
        )
    }
}

impl Aggregator {
    #[allow(clippy::must_use_candidate)]
    pub fn new(max_batch_entries_size: usize, max_content_size_bytes: usize) -> Self {
        Aggregator {
            messages: VecDeque::new(),
            max_batch_entries_size,
            max_content_size_bytes,
            buffer: Vec::with_capacity(max_content_size_bytes),
            dropped: 0,
        }
    }

    /// Takes in a batch of log payloads.
    pub fn add_batch(&mut self, logs: Vec<String>) {
        for log in logs {
            self.messages.push_back(log);
        }
    }

    /// Returns and resets the number of logs dropped for being too large for any payload.
    pub fn take_dropped(&mut self) -> usize {
        std::mem::take(&mut self.dropped)
    }

    /// Returns a batch of log payloads, subject to the max content size.
    pub fn get_batch(&mut self) -> Vec<u8> {
        self.buffer.extend(b"[");

        let mut entries = 0;
        while entries < self.max_batch_entries_size {
            let Some(log) = self.messages.pop_front() else {
                break;
            };
            // A log that does not fit even alone between the brackets would block the queue.
            if log.len() + 2 > self.max_content_size_bytes {
                self.dropped += 1;
                continue;
            }
            // The trailing comma becomes the closing bracket.
            if self.buffer.len() + log.len() + 1 > self.max_content_size_bytes {
                self.messages.push_front(log);
                break;
            }
            self.buffer.extend(log.as_bytes());
            self.buffer.extend(b",");
            entries += 1;
        }
        // Make sure we added at least one element
        if self.buffer.len() > 1 {
            // Remove the last comma and close bracket
            self.buffer.pop();
            self.buffer.extend(b"]");
        } else {
            // No elements, remove opening bracket
            self.buffer.pop();
        }

        std::mem::take(&mut self.buffer)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    use crate::logs::lambda::{IntakeLog, Lambda, Message};

    #[test]
    fn test_add_batch() {
        let mut aggregator = Aggregator::default();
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
        aggregator.add_batch(vec![serialized_log.clone()]);
        assert_eq!(aggregator.messages.len(), 1);
        assert_eq!(aggregator.messages[0], serialized_log);
    }

    #[test]
    fn test_get_batch() {
        let mut aggregator = Aggregator::default();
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
        aggregator.add_batch(vec![serialized_log.clone()]);
        assert_eq!(aggregator.messages.len(), 1);
        let batch = aggregator.get_batch();
        let serialized_batch = format!("[{}]", serde_json::to_string(&log).unwrap());
        assert_eq!(batch, serialized_batch.as_bytes());
    }

    #[test]
    fn test_get_batch_full_entries() {
        let mut aggregator = Aggregator::new(2, 1_024);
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
        // Add 3 logs
        let serialized_log = serde_json::to_string(&log).unwrap();
        aggregator.add_batch(vec![
            serialized_log.clone(),
            serialized_log.clone(),
            serialized_log.clone(),
        ]);

        // The batch should only contain the first 2 logs
        let first_batch = aggregator.get_batch();
        let serialized_log = serde_json::to_string(&log).unwrap();
        let serialized_batch = format!("[{serialized_log},{serialized_log}]");
        assert_eq!(first_batch, serialized_batch.as_bytes());
        assert_eq!(aggregator.messages.len(), 1);

        // The second batch should only contain the last log
        let second_batch = aggregator.get_batch();
        let serialized_batch = format!("[{serialized_log}]");
        assert_eq!(second_batch, serialized_batch.as_bytes());
        assert_eq!(aggregator.messages.len(), 0);
    }

    #[test]
    fn test_get_batch_full_payload() {
        let mut aggregator = Aggregator::new(10, 16);
        // 7 + 7 + 2 brackets + 1 comma = 17 bytes: the second log waits for the next batch.
        aggregator.add_batch(vec!["\"first\"".to_string(), "\"after\"".to_string()]);

        assert_eq!(aggregator.get_batch(), br#"["first"]"#.to_vec());
        assert_eq!(aggregator.get_batch(), br#"["after"]"#.to_vec());
        assert!(aggregator.get_batch().is_empty());
    }

    #[test]
    fn test_get_batch_drops_log_too_large_for_any_payload() {
        let mut aggregator = Aggregator::new(10, 64);
        aggregator.add_batch(vec![
            format!("\"{}\"", "a".repeat(100)),
            "\"after\"".to_string(),
        ]);

        // The oversized log does not block the queue, and the next log is still sent.
        assert_eq!(aggregator.get_batch(), br#"["after"]"#.to_vec());
        assert!(aggregator.messages.is_empty());
        assert_eq!(aggregator.take_dropped(), 1);
        assert_eq!(aggregator.take_dropped(), 0);
    }

    #[test]
    fn test_get_batch_payload_size_boundary() {
        let mut aggregator = Aggregator::new(10, 64);
        // 62 bytes + 2 brackets = 64: it fits exactly.
        let largest = format!("\"{}\"", "a".repeat(60));
        aggregator.add_batch(vec![largest.clone()]);
        assert_eq!(aggregator.get_batch(), format!("[{largest}]").into_bytes());

        // One byte more can never fit.
        aggregator.add_batch(vec![format!("\"{}\"", "a".repeat(61))]);
        assert!(aggregator.get_batch().is_empty());
        assert_eq!(aggregator.take_dropped(), 1);
    }
}
