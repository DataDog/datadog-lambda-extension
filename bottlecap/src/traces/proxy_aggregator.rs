use bytes::Bytes;
use reqwest::header::HeaderMap;

/// Most body bytes the queue holds between flushes. Room for two batches at the
/// EVP proxy's 10 MiB body limit.
pub const MAX_QUEUED_BYTES: usize = 20 * 1024 * 1024;

pub struct ProxyRequest {
    pub headers: HeaderMap,
    pub body: Bytes,
    pub target_url: String,
}

/// The request was not queued because it would exceed [`MAX_QUEUED_BYTES`].
#[derive(Debug, Clone, Copy)]
pub struct QueueFull;

impl std::fmt::Display for QueueFull {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "proxy queue is full ({MAX_QUEUED_BYTES} bytes)")
    }
}

/// Takes in individual proxy requests and aggregates them into batches to be flushed to Datadog.
pub struct Aggregator {
    queue: Vec<ProxyRequest>,
    queued_bytes: usize,
    max_bytes: usize,
}

impl Default for Aggregator {
    fn default() -> Self {
        Aggregator {
            queue: Vec::with_capacity(128), // arbitrary capacity for request queue
            queued_bytes: 0,
            max_bytes: MAX_QUEUED_BYTES,
        }
    }
}

impl Aggregator {
    #[cfg(test)]
    #[must_use]
    pub fn with_max_bytes(max_bytes: usize) -> Self {
        Aggregator {
            max_bytes,
            ..Aggregator::default()
        }
    }

    /// Takes in an individual proxy request, unless its body would push the queue
    /// past the byte cap.
    pub fn add(&mut self, request: ProxyRequest) -> Result<(), QueueFull> {
        let size = request.body.len();
        if self.queued_bytes + size > self.max_bytes {
            return Err(QueueFull);
        }
        self.queued_bytes += size;
        self.queue.push(request);
        Ok(())
    }

    /// Returns a batch of proxy requests.
    pub fn get_batch(&mut self) -> Vec<ProxyRequest> {
        self.queued_bytes = 0;
        std::mem::take(&mut self.queue)
    }

    /// Flush the queue.
    pub fn clear(&mut self) {
        self.queued_bytes = 0;
        self.queue.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(size: usize) -> ProxyRequest {
        ProxyRequest {
            headers: HeaderMap::new(),
            body: Bytes::from(vec![0; size]),
            target_url: "https://example.com".to_string(),
        }
    }

    #[test]
    fn rejects_requests_past_the_cap() {
        let mut aggregator = Aggregator::with_max_bytes(10);
        assert!(aggregator.add(request(6)).is_ok());
        assert!(aggregator.add(request(4)).is_ok());
        assert!(aggregator.add(request(1)).is_err());
        assert_eq!(aggregator.get_batch().len(), 2);
    }

    #[test]
    fn draining_the_queue_frees_room() {
        let mut aggregator = Aggregator::with_max_bytes(10);
        assert!(aggregator.add(request(10)).is_ok());
        assert!(aggregator.add(request(1)).is_err());

        aggregator.get_batch();
        assert!(aggregator.add(request(10)).is_ok());

        aggregator.clear();
        assert!(aggregator.add(request(10)).is_ok());
    }
}
