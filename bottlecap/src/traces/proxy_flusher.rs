use dogstatsd::api_key::ApiKeyFactory;
use reqwest::header::HeaderValue;
use std::sync::atomic::{AtomicBool, Ordering};
use std::{error::Error, sync::Arc};
use thiserror::Error as ThisError;
use tokio::{sync::Mutex, task::JoinSet};

use tracing::{debug, error, info};

use crate::{
    FLUSH_RETRY_COUNT, config,
    tags::provider,
    traces::{
        DD_ADDITIONAL_TAGS_HEADER,
        proxy_aggregator::{Aggregator, ProxyRequest},
    },
};

#[derive(ThisError, Debug)]
#[error("{message}")]
pub struct FailedProxyRequestError {
    pub message: String,
}

pub struct Flusher {
    client: reqwest::Client,
    aggregator: Arc<Mutex<Aggregator>>,
    config: Arc<config::Config>,
    api_key_factory: Arc<ApiKeyFactory>,
    additional_tags_header: Option<HeaderValue>,
    invalid_api_key_logged: AtomicBool,
}

impl Flusher {
    pub fn new(
        api_key_factory: Arc<ApiKeyFactory>,
        aggregator: Arc<Mutex<Aggregator>>,
        tags_provider: Arc<provider::Provider>,
        config: Arc<config::Config>,
        client: reqwest::Client,
    ) -> Self {
        let additional_tags_header = HeaderValue::from_str(&format!(
            "_dd.origin:lambda;functionname:{}",
            tags_provider
                .get_canonical_resource_name()
                .unwrap_or_default()
        ))
        .inspect_err(|_| error!("PROXY_FLUSHER | The function name is not a valid header value"))
        .ok();
        Flusher {
            client,
            aggregator,
            config,
            api_key_factory,
            additional_tags_header,
            invalid_api_key_logged: AtomicBool::new(false),
        }
    }

    pub async fn flush(
        &self,
        retry_requests: Option<Vec<ProxyRequest>>,
    ) -> Option<Vec<ProxyRequest>> {
        // If there are any requests to retry, start with those
        let requests = match retry_requests {
            Some(retries) if !retries.is_empty() => {
                debug!("PROXY_FLUSHER | Retrying {} failed requests", retries.len());
                retries
            }
            _ => self.aggregator.lock().await.get_batch(),
        };

        let Some(api_key) = self.api_key_factory.get_api_key().await else {
            error!("PROXY_FLUSHER | Failed to resolve API key, skipping flush and retrying later.");
            return (!requests.is_empty()).then_some(requests);
        };
        let Ok(mut api_key_header) = HeaderValue::from_str(&api_key) else {
            if !self.invalid_api_key_logged.swap(true, Ordering::Relaxed) {
                error!(
                    "PROXY_FLUSHER | The API key is not a valid header value, dropping data and skipping flush."
                );
            }
            return None;
        };
        api_key_header.set_sensitive(true);

        // Failed requests are returned unbuilt so a retry gets the API key current at that time.
        let mut join_set = JoinSet::new();
        for request in requests {
            let request_builder = self.create_request(&request, &api_key_header);
            join_set.spawn(async move {
                match Self::send(request_builder).await {
                    Err(e) if e.is::<FailedProxyRequestError>() => Some(request),
                    _ => None,
                }
            });
        }

        let failed_requests: Vec<ProxyRequest> =
            join_set.join_all().await.into_iter().flatten().collect();
        (!failed_requests.is_empty()).then_some(failed_requests)
    }

    fn create_request(
        &self,
        request: &ProxyRequest,
        api_key: &HeaderValue,
    ) -> reqwest::RequestBuilder {
        let mut headers = request.headers.clone();

        // Remove headers that are not needed for the proxy request
        headers.remove("host");
        headers.remove("content-length");

        if let Some(additional_tags) = &self.additional_tags_header {
            headers.insert(DD_ADDITIONAL_TAGS_HEADER, additional_tags.clone());
        }
        // The API key is not cached because `DD_API_KEY_SECRET_RELOAD_INTERVAL` can change it.
        headers.insert("DD-API-KEY", api_key.clone());

        self.client
            .post(&request.target_url)
            .headers(headers)
            .timeout(std::time::Duration::from_secs(self.config.flush_timeout))
            .body(request.body.clone())
    }

