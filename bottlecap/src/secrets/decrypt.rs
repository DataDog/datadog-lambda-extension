use crate::config::{
    Config,
    aws::{AwsConfig, AwsCredentials},
};
use crate::fips::compute_aws_api_host;
use base64::prelude::*;
use chrono::{DateTime, Utc};
use datadog_fips::reqwest_adapter::create_reqwest_client_builder;
use dogstatsd::api_key::ApiKeyResolveError;
use hmac::{Hmac, Mac};
use reqwest::header::{HeaderMap, HeaderValue};
use reqwest::{Client, StatusCode};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::io::Error;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;
use tracing::{debug, error};

use crate::secrets::delegated_auth;

pub async fn resolve_secrets(
    config: Arc<Config>,
    aws_config: Arc<AwsConfig>,
    shared_client: Client,
) -> Result<String, ApiKeyResolveError> {
    let api_key_candidate = if !config.ext.api_key_secret_arn.is_empty()
        || !config.ext.kms_api_key.is_empty()
        || !config.ext.api_key_ssm_arn.is_empty()
        || !config.dd_org_uuid.is_empty()
    {
        let before_decrypt = Instant::now();

        // The delegated-auth path (dd_org_uuid) talks to a Datadog endpoint and so uses
        // `shared_client` below, which does honor the proxy and tls_cert_file settings.
        let client =
            build_direct_aws_client(config.ext.aws_secrets_connect_timeout).ok_or_else(|| {
                ApiKeyResolveError::Transient("could not build the AWS client".to_string())
            })?;

        let aws_credentials = get_aws_credentials(&client).await.ok_or_else(|| {
            ApiKeyResolveError::Transient("could not get AWS credentials".to_string())
        })?;

        let decrypted_key = if !config.dd_org_uuid.is_empty() {
            delegated_auth::get_delegated_api_key(
                &config,
                &aws_config,
                &shared_client,
                &aws_credentials,
            )
            .await
        } else if !config.ext.kms_api_key.is_empty() {
            decrypt_aws_kms(
                &client,
                config.ext.kms_api_key.clone(),
                aws_config,
                &aws_credentials,
            )
            .await
        } else if !config.ext.api_key_secret_arn.is_empty() {
            decrypt_aws_sm(
                &client,
                config.ext.api_key_secret_arn.clone(),
                aws_config,
                &aws_credentials,
            )
            .await
        } else {
            decrypt_aws_ssm(
                &client,
                config.ext.api_key_ssm_arn.clone(),
                aws_config,
                &aws_credentials,
            )
            .await
        };

        debug!("Decrypt took {} ms", before_decrypt.elapsed().as_millis());

        match decrypted_key {
            Ok(key) => Some(key),
            Err(err) => {
                error!("Error decrypting key: {}", err);
                return Err(classify_decrypt_error(err.as_ref()));
            }
        }
    } else {
        Some(config.api_key.clone())
    };

    clean_api_key(api_key_candidate)
        .ok_or_else(|| ApiKeyResolveError::Permanent("the API key is empty".to_string()))
}

/// AWS error types that will not go away until someone changes the secret, the KMS key or the
/// function's permissions. Every other failure, including throttling, 5xx and network errors, is
/// treated as transient.
const PERMANENT_AWS_ERROR_TYPES: &[&str] = &[
    // Any service: the function's role is not allowed to read the secret or use the key.
    "AccessDeniedException",
    // Secrets Manager: the secret does not exist, is scheduled for deletion, or cannot be
    // decrypted with its KMS key.
    "ResourceNotFoundException",
    "InvalidRequestException",
    "DecryptionFailure",
    // KMS: the key does not exist, is disabled or pending deletion, or does not match the
    // ciphertext.
    "NotFoundException",
    "DisabledException",
    "KMSInvalidStateException",
    "InvalidCiphertextException",
    "IncorrectKeyException",
    // SSM: the parameter does not exist.
    "ParameterNotFound",
];

fn classify_decrypt_error(
    err: &(dyn std::error::Error + Send + Sync + 'static),
) -> ApiKeyResolveError {
    match err.downcast_ref::<AwsApiError>() {
        Some(aws_err) if PERMANENT_AWS_ERROR_TYPES.contains(&aws_err.error_type.as_str()) => {
            ApiKeyResolveError::Permanent(aws_err.to_string())
        }
        Some(aws_err) => ApiKeyResolveError::Transient(aws_err.to_string()),
        // Only AWS error responses are known to hold nothing secret, so other errors get a fixed
        // message.
        None => ApiKeyResolveError::Transient(
            "the request to AWS failed or its response could not be read".to_string(),
        ),
    }
}

/// A non-2xx response from an AWS API. Holds only the status and AWS's error type, never the
/// response body, so it is safe to log.
#[derive(Debug)]
struct AwsApiError {
    status: StatusCode,
    error_type: String,
}

impl std::fmt::Display for AwsApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "AWS returned {} ({})", self.error_type, self.status)
    }
}

impl std::error::Error for AwsApiError {}

/// Reads the AWS error type from a JSON error body. AWS sends either `ResourceNotFoundException`
/// or a namespaced form such as `com.amazonaws.kms#NotFoundException`, optionally followed by a
/// `:` and a URL.
fn aws_error_type(body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v["__type"].as_str().map(str::to_string))
        .map_or_else(
            || "an unknown error".to_string(),
            |t| {
                let t = t.split(':').next().unwrap_or_default();
                t.rsplit('#').next().unwrap_or_default().to_string()
            },
        )
}

