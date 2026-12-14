use std::{env, sync::Arc};

use crate::config::{Config, aws::AwsConfig};

pub mod interceptor;
pub mod tee_body;

/// Whether the runtime sends its Runtime API calls to the proxy: Lambda Web
/// Adapter is pointed at it, or `/opt/datadog_wrapper` reroutes
/// `AWS_LAMBDA_RUNTIME_API` to it, which it does when
/// `DD_EXPERIMENTAL_ENABLE_PROXY` or `DD_SERVERLESS_APPSEC_ENABLED` is on (see
/// `scripts/datadog_wrapper`).
///
/// Reads only the environment, so the extension can bind the proxy port before
/// it registers, ahead of the runtime's first `/next`.
#[must_use]
pub fn runtime_uses_proxy(aws_config: &AwsConfig) -> bool {
    aws_config.aws_lwa_proxy_lambda_runtime_api.is_some()
        || (aws_config
            .exec_wrapper
            .as_ref()
            .is_some_and(|s| s.eq("/opt/datadog_wrapper"))
            && wrapper_reroutes_runtime_api(
                env::var("DD_EXPERIMENTAL_ENABLE_PROXY").ok().as_deref(),
                env::var("DD_SERVERLESS_APPSEC_ENABLED").ok().as_deref(),
            ))
}

/// The condition `scripts/datadog_wrapper` uses to reroute the Runtime API.
fn wrapper_reroutes_runtime_api(experimental_proxy: Option<&str>, appsec: Option<&str>) -> bool {
    experimental_proxy == Some("true")
        || appsec.is_some_and(|v| matches!(v.to_lowercase().as_str(), "1" | "t" | "true"))
}

