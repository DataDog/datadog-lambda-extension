use tokio::time::Instant;

use super::COLD_START_DURATION;

/// Duration of each cold start step in milliseconds. The steps go in one log line as numeric
/// fields, so that Datadog can graph each step.
#[derive(Debug, Clone, Copy)]
pub struct ColdStartDurations {
    /// When the extension process started.
    pub start_time: Instant,
    pub enable_logging_ms: f64,
    pub load_aws_config_ms: f64,
    /// Install of the TLS crypto provider. It costs more in FIPS builds.
    pub prepare_client_provider_ms: f64,
    pub create_extensions_api_client_ms: f64,
    pub register_extension_ms: f64,
    pub load_config_ms: f64,
    /// Set only when the config has an additional endpoints secret ARN.
    pub resolve_additional_endpoint_secrets_ms: Option<f64>,
    /// Shared Datadog HTTP client and API key factory.
    pub create_shared_client_ms: f64,
    pub wait_for_register_ms: f64,
    pub start_dogstatsd_ms: f64,
    /// Set only when App and API Protection is enabled.
    pub create_appsec_processor_ms: Option<f64>,
    pub start_trace_agent_ms: f64,
    pub start_telemetry_listener_ms: f64,
}

impl ColdStartDurations {
    #[must_use]
    pub fn new(start_time: Instant) -> Self {
        Self {
            start_time,
            enable_logging_ms: 0.0,
            load_aws_config_ms: 0.0,
            prepare_client_provider_ms: 0.0,
            create_extensions_api_client_ms: 0.0,
            register_extension_ms: 0.0,
            load_config_ms: 0.0,
            resolve_additional_endpoint_secrets_ms: None,
            create_shared_client_ms: 0.0,
            wait_for_register_ms: 0.0,
            start_dogstatsd_ms: 0.0,
            create_appsec_processor_ms: None,
            start_trace_agent_ms: 0.0,
            start_telemetry_listener_ms: 0.0,
        }
    }

    /// Logs all durations in one line, with the time since `start_time` as the total.
    pub fn log(&self) {
        // `debug!` cannot parse dotted field names after `target:`, so this uses `event!`.
        tracing::event!(
            target: COLD_START_DURATION,
            tracing::Level::DEBUG,
            cold_start.total_ms = elapsed_ms(self.start_time),
            cold_start.enable_logging_ms = self.enable_logging_ms,
            cold_start.load_aws_config_ms = self.load_aws_config_ms,
            cold_start.prepare_client_provider_ms = self.prepare_client_provider_ms,
            cold_start.create_extensions_api_client_ms = self.create_extensions_api_client_ms,
            cold_start.register_extension_ms = self.register_extension_ms,
            cold_start.load_config_ms = self.load_config_ms,
            cold_start.resolve_additional_endpoint_secrets_ms =
                self.resolve_additional_endpoint_secrets_ms,
            cold_start.create_shared_client_ms = self.create_shared_client_ms,
            cold_start.wait_for_register_ms = self.wait_for_register_ms,
            cold_start.start_dogstatsd_ms = self.start_dogstatsd_ms,
            cold_start.create_appsec_processor_ms = self.create_appsec_processor_ms,
            cold_start.start_trace_agent_ms = self.start_trace_agent_ms,
            cold_start.start_telemetry_listener_ms = self.start_telemetry_listener_ms,
            // Tokio sizes its worker pool from this value. It is an f64 because the log
            // formatter writes only f64 fields as numbers.
            cold_start.available_parallelism = std::thread::available_parallelism()
                .ok()
                .and_then(|n| u32::try_from(n.get()).ok())
                .map(f64::from),
            "Cold start step durations"
        );
    }
}

/// Milliseconds since `start_time`, rounded to 2 decimals.
#[must_use]
pub fn elapsed_ms(start_time: Instant) -> f64 {
    (start_time.elapsed().as_secs_f64() * 100_000.0).round() / 100.0
}