/// Dedicated client for *direct* AWS control-plane calls (KMS / Secrets Manager / SSM / STS, and
/// the `SnapStart` container-credentials endpoint). It intentionally uses the default root set
/// (compiled-in webpki roots on non-FIPS builds; see bottlecap/Cargo.toml) with no proxy and no
/// `tls_cert_file`: AWS endpoints present certificates that chain to public AWS CAs, and
/// `DD_PROXY_HTTPS` / `tls_cert_file` are for *Datadog* egress, not AWS API traffic (which goes
/// direct, or through VPC endpoints that also present public certs). `skip_ssl_validation` is
/// deliberately not applied here either — we do not disable certificate validation on the calls
/// that fetch credentials and secrets.
///
/// `connect_timeout` bounds DNS, TCP connect and the TLS handshake, not the response, so a slow
/// but healthy AWS call still completes. Without it, a stalled handshake holds API-key
/// resolution, and every flush waiting on it: about 30 s when a firewall drops the post-quantum
/// `ClientHello` (reqwest's Linux `tcp_user_timeout`), and with no limit when the peer
/// acknowledges but never answers. `None` (`DD_AWS_SECRETS_CONNECT_TIMEOUT` of 0 or less) leaves
/// reqwest's defaults (no connect timeout).
fn build_direct_aws_client(connect_timeout: Option<Duration>) -> Option<Client> {
    let mut builder = match create_reqwest_client_builder() {
        Ok(builder) => builder,
        Err(err) => {
            error!("Error creating reqwest client builder: {}", err);
            return None;
        }
    };

    if let Some(connect_timeout) = connect_timeout {
        builder = builder.connect_timeout(connect_timeout);
    }
    match builder.build() {
        Ok(client) => Some(client),
        Err(err) => {
            error!("Error creating reqwest client: {}", err);
            None
        }
    }
}

/// Bounds the `SnapStart` credentials fetch and each individual secret fetch in
/// `resolve_additional_endpoints_secrets`, so that an unreachable endpoint (e.g. no VPC route to
/// Secrets Manager, or to the `SnapStart` container-credentials endpoint) falls back to the
/// plaintext config as documented instead of hanging extension init.
const ADDITIONAL_ENDPOINTS_SECRET_FETCH_TIMEOUT: Duration = Duration::from_secs(5);

/// Whether `config` sets any `DD_*_ADDITIONAL_ENDPOINTS_SECRET_ARN`, so that
/// [`resolve_additional_endpoints_secrets`] has secrets to fetch.
#[must_use]
pub fn has_additional_endpoints_secrets(config: &Config) -> bool {
    !(config.additional_endpoints_secret_arn.is_empty()
        && config.apm_additional_endpoints_secret_arn.is_empty()
        && config
            .logs_config_additional_endpoints_secret_arn
            .is_empty())
}

/// Resolves the `DD_*_ADDITIONAL_ENDPOINTS_SECRET_ARN` dual-shipping secrets into `config`.
///
/// Each secret holds the whole additional-endpoints JSON blob, in the same shape as the
/// corresponding plaintext `DD_*_ADDITIONAL_ENDPOINTS` env var. When a pipeline's ARN is set and
/// resolves, it replaces that pipeline's plaintext value; otherwise the plaintext value stands.
/// Runs once at startup, before any flusher is built, so flushers read the resolved config as usual.
pub async fn resolve_additional_endpoints_secrets(
    config: &mut Config,
    aws_config: &Arc<AwsConfig>,
) {
    if !has_additional_endpoints_secrets(config) {
        return;
    }

    let Some(client) = build_direct_aws_client(config.ext.aws_secrets_connect_timeout) else {
        error!("Could not build AWS client, skipping additional-endpoints secret resolution");
        return;
    };
    // Normally just reads env vars, but under SnapStart it fetches short-lived credentials from
    // the container-credentials endpoint over HTTP, which has no request timeout of its own.
    let Ok(Some(aws_credentials)) = tokio::time::timeout(
        ADDITIONAL_ENDPOINTS_SECRET_FETCH_TIMEOUT,
        get_aws_credentials(&client),
    )
    .await
    else {
        error!("Could not get AWS credentials, skipping additional-endpoints secret resolution");
        return;
    };

    let (metrics, apm, logs) = tokio::join!(
        fetch_additional_endpoints(
            &client,
            &config.additional_endpoints_secret_arn,
            aws_config,
            &aws_credentials,
            "DD_ADDITIONAL_ENDPOINTS_SECRET_ARN",
        ),
        fetch_additional_endpoints(
            &client,
            &config.apm_additional_endpoints_secret_arn,
            aws_config,
            &aws_credentials,
            "DD_APM_ADDITIONAL_ENDPOINTS_SECRET_ARN",
        ),
        fetch_additional_endpoints(
            &client,
            &config.logs_config_additional_endpoints_secret_arn,
            aws_config,
            &aws_credentials,
            "DD_LOGS_CONFIG_ADDITIONAL_ENDPOINTS_SECRET_ARN",
        ),
    );

    if let Some(metrics) = metrics {
        config.additional_endpoints = metrics;
    }
    if let Some(apm) = apm {
        config.apm_additional_endpoints = apm;
    }
    if let Some(logs) = logs {
        config.logs_config_additional_endpoints = logs;
    }
}

/// Fetches and parses one additional-endpoints secret, or `None` if `secret_arn` is unset, the
/// fetch fails, or the blob is malformed — in which case the plaintext config value stands.
async fn fetch_additional_endpoints<T: serde::de::DeserializeOwned>(
    client: &Client,
    secret_arn: &str,
    aws_config: &Arc<AwsConfig>,
    aws_credentials: &AwsCredentials,
    env_var: &str,
) -> Option<T> {
    if secret_arn.is_empty() {
        return None;
    }

    let Ok(result) = tokio::time::timeout(
        ADDITIONAL_ENDPOINTS_SECRET_FETCH_TIMEOUT,
        decrypt_aws_sm(
            client,
            secret_arn.to_string(),
            Arc::clone(aws_config),
            aws_credentials,
        ),
    )
    .await
    else {
        error!(
            "Timed out fetching secret from {env_var} after {ADDITIONAL_ENDPOINTS_SECRET_FETCH_TIMEOUT:?}, falling back to plaintext config"
        );
        return None;
    };

    // Any error is dropped rather than logged, to keep anything from the Secrets Manager response
    // out of the logs.
    let Ok(blob) = result else {
        error!("Failed to fetch secret from {env_var}");
        return None;
    };

    // `serde_json::Error`'s `Display` impl embeds the offending value (e.g. `invalid type: string
    // "..."`), which can contain the secret itself, so we deliberately don't log it here.
    serde_json::from_str(&blob)
        .inspect(|_| debug!("Successfully parsed secret for {env_var}"))
        .inspect_err(|_| error!("Failed to parse secret from {env_var}"))
        .ok()
}

