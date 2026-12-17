// This module contains all of the things we do a little bit differently when we compile for FIPS
// mode, and the rustls crypto provider that both builds install for outbound TLS. This is used
// in conjunction with the datadog-fips crate to ensure that when we compile the extension in
// FIPS mode, everything is built and configured correctly.

use std::env;
#[cfg(feature = "fips")]
use std::io::Error;
use std::io::Result;
use tracing::{debug, warn};

#[cfg(all(feature = "default", feature = "fips"))]
compile_error!("When building in fips mode, the default feature must be disabled");

#[must_use]
pub fn runtime_layer_would_enable_fips_mode(region: &str) -> bool {
    let is_gov_region = region.starts_with("us-gov-");

    // Note that we are defaulting to `is_gov_region` for this rather than a specific default
    // value. So if the `DD_LAMBDA_FIPS_MODE` environment is not set, we expect lambdas in govcloud
    // to be running the runtime layers in FIPS mode.
    env::var("DD_LAMBDA_FIPS_MODE")
        .map(|val| val.to_lowercase() == "true")
        .unwrap_or(is_gov_region)
}

pub fn check_fips_mode_mismatch(region: &str) {
    if runtime_layer_would_enable_fips_mode(region) {
        #[cfg(not(feature = "fips"))]
        debug!(
            "FIPS mode is disabled in this Extension layer but would be enabled in the runtime layer based on region and environment settings. Deploy the FIPS version of the Extension layer or set DD_LAMBDA_FIPS_MODE=false to ensure consistent FIPS behavior."
        );
    } else {
        #[cfg(feature = "fips")]
        debug!(
            "FIPS mode is enabled in this Extension layer but would be disabled in the runtime layer based on region and environment settings. Set DD_LAMBDA_FIPS_MODE=true or deploy the standard (non-FIPS) version of the Extension layer to ensure consistent FIPS behavior."
        );
    }
}

#[cfg(feature = "fips")]
pub fn log_fips_status(region: &str) {
    debug!("FIPS mode is enabled");
    check_fips_mode_mismatch(region);
}

#[cfg(not(feature = "fips"))]
pub fn log_fips_status(region: &str) {
    debug!("FIPS mode is disabled");
    check_fips_mode_mismatch(region);
}

/// Set to `false` or `0` to stop offering the X25519MLKEM768 post-quantum key exchange, for
/// networks that drop the larger TLS `ClientHello`. Read from the environment because the
/// provider is installed before the configuration is loaded.
const POST_QUANTUM_ENV: &str = "DD_TLS_POST_QUANTUM_ENABLED";

/// The rustls `CryptoProvider` every outbound TLS connection uses: the FIPS-validated
/// aws-lc-rs module in FIPS builds and the standard aws-lc-rs module otherwise. Both
/// offer X25519MLKEM768 first unless `DD_TLS_POST_QUANTUM_ENABLED` turns it off.
#[must_use]
pub fn client_provider() -> rustls::crypto::CryptoProvider {
    #[cfg(feature = "fips")]
    let provider = rustls::crypto::default_fips_provider();
    #[cfg(not(feature = "fips"))]
    let provider = rustls::crypto::aws_lc_rs::default_provider();
    with_post_quantum(
        provider,
        post_quantum_enabled(env::var(POST_QUANTUM_ENV).ok().as_deref()),
    )
}

/// Reads `DD_TLS_POST_QUANTUM_ENABLED`. Unset, empty or unrecognized values keep
/// post-quantum on.
fn post_quantum_enabled(value: Option<&str>) -> bool {
    let Some(value) = value else {
        return true;
    };
    match value.trim().to_ascii_lowercase().as_str() {
        "false" | "0" => false,
        "" | "true" | "1" => true,
        _ => {
            warn!("TLS | Ignoring {POST_QUANTUM_ENV}={value:?}: expected true or false");
            true
        }
    }
}

fn with_post_quantum(
    mut provider: rustls::crypto::CryptoProvider,
    post_quantum: bool,
) -> rustls::crypto::CryptoProvider {
    if !post_quantum {
        provider
            .kx_groups
            .retain(|group| group.name() != rustls::NamedGroup::X25519MLKEM768);
    }
    provider
}

