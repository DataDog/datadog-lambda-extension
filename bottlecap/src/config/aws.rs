use std::env;
use tokio::time::Instant;
use tracing::error;

use crate::tags::lambda::tags::SNAP_START_VALUE;

const AWS_DEFAULT_REGION: &str = "AWS_DEFAULT_REGION";
const AWS_ACCESS_KEY_ID: &str = "AWS_ACCESS_KEY_ID";
const AWS_SECRET_ACCESS_KEY: &str = "AWS_SECRET_ACCESS_KEY";
const AWS_SESSION_TOKEN: &str = "AWS_SESSION_TOKEN";
const AWS_CONTAINER_CREDENTIALS_FULL_URI: &str = "AWS_CONTAINER_CREDENTIALS_FULL_URI";
const AWS_CONTAINER_AUTHORIZATION_TOKEN: &str = "AWS_CONTAINER_AUTHORIZATION_TOKEN";
const AWS_LAMBDA_FUNCTION_NAME: &str = "AWS_LAMBDA_FUNCTION_NAME";
pub const AWS_LAMBDA_FUNCTION_MEMORY_SIZE: &str = "AWS_LAMBDA_FUNCTION_MEMORY_SIZE";
const AWS_LAMBDA_RUNTIME_API: &str = "AWS_LAMBDA_RUNTIME_API";
const AWS_LWA_LAMBDA_RUNTIME_API_PROXY: &str = "AWS_LWA_LAMBDA_RUNTIME_API_PROXY";
const AWS_LAMBDA_EXEC_WRAPPER: &str = "AWS_LAMBDA_EXEC_WRAPPER";
const AWS_LAMBDA_INITIALIZATION_TYPE: &str = "AWS_LAMBDA_INITIALIZATION_TYPE";

pub const LAMBDA_MANAGED_INSTANCES_INIT_TYPE: &str = "lambda-managed-instances";
const MIN_RECOMMENDED_MEMORY_MB: u32 = 256;

#[allow(clippy::module_name_repetitions)]
#[derive(Debug, Clone)]
pub struct AwsConfig {
    pub region: String,
    pub aws_lwa_proxy_lambda_runtime_api: Option<String>,
    pub function_name: String,
    pub runtime_api: String,
    pub sandbox_init_time: Instant,
    pub exec_wrapper: Option<String>,
    pub initialization_type: String,
}

impl AwsConfig {
    #[must_use]
    pub fn from_env(start_time: Instant) -> Self {
        Self {
            region: env::var(AWS_DEFAULT_REGION).unwrap_or("us-east-1".to_string()),
            aws_lwa_proxy_lambda_runtime_api: env::var(AWS_LWA_LAMBDA_RUNTIME_API_PROXY).ok(),
            function_name: env::var(AWS_LAMBDA_FUNCTION_NAME).unwrap_or_default(),
            runtime_api: env::var(AWS_LAMBDA_RUNTIME_API).unwrap_or_default(),
            sandbox_init_time: start_time,
            exec_wrapper: env::var(AWS_LAMBDA_EXEC_WRAPPER).ok(),
            initialization_type: env::var(AWS_LAMBDA_INITIALIZATION_TYPE).unwrap_or_default(),
        }
    }

    #[must_use]
    pub fn is_managed_instance_mode(&self) -> bool {
        self.initialization_type
            .eq(LAMBDA_MANAGED_INSTANCES_INIT_TYPE)
    }

    #[must_use]
    pub fn is_snapstart(&self) -> bool {
        self.initialization_type.eq(SNAP_START_VALUE)
    }
}

#[allow(clippy::module_name_repetitions)]
#[derive(Debug, Clone)]
pub struct AwsCredentials {
    pub aws_access_key_id: String,
    pub aws_secret_access_key: String,
    pub aws_session_token: String,
    pub aws_container_credentials_full_uri: String,
    pub aws_container_authorization_token: String,
}

impl AwsCredentials {
    #[must_use]
    pub fn from_env() -> Self {
        Self {
            aws_access_key_id: env::var(AWS_ACCESS_KEY_ID).unwrap_or_default(),
            aws_secret_access_key: env::var(AWS_SECRET_ACCESS_KEY).unwrap_or_default(),
            aws_session_token: env::var(AWS_SESSION_TOKEN).unwrap_or_default(),
            aws_container_credentials_full_uri: env::var(AWS_CONTAINER_CREDENTIALS_FULL_URI)
                .unwrap_or_default(),
            aws_container_authorization_token: env::var(AWS_CONTAINER_AUTHORIZATION_TOKEN)
                .unwrap_or_default(),
        }
    }
}