fn clean_api_key(maybe_key: Option<String>) -> Option<String> {
    if let Some(key) = maybe_key {
        // API keys never hold whitespace: drop all of it, `\r` and `\n` inside included, so
        // the key is a valid header value.
        let clean_key: String = key.chars().filter(|c| !c.is_ascii_whitespace()).collect();
        if !clean_key.is_empty() {
            return Some(clean_key);
        }
        error!("API key has invalid format");
    }
    None
}

struct RequestArgs<'a> {
    service: String,
    body: &'a Value,
    time: DateTime<Utc>,
    x_amz_target: String,
}

async fn decrypt_aws_kms(
    client: &Client,
    kms_key: String,
    aws_config: Arc<AwsConfig>,
    aws_credentials: &AwsCredentials,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    // When the API key is encrypted using the AWS console, the function name is added as an
    // encryption context. When the API key is encrypted using the AWS CLI, no encryption context
    // is added. We need to try decrypting the API key both with and without the encryption context.

    let json_body = &serde_json::json!({
        "CiphertextBlob": kms_key
    });

    let headers = build_get_secret_signed_headers(
        Arc::clone(&aws_config),
        aws_credentials,
        aws_config.region.clone(),
        RequestArgs {
            service: "kms".to_string(),
            body: json_body,
            time: Utc::now(),
            x_amz_target: "TrentService.Decrypt".to_string(),
        },
    );

    // `InvalidCiphertextException` means the key may have been encrypted with the function name
    // as context, and `AccessDeniedException` that the key policy may require that context, so
    // the second attempt adds it. Any other error is returned as is.
    let first_attempt = match request(json_body, headers?, client).await {
        Ok(v) => Some(v),
        Err(err) if should_retry_with_context(err.as_ref()) => None,
        Err(err) => return Err(err),
    };

    if let Some(secret_string_b64) = first_attempt.as_ref().and_then(|v| v["Plaintext"].as_str()) {
        let secret_string = String::from_utf8(BASE64_STANDARD.decode(secret_string_b64)?)?;
        Ok(secret_string)
    } else {
        let json_body = &serde_json::json!({
            "CiphertextBlob": kms_key,
            "EncryptionContext": { "LambdaFunctionName": aws_config.function_name }
        });

        let headers = build_get_secret_signed_headers(
            Arc::clone(&aws_config),
            aws_credentials,
            aws_config.region.clone(),
            RequestArgs {
                service: "kms".to_string(),
                body: json_body,
                time: Utc::now(),
                x_amz_target: "TrentService.Decrypt".to_string(),
            },
        );

        let v = request(json_body, headers?, client).await?;

        if let Some(secret_string_b64) = v["Plaintext"].as_str() {
            let secret_string = String::from_utf8(BASE64_STANDARD.decode(secret_string_b64)?)?;
            Ok(secret_string)
        } else {
            Err(Error::new(
                std::io::ErrorKind::InvalidData,
                "the KMS response had no Plaintext",
            )
            .into())
        }
    }
}

fn should_retry_with_context(err: &(dyn std::error::Error + Send + Sync + 'static)) -> bool {
    err.downcast_ref::<AwsApiError>().is_some_and(|e| {
        e.error_type == "InvalidCiphertextException" || e.error_type == "AccessDeniedException"
    })
}

async fn decrypt_aws_sm(
    client: &Client,
    secret_arn: String,
    aws_config: Arc<AwsConfig>,
    aws_credentials: &AwsCredentials,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let json_body = &serde_json::json!({ "SecretId": secret_arn});
    // Supports cross-region secrets
    let secret_region = secret_arn
        .split(':')
        .nth(3)
        .unwrap_or(&aws_config.region)
        .to_string();
    let headers = build_get_secret_signed_headers(
        aws_config,
        aws_credentials,
        secret_region,
        RequestArgs {
            service: "secretsmanager".to_string(),
            body: json_body,
            time: Utc::now(),
            x_amz_target: "secretsmanager.GetSecretValue".to_string(),
        },
    );

    let v = request(json_body, headers?, client).await?;
    extract_secret_string(&v)
}

// When a Secrets Manager secret is a JSON object, these keys are used to extract the API key,
// checked in order. `dd_api_key` is our own convention; `apiKey` matches the field name used by
// AWS's Managed Rotation for Datadog API Key secret type. Falls back to the raw secret string if
// neither key is present or the value is not valid JSON.
const JSON_SECRET_DD_API_KEY: &str = "dd_api_key";
const JSON_SECRET_API_KEY: &str = "apiKey";

fn extract_secret_string(v: &Value) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    if let Some(secret_string) = v["SecretString"].as_str() {
        if let Ok(parsed) = serde_json::from_str::<Value>(secret_string) {
            if let Some(extracted) = parsed[JSON_SECRET_DD_API_KEY].as_str() {
                return Ok(extracted.to_string());
            }
            if let Some(extracted) = parsed[JSON_SECRET_API_KEY].as_str() {
                return Ok(extracted.to_string());
            }
        }
        Ok(secret_string.to_string())
    } else {
        Err(Error::new(
            std::io::ErrorKind::InvalidData,
            "the Secrets Manager response had no SecretString",
        )
        .into())
    }
}

