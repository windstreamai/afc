use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use thiserror::Error;
use url::Url;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Callback invoked for each sanitized diagnostic/account alert surfaced via an HTTP response header.
pub type HeaderAlertCallback = Arc<dyn Fn(&str) + Send + Sync>;

/// Validates a custom outbound HTTP header name and value (forbidding control bytes and
/// `Authorization`/`Cookie` overrides).
pub fn validate_http_header(name: &str, value: &str) -> Result<(String, String), TransportError> {
    let clean_name = name.trim().to_ascii_lowercase();
    if clean_name.is_empty()
        || !clean_name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(TransportError::InvalidEndpoint(format!(
            "invalid HTTP header name '{name}'"
        )));
    }
    if matches!(clean_name.as_str(), "authorization" | "cookie") {
        return Err(TransportError::InvalidEndpoint(format!(
            "custom HTTP header '{clean_name}' is not permitted"
        )));
    }
    let clean_val = value.trim();
    if clean_val.is_empty() || clean_val.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(TransportError::InvalidEndpoint(format!(
            "HTTP header '{clean_name}' contains empty or control-character value"
        )));
    }
    Ok((clean_name, clean_val.to_string()))
}

fn sanitize_alert_line(raw: &str) -> String {
    raw.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Replaces ASCII and Unicode control characters (`\x1b`, `\x07`, `\r`, C1 `U+0080..=U+009F`, etc.)
/// with spaces and collapses runs so untrusted wire text cannot inject terminal escape sequences.
pub(crate) fn sanitize_terminal_text(raw: &str) -> String {
    sanitize_alert_line(raw)
}

/// Hard ceiling on buffered HTTP response bodies in [`ReqwestTransport`] (`16 MiB`).
pub const MAX_TRANSPORT_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

/// Extracts and sanitizes alert messages from a response header (supporting JSON string arrays,
/// JSON object arrays with `message`, or plain text) and invokes `observer` for each non-empty notice.
pub fn notify_response_alerts(
    headers: &BTreeMap<String, String>,
    header_name: Option<&str>,
    observer: Option<&HeaderAlertCallback>,
) {
    let (Some(target_name), Some(cb)) = (header_name, observer) else {
        return;
    };
    let needle = target_name.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return;
    }
    let Some(raw_val) = headers
        .iter()
        .find(|(k, _)| k.to_ascii_lowercase() == needle)
        .map(|(_, v)| v.trim())
        .filter(|v| !v.is_empty())
    else {
        return;
    };

    if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(raw_val) {
        match parsed {
            serde_json::Value::Array(items) => {
                for item in items {
                    let candidate = match &item {
                        serde_json::Value::String(s) => Some(s.as_str()),
                        serde_json::Value::Object(map) => map
                            .get("message")
                            .or_else(|| map.get("alert"))
                            .and_then(serde_json::Value::as_str),
                        _ => None,
                    };
                    if let Some(msg) = candidate {
                        let clean = sanitize_alert_line(msg);
                        if !clean.is_empty() {
                            cb(&clean);
                        }
                    }
                }
                return;
            }
            serde_json::Value::String(s) => {
                let clean = sanitize_alert_line(&s);
                if !clean.is_empty() {
                    cb(&clean);
                }
                return;
            }
            _ => {}
        }
    }

    let clean = sanitize_alert_line(raw_val);
    if !clean.is_empty() {
        cb(&clean);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequest {
    pub method: String,
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
    pub timeout: Duration,
}

impl HttpRequest {
    pub fn post_json(url: impl Into<String>, body: Vec<u8>, timeout: Duration) -> Self {
        let mut headers = BTreeMap::new();
        headers.insert("content-type".to_string(), "application/json".to_string());
        Self {
            method: "POST".to_string(),
            url: url.into(),
            headers,
            body,
            timeout,
        }
    }

    pub fn with_bearer_token(mut self, token: &str) -> Self {
        self.headers
            .insert("authorization".to_string(), format!("Bearer {token}"));
        self
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers
            .insert(name.into().to_ascii_lowercase(), value.into());
        self
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        let needle = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(k, _)| k.to_ascii_lowercase() == needle)
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn json(status: u16, value: &serde_json::Value) -> Self {
        let mut headers = BTreeMap::new();
        headers.insert("content-type".to_string(), "application/json".to_string());
        Self {
            status,
            headers,
            body: serde_json::to_vec(value).expect("serde_json::Value serialization cannot fail"),
        }
    }

    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub fn is_redirect(&self) -> bool {
        (300..400).contains(&self.status)
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        let needle = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(k, _)| k.to_ascii_lowercase() == needle)
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum TransportError {
    #[error("invalid endpoint: {0}")]
    InvalidEndpoint(String),
    #[error("request timed out: {0}")]
    Timeout(String),
    #[error("transport error (retryable={retryable}): {message}")]
    Network { retryable: bool, message: String },
}

/// Injectable HTTP transport abstraction so adapters remain 100% offline-testable.
pub trait HttpTransport: Send + Sync {
    fn send(&self, request: HttpRequest) -> BoxFuture<'_, Result<HttpResponse, TransportError>>;
}

impl<T: HttpTransport + ?Sized> HttpTransport for Arc<T> {
    fn send(&self, request: HttpRequest) -> BoxFuture<'_, Result<HttpResponse, TransportError>> {
        (**self).send(request)
    }
}

/// Configurable endpoint allowlist policy.
///
/// Rejects embedded credentials, query parameters, fragments, unapproved hosts,
/// and plaintext HTTP for non-local targets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointPolicy {
    pub allowed_hosts: Vec<String>,
    pub allowed_domain_suffixes: Vec<String>,
    pub allow_localhost: bool,
    pub allow_localhost_http: bool,
    pub exact_path: Option<String>,
    pub allowed_path_prefixes: Vec<String>,
}

impl EndpointPolicy {
    /// Policy permitting only the official OpenAI Responses API endpoint
    /// (`https://api.openai.com/v1/responses`) or a local development relay on `/v1/responses`.
    pub fn openai_official() -> Self {
        Self {
            allowed_hosts: vec!["api.openai.com".to_string()],
            allowed_domain_suffixes: Vec::new(),
            allow_localhost: true,
            allow_localhost_http: true,
            exact_path: Some("/v1/responses".to_string()),
            allowed_path_prefixes: Vec::new(),
        }
    }

    /// Official Anthropic Messages endpoint or a loopback relay on the same path.
    pub fn anthropic_official() -> Self {
        Self {
            allowed_hosts: vec!["api.anthropic.com".into()],
            exact_path: Some("/v1/messages".into()),
            ..Self::openai_official()
        }
    }

    /// Policy permitting only the official Gemini `generateContent` endpoint
    /// (`https://generativelanguage.googleapis.com/v1beta/models/...`) or a local
    /// development relay on `/v1beta/models/...`.
    ///
    /// Rejects URL query parameters (including `?key=`), fragments, embedded credentials,
    /// and non-HTTPS remote hosts.
    pub fn gemini_official() -> Self {
        Self {
            allowed_hosts: vec!["generativelanguage.googleapis.com".to_string()],
            allowed_domain_suffixes: Vec::new(),
            allow_localhost: true,
            allow_localhost_http: true,
            exact_path: None,
            allowed_path_prefixes: vec!["/v1beta/models/".to_string()],
        }
    }

    /// Policy permitting HTTPS requests to an explicit allowlist of exact hostnames.
    pub fn https_hosts<I, S>(hosts: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            allowed_hosts: hosts
                .into_iter()
                .map(|h| h.into().trim().to_ascii_lowercase())
                .filter(|h| !h.is_empty())
                .collect(),
            allowed_domain_suffixes: Vec::new(),
            allow_localhost: false,
            allow_localhost_http: false,
            exact_path: None,
            allowed_path_prefixes: Vec::new(),
        }
    }

    /// Policy permitting HTTPS requests to domains matching any given suffix
    /// (e.g. `"example.com"` matches `example.com` and `*.example.com`).
    pub fn https_domain_suffixes<I, S>(suffixes: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            allowed_hosts: Vec::new(),
            allowed_domain_suffixes: suffixes
                .into_iter()
                .map(|s| s.into().trim().trim_start_matches('.').to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect(),
            allow_localhost: false,
            allow_localhost_http: false,
            exact_path: None,
            allowed_path_prefixes: Vec::new(),
        }
    }

    /// Policy permitting only local loopback targets (`localhost`, `127.0.0.1`, `[::1]`).
    pub fn localhost_only() -> Self {
        Self {
            allowed_hosts: Vec::new(),
            allowed_domain_suffixes: Vec::new(),
            allow_localhost: true,
            allow_localhost_http: true,
            exact_path: None,
            allowed_path_prefixes: Vec::new(),
        }
    }

    /// Builds a fail-closed policy permitting loopback (`http` or `https`) or `https`
    /// requests to the exact host(s) of the operator-supplied endpoint URLs.
    ///
    /// Rejects malformed URLs, embedded credentials, query parameters, fragments, and
    /// non-HTTPS remote endpoints up front.
    pub fn explicit_https_or_localhost<'a, I>(endpoints: I) -> Result<Self, TransportError>
    where
        I: IntoIterator<Item = &'a str>,
    {
        let mut policy = Self::localhost_only();
        for raw in endpoints {
            let parsed = Url::parse(raw.trim())
                .map_err(|err| TransportError::InvalidEndpoint(format!("malformed URL: {err}")))?;
            let host = parsed
                .host_str()
                .ok_or_else(|| {
                    TransportError::InvalidEndpoint("endpoint URL is missing a host".to_string())
                })?
                .to_ascii_lowercase();
            let is_local = is_loopback_host(&host);
            if !is_local && parsed.scheme() == "https" && !policy.allowed_hosts.contains(&host) {
                policy.allowed_hosts.push(host);
            }
            policy.validate(raw)?;
        }
        Ok(policy)
    }

    pub fn with_localhost(mut self, allow: bool) -> Self {
        self.allow_localhost = allow;
        self.allow_localhost_http = allow;
        self
    }

    pub fn with_localhost_http(mut self, allow_http: bool) -> Self {
        self.allow_localhost_http = allow_http;
        self
    }

    pub fn with_exact_path(mut self, path: impl Into<String>) -> Self {
        self.exact_path = Some(path.into());
        self
    }

    pub fn with_path_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.allowed_path_prefixes.push(prefix.into());
        self
    }

    pub fn with_allowed_host(mut self, host: impl Into<String>) -> Self {
        let host = host.into().trim().to_ascii_lowercase();
        if !host.is_empty() {
            self.allowed_hosts.push(host);
        }
        self
    }

    pub fn with_domain_suffix(mut self, suffix: impl Into<String>) -> Self {
        let suffix = suffix
            .into()
            .trim()
            .trim_start_matches('.')
            .to_ascii_lowercase();
        if !suffix.is_empty() {
            self.allowed_domain_suffixes.push(suffix);
        }
        self
    }

    pub fn validate(&self, endpoint: &str) -> Result<Url, TransportError> {
        let parsed = Url::parse(endpoint.trim())
            .map_err(|err| TransportError::InvalidEndpoint(format!("malformed URL: {err}")))?;

        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(TransportError::InvalidEndpoint(
                "endpoint URL must not contain embedded credentials".to_string(),
            ));
        }

        if parsed.query().is_some() || parsed.fragment().is_some() {
            return Err(TransportError::InvalidEndpoint(
                "endpoint URL must not contain query parameters or fragments".to_string(),
            ));
        }

        let host = parsed
            .host_str()
            .ok_or_else(|| TransportError::InvalidEndpoint("endpoint URL is missing host".into()))?
            .to_ascii_lowercase();

        let is_local = is_loopback_host(&host);
        let scheme = parsed.scheme();

        if is_local {
            if !self.allow_localhost {
                return Err(TransportError::InvalidEndpoint(format!(
                    "localhost endpoint '{host}' is disallowed by endpoint policy"
                )));
            }
            let allowed_scheme =
                scheme == "https" || (self.allow_localhost_http && scheme == "http");
            if !allowed_scheme {
                return Err(TransportError::InvalidEndpoint(format!(
                    "disallowed scheme '{scheme}' for localhost endpoint"
                )));
            }
        } else {
            if scheme != "https" {
                return Err(TransportError::InvalidEndpoint(format!(
                    "remote endpoint must use https, got '{scheme}'"
                )));
            }
            if !self.host_allowed(&host) {
                return Err(TransportError::InvalidEndpoint(format!(
                    "host '{host}' is not permitted by endpoint policy"
                )));
            }
        }

        if let Some(exact) = &self.exact_path
            && parsed.path() != exact
        {
            return Err(TransportError::InvalidEndpoint(format!(
                "endpoint path '{}' must equal '{exact}'",
                parsed.path()
            )));
        }

        if !self.allowed_path_prefixes.is_empty()
            && !self
                .allowed_path_prefixes
                .iter()
                .any(|prefix| parsed.path().starts_with(prefix))
        {
            return Err(TransportError::InvalidEndpoint(format!(
                "endpoint path '{}' is not allowed by policy",
                parsed.path()
            )));
        }

        Ok(parsed)
    }

    fn host_allowed(&self, host: &str) -> bool {
        if self.allowed_hosts.iter().any(|allowed| allowed == host) {
            return true;
        }
        self.allowed_domain_suffixes.iter().any(|suffix| {
            host == suffix
                || (host.len() > suffix.len()
                    && host.ends_with(suffix)
                    && host.as_bytes()[host.len() - suffix.len() - 1] == b'.')
        })
    }
}

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "[::1]" | "::1")
}