#[must_use]
pub fn get_aws_partition_by_region(region: &str) -> String {
    match region {
        r if r.starts_with("us-gov-") => "aws-us-gov".to_string(),
        r if r.starts_with("cn-") => "aws-cn".to_string(),
        _ => "aws".to_string(),
    }
}

#[must_use]
pub fn build_lambda_function_arn(account_id: &str, region: &str, function_name: &str) -> String {
    let aws_partition = get_aws_partition_by_region(region);
    format!("arn:{aws_partition}:lambda:{region}:{account_id}:function:{function_name}")
}

/// Logs an error if `AWS_LAMBDA_FUNCTION_MEMORY_SIZE` is configured below 256 MB.
pub fn check_lambda_memory_size() {
    if let Ok(raw) = env::var(AWS_LAMBDA_FUNCTION_MEMORY_SIZE)
        && let Ok(memory_mb) = raw.parse::<u32>()
        && memory_mb < MIN_RECOMMENDED_MEMORY_MB
    {
        error!(
            "Configured Lambda function memory ({memory_mb} MB) is below the recommended minimum of {MIN_RECOMMENDED_MEMORY_MB} MB for the Datadog Lambda Extension, which may cause out-of-memory errors or timeouts. Increase the function's memory size to at least {MIN_RECOMMENDED_MEMORY_MB} MB."
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;
    use std::sync::{Arc, Mutex};
    use tracing::subscriber::with_default;
    use tracing_subscriber::fmt::Subscriber;

    struct WriterGuard(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for WriterGuard {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .expect("write lock poisoned")
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn capture_logs<F: FnOnce()>(f: F) -> String {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let buf_clone = Arc::clone(&buf);

        let subscriber = Subscriber::builder()
            .with_writer(move || -> Box<dyn std::io::Write + Send> {
                Box::new(WriterGuard(Arc::clone(&buf_clone)))
            })
            .with_max_level(tracing::Level::TRACE)
            .with_level(true)
            .with_target(false)
            .without_time()
            .event_format(crate::logger::Formatter)
            .finish();

        with_default(subscriber, f);

        let lock = buf.lock().expect("test lock poisoned");
        String::from_utf8(lock.clone()).expect("invalid UTF-8 in log output")
    }

    #[test]
    #[serial]
    fn test_check_lambda_memory_size_logs_error_below_256_mb() {
        for memory_mb in ["128", "255"] {
            figment::Jail::expect_with(|jail| {
                jail.clear_env();
                jail.set_env(AWS_LAMBDA_FUNCTION_MEMORY_SIZE, memory_mb);

                let output = capture_logs(check_lambda_memory_size);
                let parsed: serde_json::Value =
                    serde_json::from_str(output.trim()).expect("valid JSON log line");
                assert_eq!(parsed["status"], "ERROR");
                let message = parsed["message"].as_str().expect("string message");
                assert!(
                    message.contains(&format!("{memory_mb} MB")),
                    "expected configured memory in message: {message}"
                );
                assert!(
                    message.contains("256 MB"),
                    "expected recommended minimum in message: {message}"
                );
                Ok(())
            });
        }
    }

    #[test]
    #[serial]
    fn test_check_lambda_memory_size_silent_at_or_above_256_mb() {
        for memory_mb in ["256", "512"] {
            figment::Jail::expect_with(|jail| {
                jail.clear_env();
                jail.set_env(AWS_LAMBDA_FUNCTION_MEMORY_SIZE, memory_mb);

                let output = capture_logs(check_lambda_memory_size);
                assert!(
                    output.is_empty(),
                    "expected no log for {memory_mb} MB, got: {output}"
                );
                Ok(())
            });
        }
    }

    #[test]
    #[serial]
    fn test_check_lambda_memory_size_silent_when_unset() {
        figment::Jail::expect_with(|jail| {
            jail.clear_env();

            let output = capture_logs(check_lambda_memory_size);
            assert!(
                output.is_empty(),
                "expected no log when unset, got: {output}"
            );
            Ok(())
        });
    }

    #[test]
    #[serial]
    fn test_check_lambda_memory_size_silent_when_invalid() {
        for invalid in ["", "invalid", "-128", "128.5"] {
            figment::Jail::expect_with(|jail| {
                jail.clear_env();
                jail.set_env(AWS_LAMBDA_FUNCTION_MEMORY_SIZE, invalid);

                let output = capture_logs(check_lambda_memory_size);
                assert!(
                    output.is_empty(),
                    "expected no log for invalid value {invalid:?}, got: {output}"
                );
                Ok(())
            });
        }
    }
}
