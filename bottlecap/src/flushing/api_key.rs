//! Cancel-safe API key reads for the flushers.

use std::sync::Arc;

use dogstatsd::api_key::ApiKeyFactory;
use tracing::error;

/// Reads the API key in its own task.
///
/// `ApiKeyFactory::get_api_key` clears its loading flag only after a load
/// completes. A read dropped during a load, for example by a flush deadline,
/// would leave the flag set: the first load would never finish for other
/// readers, and later reloads would never start. Waiting on the task is
/// cancel-safe, and the task finishes the load.
pub async fn get_api_key(factory: &Arc<ApiKeyFactory>) -> Option<String> {
    let factory = Arc::clone(factory);
    tokio::spawn(async move { factory.get_api_key().await })
        .await
        .unwrap_or_else(|e| {
            error!("API key read failed: {e}");
            None
        })
}