async fn decrypt_aws_ssm(
    client: &Client,
    parameter_arn: String,
    aws_config: Arc<AwsConfig>,
    aws_credentials: &AwsCredentials,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let json_body = &serde_json::json!({ "Name": parameter_arn, "WithDecryption": true });
    let parameter_region = parameter_arn
        .split(':')
        .nth(3)
        .unwrap_or(&aws_config.region)
        .to_string();
    let headers = build_get_secret_signed_headers(
        aws_config,
        aws_credentials,
        parameter_region,
        RequestArgs {
            service: "ssm".to_string(),
            body: json_body,
            time: Utc::now(),
            x_amz_target: "AmazonSSM.GetParameter".to_string(),
        },
    );

    let v = request(json_body, headers?, client).await?;
    if let Some(parameter) = v["Parameter"].as_object()
        && let Some(value) = parameter["Value"].as_str()
    {
        return Ok(value.to_string());
    }
    Err(Error::new(
        std::io::ErrorKind::InvalidData,
        "the SSM response had no Parameter.Value",
    )
    .into())
}

async fn get_aws_credentials(client: &Client) -> Option<AwsCredentials> {
    let mut aws_credentials = AwsCredentials::from_env();
    // We're in SnapStart — fetch short-lived credentials from the container endpoint
    if aws_credentials.aws_secret_access_key.is_empty()
        && aws_credentials.aws_access_key_id.is_empty()
        && !aws_credentials
            .aws_container_credentials_full_uri
            .is_empty()
        && !aws_credentials.aws_container_authorization_token.is_empty()
    {
        let credentials = match get_snapstart_credentials(&aws_credentials, client).await {
            Ok(credentials) => credentials,
            Err(err) => {
                error!("Error getting SnapStart credentials: {}", err);
                return None;
            }
        };
        aws_credentials.aws_access_key_id = credentials["AccessKeyId"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        aws_credentials.aws_secret_access_key = credentials["SecretAccessKey"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        aws_credentials.aws_session_token = credentials["Token"]
            .as_str()
            .unwrap_or_default()
            .to_string();
    }
    Some(aws_credentials)
}

async fn get_snapstart_credentials(
    aws_credentials: &AwsCredentials,
    client: &Client,
) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
    let mut headers = HeaderMap::new();
    headers.insert(
        "Authorization",
        HeaderValue::from_str(&aws_credentials.aws_container_authorization_token)?,
    );

    let req = client
        .get(&aws_credentials.aws_container_credentials_full_uri)
        .headers(headers);
    let body = req.send().await?.text().await?;
    let v: Value = serde_json::from_str(&body)?;
    Ok(v)
}

async fn request(
    json_body: &Value,
    headers: HeaderMap,
    client: &Client,
) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
    let host_header = &headers["host"]
        .to_str()
        .map_err(|err| Error::new(std::io::ErrorKind::InvalidInput, err.to_string()))?;
    let req = client
        .post(format!("https://{host_header}"))
        .json(json_body)
        .headers(headers);

    let resp = req.send().await?;
    let status = resp.status();
    let body = resp.text().await?;
    if !status.is_success() {
        return Err(AwsApiError {
            status,
            error_type: aws_error_type(&body),
        }
        .into());
    }
    let v: Value = serde_json::from_str(&body)?;
    Ok(v)
}

fn build_get_secret_signed_headers(
    aws_config: Arc<AwsConfig>,
    aws_credentials: &AwsCredentials,
    region: String,
    header_values: RequestArgs,
) -> Result<HeaderMap, Box<dyn std::error::Error + Send + Sync>> {
    let amz_date = header_values.time.format("%Y%m%dT%H%M%SZ").to_string();
    let date_stamp = header_values.time.format("%Y%m%d").to_string();

    let domain = if aws_config.region.starts_with("cn-") {
        "amazonaws.com.cn"
    } else {
        "amazonaws.com"
    };

    let host = compute_aws_api_host(&header_values.service, &region, domain);

    let canonical_uri = "/";
    let canonical_querystring = "";
    let canonical_headers = format!(
        "content-type:application/x-amz-json-1.1\nhost:{}\nx-amz-date:{}\nx-amz-security-token:{}\nx-amz-target:{}",
        host, amz_date, aws_credentials.aws_session_token, header_values.x_amz_target
    );
    let signed_headers = "content-type;host;x-amz-date;x-amz-security-token;x-amz-target";

    let payload_hash = Sha256::digest(header_values.body.to_string().as_bytes());
    let payload_hash_hex = hex::encode(payload_hash);

    let canonical_request = format!(
        "POST\n{canonical_uri}\n{canonical_querystring}\n{canonical_headers}\n\n{signed_headers}\n{payload_hash_hex}"
    );
    let algorithm = "AWS4-HMAC-SHA256";
    let credential_scope = format!(
        "{}/{}/{}/aws4_request",
        date_stamp, region, header_values.service
    );
    let string_to_sign = format!(
        "{}\n{}\n{}\n{}",
        algorithm,
        amz_date,
        credential_scope,
        hex::encode(Sha256::digest(canonical_request.as_bytes()))
    );

    let signing_key = get_aws4_signature_key(
        &aws_credentials.aws_secret_access_key,
        &date_stamp,
        region.as_str(),
        header_values.service.as_str(),
    )?;

    let signature = hex::encode(sign(&signing_key, &string_to_sign)?);

    let authorization_header = format!(
        "{} Credential={}/{}, SignedHeaders={}, Signature={}",
        algorithm, aws_credentials.aws_access_key_id, credential_scope, signed_headers, signature
    );
    let mut headers = HeaderMap::new();
    headers.insert(
        "Authorization",
        HeaderValue::from_str(&authorization_header)?,
    );
    headers.insert("host", HeaderValue::from_str(&host)?);
    headers.insert(
        "Content-Type",
        HeaderValue::from_str("application/x-amz-json-1.1")?,
    );
    headers.insert("x-amz-date", HeaderValue::from_str(&amz_date)?);
    headers.insert(
        "x-amz-target",
        HeaderValue::from_str(header_values.x_amz_target.as_str())?,
    );
    headers.insert(
        "x-amz-security-token",
        HeaderValue::from_str(&aws_credentials.aws_session_token)?,
    );
    Ok(headers)
}