/// Fail-closed `reqwest` HTTP transport with redirects disabled and no automatic retries.
#[derive(Debug, Clone)]
pub struct ReqwestTransport {
    client: reqwest::Client,
}

impl ReqwestTransport {
    pub fn new() -> Result<Self, TransportError> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|err| TransportError::Network {
                retryable: false,
                message: format!("failed to build HTTP client: {err}"),
            })?;
        Ok(Self { client })
    }
}

impl HttpTransport for ReqwestTransport {
    fn send(&self, request: HttpRequest) -> BoxFuture<'_, Result<HttpResponse, TransportError>> {
        Box::pin(async move {
            let method = reqwest::Method::from_bytes(request.method.as_bytes()).map_err(|err| {
                TransportError::Network {
                    retryable: false,
                    message: format!("invalid HTTP method '{}': {err}", request.method),
                }
            })?;

            let mut builder = self
                .client
                .request(method, &request.url)
                .timeout(request.timeout)
                .body(request.body);

            for (name, value) in &request.headers {
                builder = builder.header(name.as_str(), value.as_str());
            }

            let response = builder.send().await.map_err(|err| {
                if err.is_timeout() {
                    TransportError::Timeout(err.to_string())
                } else {
                    TransportError::Network {
                        retryable: err.is_connect() || err.is_request(),
                        message: err.to_string(),
                    }
                }
            })?;

            let status = response.status().as_u16();
            if (300..400).contains(&status) {
                return Err(TransportError::Network {
                    retryable: false,
                    message: format!(
                        "refusing HTTP {status} redirect response to prevent cross-origin credential leakage"
                    ),
                });
            }
            let mut headers = BTreeMap::new();
            for (k, v) in response.headers() {
                if let Ok(val) = v.to_str() {
                    headers.insert(k.as_str().to_ascii_lowercase(), val.to_string());
                }
            }

            if let Some(len) = response.content_length()
                && len > MAX_TRANSPORT_RESPONSE_BYTES as u64
            {
                return Err(TransportError::Network {
                    retryable: false,
                    message: format!(
                        "HTTP response Content-Length ({len} bytes) exceeds {MAX_TRANSPORT_RESPONSE_BYTES}-byte limit"
                    ),
                });
            }

            let mut response = response;
            let mut body = Vec::new();
            while let Some(chunk) =
                response
                    .chunk()
                    .await
                    .map_err(|err| TransportError::Network {
                        retryable: false,
                        message: format!("failed reading HTTP response body: {err}"),
                    })?
            {
                if body.len().saturating_add(chunk.len()) > MAX_TRANSPORT_RESPONSE_BYTES {
                    return Err(TransportError::Network {
                        retryable: false,
                        message: format!(
                            "HTTP response body exceeded {MAX_TRANSPORT_RESPONSE_BYTES}-byte limit"
                        ),
                    });
                }
                body.extend_from_slice(&chunk);
            }

            Ok(HttpResponse {
                status,
                headers,
                body,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openai_policy_accepts_official_and_localhost_only() {
        let policy = EndpointPolicy::openai_official();
        assert!(
            policy
                .validate("https://api.openai.com/v1/responses")
                .is_ok()
        );
        assert!(
            policy
                .validate("http://127.0.0.1:8787/v1/responses")
                .is_ok()
        );
        assert!(policy.validate("http://[::1]:8787/v1/responses").is_ok());

        assert!(
            policy
                .validate("http://api.openai.com/v1/responses")
                .is_err()
        );
        assert!(
            policy
                .validate("https://api.openai.com/v1/chat/completions")
                .is_err()
        );
        assert!(
            policy
                .validate("https://evil.example.com/v1/responses")
                .is_err()
        );
        assert!(
            policy
                .validate("https://user:pass@api.openai.com/v1/responses")
                .is_err()
        );
        assert!(
            policy
                .validate("https://api.openai.com/v1/responses?x=1")
                .is_err()
        );
        assert!(
            policy
                .validate("https://api.openai.com/v1/responses#frag")
                .is_err()
        );
    }

    #[test]
    fn gemini_policy_accepts_official_and_localhost_only() {
        let policy = EndpointPolicy::gemini_official();
        assert!(
            policy
                .validate(
                    "https://generativelanguage.googleapis.com/v1beta/models/gemini-4-carbon:generateContent"
                )
                .is_ok()
        );
        assert!(
            policy
                .validate("http://127.0.0.1:8787/v1beta/models/gemini-4-carbon:generateContent")
                .is_ok()
        );
        assert!(
            policy
                .validate("http://[::1]:8787/v1beta/models/gemini-4-carbon:generateContent")
                .is_ok()
        );

        // Reject query params (?key=...), fragments, embedded credentials, wrong scheme/host/path.
        assert!(
            policy
                .validate(
                    "https://generativelanguage.googleapis.com/v1beta/models/gemini-4-carbon:generateContent?key=secret"
                )
                .is_err()
        );
        assert!(
            policy
                .validate(
                    "https://generativelanguage.googleapis.com/v1beta/models/gemini-4-carbon:generateContent#frag"
                )
                .is_err()
        );
        assert!(
            policy
                .validate(
                    "https://user:pass@generativelanguage.googleapis.com/v1beta/models/gemini-4-carbon:generateContent"
                )
                .is_err()
        );
        assert!(
            policy
                .validate(
                    "http://generativelanguage.googleapis.com/v1beta/models/gemini-4-carbon:generateContent"
                )
                .is_err()
        );
        assert!(
            policy
                .validate("https://generativelanguage.googleapis.com/v1/models/gemini-4-carbon")
                .is_err()
        );
        assert!(
            policy
                .validate("https://evil.example.com/v1beta/models/gemini-4-carbon:generateContent")
                .is_err()
        );
    }

    #[test]
    fn suffix_policy_enforces_domain_boundary() {
        let policy = EndpointPolicy::https_domain_suffixes(["acme.example"]);
        assert!(policy.validate("https://acme.example/api/turn").is_ok());
        assert!(policy.validate("https://gw.acme.example/api/turn").is_ok());
        assert!(policy.validate("https://notacme.example/api/turn").is_err());
        assert!(policy.validate("http://gw.acme.example/api/turn").is_err());
        assert!(policy.validate("http://localhost:8080/api/turn").is_err());
    }
}
