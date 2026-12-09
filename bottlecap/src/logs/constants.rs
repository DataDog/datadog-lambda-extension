/// Maximum content size per payload uncompressed in bytes,
/// that the Datadog Logs API accepts.
pub const MAX_CONTENT_SIZE_BYTES: usize = 5 * 1_024 * 1_024;

/// Maximum JSON-escaped size in bytes of a log message, marker included. Longer messages are
/// truncated. The Datadog Agent default: the intake cuts a log over 1 MB, so this leaves room
/// for the rest of the entry.
pub const MAX_LOG_SIZE_BYTES: usize = 900_000;

/// Marker that ends a truncated message, the same one the Datadog Agent uses.
pub const TRUNCATED_FLAG: &str = "...TRUNCATED...";

/// Maximum logs array size accepted.
pub const MAX_BATCH_ENTRIES_SIZE: usize = 1000;