fn sign(key: &[u8], msg: &str) -> Result<Vec<u8>, Box<dyn std::error::Error + Send + Sync>> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).map_err(|err| {
        Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("Error creating HMAC: {err}"),
        )
    })?;
    mac.update(msg.as_bytes());
    Ok(mac.finalize().into_bytes().to_vec())
}

fn get_aws4_signature_key(
    key: &str,
    date_stamp: &str,
    region_name: &str,
    service_name: &str,
) -> Result<Vec<u8>, Box<dyn std::error::Error + Send + Sync>> {
    let k_date = sign(format!("AWS4{key}").as_bytes(), date_stamp)?;
    let k_region = sign(&k_date, region_name)?;
    let k_service = sign(&k_region, service_name)?;
    sign(&k_service, "aws4_request")
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{NaiveDateTime, TimeZone};

    fn make_sm_response(secret_string: &str) -> Value {
        serde_json::json!({ "SecretString": secret_string })
    }

    #[test]
    fn test_json_secret_extraction() {
        let v = make_sm_response(r#"{"dd_api_key":"abc123"}"#);
        let result = extract_secret_string(&v).expect("should extract dd_api_key");
        assert_eq!(result, "abc123");
    }

    #[test]
    fn test_json_secret_extraction_api_key() {
        let v = make_sm_response(r#"{"apiKey":"abc123","apiKeyId":"some-uuid"}"#);
        let result = extract_secret_string(&v).expect("should extract apiKey");
        assert_eq!(result, "abc123");
    }

    #[test]
    fn test_json_secret_dd_api_key_takes_precedence_over_api_key() {
        let v = make_sm_response(r#"{"dd_api_key":"abc123","apiKey":"def456"}"#);
        let result = extract_secret_string(&v).expect("should extract dd_api_key");
        assert_eq!(result, "abc123");
    }

    #[test]
    fn test_json_secret_missing_key_falls_back_to_raw() {
        let raw = r#"{"other_key":"abc123"}"#;
        let v = make_sm_response(raw);
        let result = extract_secret_string(&v).expect("should fall back to raw JSON string");
        assert_eq!(result, raw);
    }

    #[test]
    fn test_plain_secret_unaffected() {
        let v = make_sm_response("abc123");
        let result = extract_secret_string(&v).expect("should return raw value");
        assert_eq!(result, "abc123");
    }

    #[test]
    fn test_malformed_json_secret_falls_back_to_raw() {
        let raw = r#"{"dd_api_key":"abc123""#; // missing closing brace
        let v = make_sm_response(raw);
        let result = extract_secret_string(&v).expect("should fall back to raw string");
        assert_eq!(result, raw);
    }

    #[test]
    fn test_aws_error_type() {
        assert_eq!(
            aws_error_type(r#"{"__type":"ResourceNotFoundException","Message":"not found"}"#),
            "ResourceNotFoundException"
        );
        assert_eq!(
            aws_error_type(r#"{"__type":"com.amazonaws.kms#NotFoundException"}"#),
            "NotFoundException"
        );
        assert_eq!(
            aws_error_type(
                r#"{"__type":"AccessDeniedException:http://internal.amazon.com/coral/com.amazon.coral.service/"}"#
            ),
            "AccessDeniedException"
        );
        assert_eq!(
            aws_error_type("<html>bad gateway</html>"),
            "an unknown error"
        );
    }

    #[test]
    fn test_classify_decrypt_error() {
        let classify = |error_type: &str, status: StatusCode| {
            let err: Box<dyn std::error::Error + Send + Sync> = Box::new(AwsApiError {
                status,
                error_type: error_type.to_string(),
            });
            classify_decrypt_error(err.as_ref())
        };
        let is_permanent = |e: ApiKeyResolveError| matches!(e, ApiKeyResolveError::Permanent(_));

        assert!(is_permanent(classify(
            "ResourceNotFoundException",
            StatusCode::BAD_REQUEST
        )));
        assert!(is_permanent(classify(
            "AccessDeniedException",
            StatusCode::BAD_REQUEST
        )));
        assert!(is_permanent(classify(
            "DisabledException",
            StatusCode::BAD_REQUEST
        )));
        assert!(!is_permanent(classify(
            "ThrottlingException",
            StatusCode::BAD_REQUEST
        )));
        assert!(!is_permanent(classify(
            "InternalServiceError",
            StatusCode::INTERNAL_SERVER_ERROR
        )));

        let other: Box<dyn std::error::Error + Send + Sync> = Box::new(Error::new(
            std::io::ErrorKind::InvalidData,
            "SECRET_SENTINEL",
        ));
        assert!(matches!(
            classify_decrypt_error(other.as_ref()),
            ApiKeyResolveError::Transient(reason) if !reason.contains("SECRET_SENTINEL")
        ));
    }

    #[test]
    fn test_should_retry_with_context() {
        let aws_error = |error_type: &str| -> Box<dyn std::error::Error + Send + Sync> {
            Box::new(AwsApiError {
                status: StatusCode::BAD_REQUEST,
                error_type: error_type.to_string(),
            })
        };

        assert!(should_retry_with_context(
            aws_error("InvalidCiphertextException").as_ref()
        ));
        assert!(!should_retry_with_context(
            aws_error("ThrottlingException").as_ref()
        ));
        assert!(should_retry_with_context(
            aws_error("AccessDeniedException").as_ref()
        ));

        let other: Box<dyn std::error::Error + Send + Sync> =
            Box::new(Error::new(std::io::ErrorKind::TimedOut, "timed out"));
        assert!(!should_retry_with_context(other.as_ref()));
    }

    #[test]
    fn test_extract_secret_string_error_has_no_response_body() {
        let v = serde_json::json!({ "SecretBinary": "SECRET_SENTINEL" });
        let err = extract_secret_string(&v).expect_err("no SecretString");
        assert!(!err.to_string().contains("SECRET_SENTINEL"));
    }

    #[test]
    fn key_cleanup() {
        let key = clean_api_key(Some(" 32alxcxf\n".to_string()));
        assert_eq!(key.expect("it should parse the key"), "32alxcxf");
        let key = clean_api_key(Some("   \n".to_string()));
        assert_eq!(key, None);
        let key = clean_api_key(Some("\t32alxcxf\r\n".to_string()));
        assert_eq!(key.expect("it should parse the key"), "32alxcxf");
        let key = clean_api_key(Some("32al\r\nxcxf".to_string()));
        assert_eq!(key.expect("it should parse the key"), "32alxcxf");
    }

    // `fetch_additional_endpoints` relies on `extract_secret_string` passing these blobs through
    // untouched, which only holds because its `dd_api_key`/`apiKey` unwrapping requires a string
    // value. These two guard that assumption.
    #[test]
    fn test_additional_endpoints_map_secret_returned_verbatim() {
        let raw = r#"{"https://app.datadoghq.eu":["key-1","key-2"]}"#;
        let v = make_sm_response(raw);
        let result = extract_secret_string(&v).expect("should return the blob verbatim");
        assert_eq!(result, raw);
    }

    #[test]
    fn test_logs_additional_endpoints_secret_returned_verbatim() {
        let raw = r#"[{"api_key":"key-1","Host":"agent-http-intake.logs.datadoghq.eu","Port":443,"is_reliable":true}]"#;
        let v = make_sm_response(raw);
        let result = extract_secret_string(&v).expect("should return the blob verbatim");
        assert_eq!(result, raw);
    }

    #[test]
    fn test_has_additional_endpoints_secrets() {
        let mut config = Config::default();
        assert!(!has_additional_endpoints_secrets(&config));
        config.logs_config_additional_endpoints_secret_arn =
            "arn:aws:secretsmanager:us-east-1:123456789012:secret:x".to_string();
        assert!(has_additional_endpoints_secrets(&config));
    }

    #[tokio::test]
    async fn test_resolve_additional_endpoints_secrets_noop_when_no_arns_set() {
        let mut config = Config::default();
        let expected = config.clone();
        let aws_config = Arc::new(AwsConfig {
            region: "us-east-1".to_string(),
            aws_lwa_proxy_lambda_runtime_api: None,
            function_name: "arn:some-function".to_string(),
            sandbox_init_time: Instant::now(),
            runtime_api: String::new(),
            exec_wrapper: None,
            initialization_type: "on-demand".into(),
        });

        // No ARNs set: leaves config untouched and makes no network call.
        resolve_additional_endpoints_secrets(&mut config, &aws_config).await;

        assert_eq!(config, expected);
    }

    /// A credentials endpoint that accepts TCP, acknowledges the `ClientHello` and never answers
    /// must not hold API-key resolution forever. No TCP-level timeout ends this case.
    #[tokio::test(start_paused = true)]
    #[serial_test::serial]
    async fn test_resolve_secrets_times_out_on_stalled_tls_handshake() {
        // FIPS reqwest has no fallback provider. Another test may have installed it already.
        let _ = crate::fips::prepare_client_provider();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((sock, _)) = listener.accept().await {
                held.push(sock);
            }
        });
        // SAFETY: `#[serial]` keeps other serial tests from running while the env changes.
        unsafe {
            std::env::remove_var("AWS_ACCESS_KEY_ID");
            std::env::remove_var("AWS_SECRET_ACCESS_KEY");
            std::env::set_var(
                "AWS_CONTAINER_CREDENTIALS_FULL_URI",
                format!("https://{addr}/"),
            );
            std::env::set_var("AWS_CONTAINER_AUTHORIZATION_TOKEN", "token");
        }

        let mut config = Config::default();
        config.ext.kms_api_key = "encrypted".to_string();
        let connect_timeout = config
            .ext
            .aws_secrets_connect_timeout
            .expect("default connect timeout");
        let config = Arc::new(config);
        let aws_config = Arc::new(AwsConfig {
            region: "us-east-1".to_string(),
            aws_lwa_proxy_lambda_runtime_api: None,
            function_name: "arn:some-function".to_string(),
            sandbox_init_time: Instant::now(),
            runtime_api: String::new(),
            exec_wrapper: None,
            initialization_type: "on-demand".into(),
        });
        let shared_client = crate::http::get_client(&config);

        // The paused clock jumps to the next timer once every task waits, so this returns at
        // once with the timeout and hits the outer bound only if no timeout is set.
        let result = tokio::time::timeout(
            connect_timeout * 4,
            resolve_secrets(config, aws_config, shared_client),
        )
        .await;

        unsafe {
            std::env::remove_var("AWS_CONTAINER_CREDENTIALS_FULL_URI");
            std::env::remove_var("AWS_CONTAINER_AUTHORIZATION_TOKEN");
        }
        assert!(
            matches!(result, Ok(Err(ApiKeyResolveError::Transient(_)))),
            "expected a transient error from the connect timeout, got {result:?}"
        );
    }

    /// The connect timeout must not cut off an endpoint that connects at once but answers slowly.
    /// Uses the real clock: a paused clock can jump past the connect timeout while the local
    /// connect is still in flight.
    #[tokio::test]
    #[serial_test::serial]
    async fn test_slow_response_after_connect_still_succeeds() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // FIPS reqwest has no fallback provider. Another test may have installed it already.
        let _ = crate::fips::prepare_client_provider();
        let connect_timeout = Duration::from_secs(1);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            tokio::time::sleep(connect_timeout * 3).await;
            let body = r#"{"AccessKeyId":"id","SecretAccessKey":"secret","Token":"token"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.expect("write");
        });
        // SAFETY: `#[serial]` keeps other serial tests from running while the env changes.
        unsafe {
            std::env::remove_var("AWS_ACCESS_KEY_ID");
            std::env::remove_var("AWS_SECRET_ACCESS_KEY");
            std::env::set_var(
                "AWS_CONTAINER_CREDENTIALS_FULL_URI",
                format!("http://{addr}/"),
            );
            std::env::set_var("AWS_CONTAINER_AUTHORIZATION_TOKEN", "token");
        }

        let client = build_direct_aws_client(Some(connect_timeout)).expect("client");
        let credentials = get_aws_credentials(&client).await;

        unsafe {
            std::env::remove_var("AWS_CONTAINER_CREDENTIALS_FULL_URI");
            std::env::remove_var("AWS_CONTAINER_AUTHORIZATION_TOKEN");
        }
        assert_eq!(
            credentials.map(|c| c.aws_access_key_id),
            Some("id".to_string())
        );
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn test_build_get_secret_signed_headers() {
        let time = Utc.from_utc_datetime(
            &NaiveDateTime::parse_from_str("2024-05-30 09:10:11", "%Y-%m-%d %H:%M:%S").unwrap(),
        );
        let headers = build_get_secret_signed_headers(
            Arc::new(AwsConfig {
                region: "us-east-1".to_string(),
                aws_lwa_proxy_lambda_runtime_api: Some("***".into()),
                function_name: "arn:some-function".to_string(),
                sandbox_init_time: Instant::now(),
                runtime_api: String::new(),
                exec_wrapper: None,
                initialization_type: "on-demand".into(),
            }),
            &AwsCredentials{
                aws_access_key_id: "AKIDEXAMPLE".to_string(),
                aws_secret_access_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".to_string(),
                aws_session_token: "AQoDYXdzEJr...<remainder of session token>".to_string(),
                aws_container_authorization_token: String::new(),
                aws_container_credentials_full_uri: String::new(),
            },
            "us-east-1".to_string(),
            RequestArgs {
                service: "secretsmanager".to_string(),
                body: &serde_json::json!({ "SecretId": "arn:aws:secretsmanager:region:account-id:secret:secret-name"}),
                time,
                x_amz_target: "secretsmanager.GetSecretValue".to_string(),
            },
        ).unwrap();

        let mut expected_headers = HeaderMap::new();
        expected_headers.insert("authorization", HeaderValue::from_str("AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20240530/us-east-1/secretsmanager/aws4_request, SignedHeaders=content-type;host;x-amz-date;x-amz-security-token;x-amz-target, Signature=63d50106f9c0ab1f02c1f81d6c720b01bce369d45f63a8f6280ffe7945405b81").unwrap());
        expected_headers.insert(
            "host",
            HeaderValue::from_str("secretsmanager.us-east-1.amazonaws.com").unwrap(),
        );
        expected_headers.insert(
            "content-type",
            HeaderValue::from_str("application/x-amz-json-1.1").unwrap(),
        );
        expected_headers.insert(
            "x-amz-date",
            HeaderValue::from_str("20240530T091011Z").unwrap(),
        );
        expected_headers.insert(
            "x-amz-target",
            HeaderValue::from_str("secretsmanager.GetSecretValue").unwrap(),
        );
        expected_headers.insert(
            "x-amz-security-token",
            HeaderValue::from_str("AQoDYXdzEJr...<remainder of session token>").unwrap(),
        );

        for (k, v) in &expected_headers {
            assert_eq!(headers.get(k).expect("cannot get header"), v);
        }
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn test_cross_region_secret() {
        let time = Utc.from_utc_datetime(
            &NaiveDateTime::parse_from_str("2024-05-30 09:10:11", "%Y-%m-%d %H:%M:%S").unwrap(),
        );
        let headers = build_get_secret_signed_headers(
            Arc::new(AwsConfig {
                region: "us-east-1".to_string(),
                aws_lwa_proxy_lambda_runtime_api: Some("***".into()),
                function_name: "arn:some-function".to_string(),
                sandbox_init_time: Instant::now(),
                runtime_api: String::new(),
                exec_wrapper: None,
                initialization_type: "on-demand".into(),
            }),
            &AwsCredentials{
                aws_access_key_id: "AKIDEXAMPLE".to_string(),
                aws_secret_access_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".to_string(),
                aws_session_token: "AQoDYXdzEJr...<remainder of session token>".to_string(),
                aws_container_authorization_token: String::new(),
                aws_container_credentials_full_uri: String::new(),
            },
            "us-west-2".to_string(),
            RequestArgs {
                service: "secretsmanager".to_string(),
                body: &serde_json::json!({ "SecretId": "arn:aws:secretsmanager:us-west-2:account-id:secret:secret-name"}),
                time,
                x_amz_target: "secretsmanager.GetSecretValue".to_string(),
            },
        ).unwrap();

        let mut expected_headers = HeaderMap::new();
        expected_headers.insert("authorization", HeaderValue::from_str("AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20240530/us-west-2/secretsmanager/aws4_request, SignedHeaders=content-type;host;x-amz-date;x-amz-security-token;x-amz-target, Signature=bd77112dd24d7a35566b29a39861f7421660c49b065964212f966db509e90813").unwrap());
        expected_headers.insert(
            "host",
            HeaderValue::from_str("secretsmanager.us-west-2.amazonaws.com").unwrap(),
        );
        expected_headers.insert(
            "content-type",
            HeaderValue::from_str("application/x-amz-json-1.1").unwrap(),
        );
        expected_headers.insert(
            "x-amz-date",
            HeaderValue::from_str("20240530T091011Z").unwrap(),
        );
        expected_headers.insert(
            "x-amz-target",
            HeaderValue::from_str("secretsmanager.GetSecretValue").unwrap(),
        );
        expected_headers.insert(
            "x-amz-security-token",
            HeaderValue::from_str("AQoDYXdzEJr...<remainder of session token>").unwrap(),
        );

        for (k, v) in &expected_headers {
            assert_eq!(headers.get(k).expect("cannot get header"), v);
        }
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn test_ssm_parameter_headers() {
        let time = Utc.from_utc_datetime(
            &NaiveDateTime::parse_from_str("2024-05-30 09:10:11", "%Y-%m-%d %H:%M:%S").unwrap(),
        );
        let headers = build_get_secret_signed_headers(
            Arc::new(AwsConfig {
                region: "us-east-1".to_string(),
                aws_lwa_proxy_lambda_runtime_api: Some("***".into()),
                function_name: "arn:some-function".to_string(),
                sandbox_init_time: Instant::now(),
                runtime_api: String::new(),
                exec_wrapper: None,
                initialization_type: "on-demand".into(),
            }),
            &AwsCredentials{
                aws_access_key_id: "AKIDEXAMPLE".to_string(),
                aws_secret_access_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".to_string(),
                aws_session_token: "AQoDYXdzEJr...<remainder of session token>".to_string(),
                aws_container_authorization_token: String::new(),
                aws_container_credentials_full_uri: String::new(),
            },
            "us-east-1".to_string(),
            RequestArgs {
                service: "ssm".to_string(),
                body: &serde_json::json!({ "Name": "arn:aws:ssm:us-east-1:account-id:parameter/my-parameter", "WithDecryption": true }),
                time,
                x_amz_target: "AmazonSSM.GetParameter".to_string(),
            },
        ).unwrap();

        let mut expected_headers = HeaderMap::new();
        expected_headers.insert("authorization", HeaderValue::from_str("AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20240530/us-east-1/ssm/aws4_request, SignedHeaders=content-type;host;x-amz-date;x-amz-security-token;x-amz-target, Signature=f45eebacb9f2f575cf1a235c65c97adc1c0d6ca21174044baa0c6457d4518d64").unwrap());
        expected_headers.insert(
            "host",
            HeaderValue::from_str("ssm.us-east-1.amazonaws.com").unwrap(),
        );
        expected_headers.insert(
            "content-type",
            HeaderValue::from_str("application/x-amz-json-1.1").unwrap(),
        );
        expected_headers.insert(
            "x-amz-date",
            HeaderValue::from_str("20240530T091011Z").unwrap(),
        );
        expected_headers.insert(
            "x-amz-target",
            HeaderValue::from_str("AmazonSSM.GetParameter").unwrap(),
        );
        expected_headers.insert(
            "x-amz-security-token",
            HeaderValue::from_str("AQoDYXdzEJr...<remainder of session token>").unwrap(),
        );

        for (k, v) in &expected_headers {
            assert_eq!(headers.get(k).expect("cannot get header"), v);
        }
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn test_cross_region_ssm_parameter() {
        let time = Utc.from_utc_datetime(
            &NaiveDateTime::parse_from_str("2024-05-30 09:10:11", "%Y-%m-%d %H:%M:%S").unwrap(),
        );
        let headers = build_get_secret_signed_headers(
            Arc::new(AwsConfig {
                region: "us-east-1".to_string(),
                aws_lwa_proxy_lambda_runtime_api: Some("***".into()),
                function_name: "arn:some-function".to_string(),
                sandbox_init_time: Instant::now(),
                runtime_api: String::new(),
                exec_wrapper: None,
                initialization_type: "on-demand".into(),
            }),
            &AwsCredentials{
                aws_access_key_id: "AKIDEXAMPLE".to_string(),
                aws_secret_access_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".to_string(),
                aws_session_token: "AQoDYXdzEJr...<remainder of session token>".to_string(),
                aws_container_authorization_token: String::new(),
                aws_container_credentials_full_uri: String::new(),
            },
            "eu-west-1".to_string(),
            RequestArgs {
                service: "ssm".to_string(),
                body: &serde_json::json!({ "Name": "arn:aws:ssm:eu-west-1:account-id:parameter/my-parameter", "WithDecryption": true }),
                time,
                x_amz_target: "AmazonSSM.GetParameter".to_string(),
            },
        ).unwrap();

        let mut expected_headers = HeaderMap::new();
        expected_headers.insert("authorization", HeaderValue::from_str("AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20240530/eu-west-1/ssm/aws4_request, SignedHeaders=content-type;host;x-amz-date;x-amz-security-token;x-amz-target, Signature=4bdd2a27b632981c73a70b52ea84e92d3e26fe2c768e9cf18b96630188748b7a").unwrap());
        expected_headers.insert(
            "host",
            HeaderValue::from_str("ssm.eu-west-1.amazonaws.com").unwrap(),
        );
        expected_headers.insert(
            "content-type",
            HeaderValue::from_str("application/x-amz-json-1.1").unwrap(),
        );
        expected_headers.insert(
            "x-amz-date",
            HeaderValue::from_str("20240530T091011Z").unwrap(),
        );
        expected_headers.insert(
            "x-amz-target",
            HeaderValue::from_str("AmazonSSM.GetParameter").unwrap(),
        );
        expected_headers.insert(
            "x-amz-security-token",
            HeaderValue::from_str("AQoDYXdzEJr...<remainder of session token>").unwrap(),
        );

        for (k, v) in &expected_headers {
            assert_eq!(headers.get(k).expect("cannot get header"), v);
        }
    }
}