/// Installs [`client_provider`] as the process default. Must run before any TLS client
/// is built: datadog-fips refuses to build a client until a FIPS provider is installed.
#[cfg(feature = "fips")]
pub fn prepare_client_provider() -> Result<()> {
    let provider = client_provider();
    debug!(
        "TLS | Installing the FIPS crypto provider, first key exchange group: {:?}",
        provider.kx_groups.first().map(|group| group.name())
    );
    provider.install_default().map_err(|e| {
        Error::new(
            std::io::ErrorKind::InvalidData,
            format!("Failed to set up fips provider: {e:?}"),
        )
    })
}

/// Installs [`client_provider`] as the process default. Must run before any TLS client
/// is built: libdatadog installs ring if nothing is installed yet, and with both ring and
/// aws-lc-rs compiled in, a rustls config built with no provider installed panics. A
/// provider that is already installed is kept, since only the post-quantum preference is
/// at stake.
#[cfg(not(feature = "fips"))]
// this is not unnecessary since the fips version can return an error
#[allow(clippy::unnecessary_wraps)]
pub fn prepare_client_provider() -> Result<()> {
    let provider = client_provider();
    debug!(
        "TLS | Installing the aws-lc-rs crypto provider, first key exchange group: {:?}",
        provider.kx_groups.first().map(|group| group.name())
    );
    if provider.install_default().is_err() {
        let installed = rustls::crypto::CryptoProvider::get_default()
            .and_then(|installed| installed.kx_groups.first().map(|group| group.name()));
        warn!(
            "TLS | Kept the crypto provider that was already installed, first key exchange group: {installed:?}"
        );
    }
    Ok(())
}

#[cfg(not(feature = "fips"))]
#[must_use]
pub fn compute_aws_api_host(service: &String, region: &String, domain: &str) -> String {
    format!("{service}.{region}.{domain}")
}

#[cfg(feature = "fips")]
#[must_use]
pub fn compute_aws_api_host(service: &String, region: &String, domain: &str) -> String {
    format!("{service}-fips.{region}.{domain}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logger::test_utils::capture_log;
    use rustls::NamedGroup;

    #[cfg(not(feature = "fips"))]
    fn kx_group_names(post_quantum: bool) -> Vec<NamedGroup> {
        with_post_quantum(rustls::crypto::aws_lc_rs::default_provider(), post_quantum)
            .kx_groups
            .iter()
            .map(|group| group.name())
            .collect()
    }

    #[cfg(feature = "fips")]
    fn kx_group_names(post_quantum: bool) -> Vec<NamedGroup> {
        with_post_quantum(rustls::crypto::default_fips_provider(), post_quantum)
            .kx_groups
            .iter()
            .map(|group| group.name())
            .collect()
    }

    #[test]
    fn provider_offers_post_quantum_key_exchange_first() {
        assert_eq!(kx_group_names(true)[0], NamedGroup::X25519MLKEM768);
    }

    #[cfg(feature = "fips")]
    #[test]
    fn fips_provider_without_post_quantum_offers_only_fips_curves() {
        assert_eq!(
            kx_group_names(false),
            vec![NamedGroup::secp384r1, NamedGroup::secp256r1]
        );
    }

    #[cfg(not(feature = "fips"))]
    #[test]
    fn standard_provider_without_post_quantum_offers_only_classical_groups() {
        assert_eq!(
            kx_group_names(false),
            vec![
                NamedGroup::secp384r1,
                NamedGroup::X25519,
                NamedGroup::secp256r1
            ]
        );
    }

    #[test]
    fn post_quantum_enabled_parses_the_env_value() {
        for (value, expected) in [
            (None, true),
            (Some("true"), true),
            (Some("1"), true),
            (Some("false"), false),
            (Some("FALSE"), false),
            (Some(" false\n"), false),
            (Some("0"), false),
            (Some("no"), true),
            (Some(""), true),
            (Some("  "), true),
        ] {
            assert_eq!(post_quantum_enabled(value), expected, "value {value:?}");
        }
    }

    #[test]
    fn post_quantum_enabled_warns_only_on_unrecognized_values() {
        for value in ["", "  ", "true", "false"] {
            let output = capture_log(|| {
                post_quantum_enabled(Some(value));
            });
            assert!(output.is_empty(), "value {value:?} logged: {output}");
        }

        let output = capture_log(|| {
            post_quantum_enabled(Some("no"));
        });
        assert!(
            output.contains("Ignoring DD_TLS_POST_QUANTUM_ENABLED"),
            "expected a warning, got: {output}"
        );
    }
}