/// Returns true if the proxy should be started.
///
/// The proxy should be started if:
/// - The LWA proxy is set, or
/// - ASM is enabled and the `AWS_LAMBDA_EXEC_WRAPPER` environment variable is set to `/opt/datadog_wrapper`
#[must_use]
#[allow(clippy::module_name_repetitions)]
pub fn should_start_proxy(config: &Arc<Config>, aws_config: Arc<AwsConfig>) -> bool {
    let lwa_proxy_set = aws_config.aws_lwa_proxy_lambda_runtime_api.is_some();
    let datadog_wrapper_set = aws_config
        .exec_wrapper
        .as_ref()
        .is_some_and(|s| s.eq("/opt/datadog_wrapper"));

    // We are not setting this as a config option because we will only allow it as an experimental feature.
    // It is mainly expected to be used in a development environment.
    let experimental_proxy_enabled =
        env::var("DD_EXPERIMENTAL_ENABLE_PROXY").is_ok_and(|v| v.to_lowercase().eq("true"));

    lwa_proxy_set
        || (datadog_wrapper_set
            && (config.ext.serverless_appsec_enabled
                || config.ext.dsm_consume_enabled
                || experimental_proxy_enabled))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_wrapper_reroutes_runtime_api_like_the_script() {
        assert!(wrapper_reroutes_runtime_api(Some("true"), None));
        assert!(!wrapper_reroutes_runtime_api(Some("TRUE"), None));
        for appsec in ["1", "t", "true", "TRUE"] {
            assert!(wrapper_reroutes_runtime_api(None, Some(appsec)), "{appsec}");
        }
        for appsec in ["0", "false", "yes", ""] {
            assert!(
                !wrapper_reroutes_runtime_api(None, Some(appsec)),
                "{appsec}"
            );
        }
        assert!(!wrapper_reroutes_runtime_api(None, None));
    }
    use tokio::time::Instant;

    #[test]
    fn test_should_start_proxy_everything_set() {
        let config = Arc::new(Config {
            // Appsec is enabled, so we should start the proxy
            ext: crate::config::LambdaConfig {
                serverless_appsec_enabled: true,
                ..Default::default()
            },
            ..Default::default()
        });
        let aws_config = Arc::new(AwsConfig {
            region: "us-east-1".to_string(),
            aws_lwa_proxy_lambda_runtime_api: Some("127.0.0.1:12345".to_string()),
            function_name: String::new(),
            runtime_api: String::new(),
            sandbox_init_time: Instant::now(),
            exec_wrapper: Some("/opt/datadog_wrapper".to_string()),
            initialization_type: "on-demand".into(),
        });
        assert!(should_start_proxy(&config, aws_config));
    }
    #[test]
    fn test_should_start_proxy_lwa_proxy_set() {
        let config = Arc::new(Config::default());
        let aws_config = Arc::new(AwsConfig {
            region: "us-east-1".to_string(),
            // LWA proxy is set, so we should start the proxy
            aws_lwa_proxy_lambda_runtime_api: Some("127.0.0.1:12345".to_string()),
            function_name: String::new(),
            runtime_api: String::new(),
            sandbox_init_time: Instant::now(),
            exec_wrapper: None,
            initialization_type: "on-demand".into(),
        });
        assert!(should_start_proxy(&config, aws_config));
    }

    #[test]
    fn test_should_start_proxy_appsec_enabled_and_datadog_wrapper_set() {
        let config = Arc::new(Config {
            // Appsec is enabled, so we should start the proxy
            ext: crate::config::LambdaConfig {
                serverless_appsec_enabled: true,
                ..Default::default()
            },
            ..Default::default()
        });
        let aws_config = Arc::new(AwsConfig {
            region: "us-east-1".to_string(),
            aws_lwa_proxy_lambda_runtime_api: None,
            function_name: String::new(),
            runtime_api: String::new(),
            sandbox_init_time: Instant::now(),
            exec_wrapper: Some("/opt/datadog_wrapper".to_string()),
            initialization_type: "on-demand".into(),
        });
        assert!(should_start_proxy(&config, aws_config));
    }

    #[test]
    fn test_should_start_proxy_appsec_disabled_and_datadog_wrapper_set() {
        let config = Arc::new(Config {
            // Appsec is disabled, so we should not start the proxy
            ext: crate::config::LambdaConfig {
                serverless_appsec_enabled: false,
                ..Default::default()
            },
            ..Default::default()
        });
        let aws_config = Arc::new(AwsConfig {
            region: "us-east-1".to_string(),
            aws_lwa_proxy_lambda_runtime_api: None,
            function_name: String::new(),
            runtime_api: String::new(),
            sandbox_init_time: Instant::now(),
            exec_wrapper: Some("/opt/datadog_wrapper".to_string()),
            initialization_type: "on-demand".into(),
        });
        assert!(!should_start_proxy(&config, aws_config));
    }

    #[test]
    fn test_should_start_proxy_dsm_enabled_and_datadog_wrapper_set() {
        // DSM enabled with the datadog wrapper must start the proxy so the
        // interceptor's DsmOnly path can run, even when AppSec is disabled.
        let config = Arc::new(Config {
            ext: crate::config::LambdaConfig {
                serverless_appsec_enabled: false,
                dsm_consume_enabled: true,
                ..Default::default()
            },
            ..Default::default()
        });
        let aws_config = Arc::new(AwsConfig {
            region: "us-east-1".to_string(),
            aws_lwa_proxy_lambda_runtime_api: None,
            function_name: String::new(),
            runtime_api: String::new(),
            sandbox_init_time: Instant::now(),
            exec_wrapper: Some("/opt/datadog_wrapper".to_string()),
            initialization_type: "on-demand".into(),
        });
        assert!(should_start_proxy(&config, aws_config));
    }

    #[test]
    fn test_should_start_proxy_dsm_enabled_datadog_wrapper_not_set() {
        // DSM enabled without LWA or the datadog wrapper must not start the proxy:
        // the runtime API is not intercepted, so there is nothing to extract from.
        let config = Arc::new(Config {
            ext: crate::config::LambdaConfig {
                serverless_appsec_enabled: false,
                dsm_consume_enabled: true,
                ..Default::default()
            },
            ..Default::default()
        });
        let aws_config = Arc::new(AwsConfig {
            region: "us-east-1".to_string(),
            aws_lwa_proxy_lambda_runtime_api: None,
            function_name: String::new(),
            runtime_api: String::new(),
            sandbox_init_time: Instant::now(),
            exec_wrapper: Some("/opt/not_datadog".to_string()),
            initialization_type: "on-demand".into(),
        });
        assert!(!should_start_proxy(&config, aws_config));
    }

    #[test]
    fn test_should_start_proxy_appsec_enabled_datadog_wrapper_not_set() {
        let config = Arc::new(Config {
            // Appsec is enabled, so we should not start the proxy
            ext: crate::config::LambdaConfig {
                serverless_appsec_enabled: true,
                ..Default::default()
            },
            ..Default::default()
        });
        let aws_config = Arc::new(AwsConfig {
            region: "us-east-1".to_string(),
            aws_lwa_proxy_lambda_runtime_api: None,
            function_name: String::new(),
            runtime_api: String::new(),
            sandbox_init_time: Instant::now(),
            // Datadog wrapper is not set, so we should not start the proxy
            exec_wrapper: Some("/opt/not_datadog".to_string()),
            initialization_type: "on-demand".into(),
        });
        assert!(!should_start_proxy(&config, aws_config));
    }
}