    async fn send(request: reqwest::RequestBuilder) -> Result<(), Box<dyn Error + Send>> {
        debug!("PROXY_FLUSHER | Attempting to send request");
        let mut attempts = 0;

        loop {
            attempts += 1;

            let Some(cloned_request) = request.try_clone() else {
                return Err(Box::new(std::io::Error::other("can't clone proxy request")));
            };

            let time = std::time::Instant::now();
            let response = cloned_request.send().await;
            let elapsed = time.elapsed();

            match response {
                Ok(r) => {
                    let url = r.url().to_string();
                    let status = r.status();
                    let body = r.text().await;
                    if status == 202 || status == 200 {
                        debug!(
                            "PROXY_FLUSHER | Successfully sent request in {} ms to {url}",
                            elapsed.as_millis()
                        );
                        return Ok(());
                    } else if attempts >= FLUSH_RETRY_COUNT {
                        // Final attempt. Log with error level and return error.
                        let body_string = body.unwrap_or_default();
                        error!(
                            "PROXY_FLUSHER | Request failed with status {status} to {url}: {body_string} after {attempts} attempts"
                        );
                        return Err(Box::new(FailedProxyRequestError {
                            message: format!("Request failed with status {status}: {body_string}"),
                        }));
                    }
                    // Not the final attempt. Log with info level and retry.
                    info!(
                        "PROXY_FLUSHER | Request failed with status {status} to {url}: {body:?} (attempt {attempts}/{FLUSH_RETRY_COUNT})"
                    );
                }
                Err(e) => {
                    if attempts >= FLUSH_RETRY_COUNT {
                        error!(
                            "PROXY_FLUSHER | Failed to send request after {} attempts: {:?}",
                            attempts, e
                        );

                        return Err(Box::new(FailedProxyRequestError {
                            message: e.to_string(),
                        }));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    use dogstatsd::api_key::ApiKeyFactory;
    use tokio::sync::Mutex;

    use crate::config::Config;
    use crate::tags::provider::Provider;
    use crate::traces::proxy_aggregator::{Aggregator, ProxyRequest};
    use crate::traces::proxy_flusher::Flusher;

    fn flusher(api_key: &str) -> Flusher {
        let config = Arc::new(Config::default());
        let tags_provider = Arc::new(Provider::new(
            Arc::clone(&config),
            "lambda".to_string(),
            &HashMap::new(),
        ));
        Flusher::new(
            Arc::new(ApiKeyFactory::new(api_key)),
            Arc::new(Mutex::new(Aggregator::default())),
            tags_provider,
            config,
            reqwest::Client::new(),
        )
    }

    #[test]
    fn create_request_replaces_caller_api_key() {
        let mut caller_headers = reqwest::header::HeaderMap::new();
        caller_headers.insert("DD-API-KEY", "caller-key".parse().expect("header"));
        let request = flusher("unused")
            .create_request(
                &ProxyRequest {
                    headers: caller_headers,
                    body: bytes::Bytes::new(),
                    target_url: "https://intake.example.com/v1".to_string(),
                },
                &"extension-key".parse().expect("header"),
            )
            .build()
            .expect("request");
        let keys: Vec<_> = request.headers().get_all("DD-API-KEY").iter().collect();
        assert_eq!(keys, ["extension-key"]);
    }

    #[tokio::test]
    async fn flush_skips_invalid_api_key_and_logs_once() {
        let flusher = flusher("api-key\r\n");
        assert!(flusher.flush(None).await.is_none());
        assert!(flusher.invalid_api_key_logged.load(Ordering::Relaxed));
    }
}
