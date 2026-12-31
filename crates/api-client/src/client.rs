//! Blocking client for `/api/v1` and package routes used by `onepack` (ADR-015).
//!
//! Retries happen only on idempotent requests (`GET`, `PUT`, `DELETE`) and on
//! transient failures: connection, `429`, `502`, `503`, and `504`. Errors never include the
//! token.

use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::Serialize;
use serde::de::DeserializeOwned;
use ureq::http::{Method, Request};
use ureq::tls::{PemItem, RootCerts, TlsConfig};
use ureq::{Agent, SendBody};

use crate::{Capabilities, ErrorDetail, Page};

const RETRIES: u32 = 3;
const MAX_RETRY_WAIT: Duration = Duration::from_secs(10);
const MULTIPART_BOUNDARY: &str = "onepack-cli-boundary-8b1c2f";

#[derive(Debug, Clone)]
pub struct ClientConfig {
    /// Public server URL (without `/api/v1`).
    pub base_url: String,
    pub token: Option<String>,
    pub timeout: Duration,
    /// Extra CA in PEM format, for servers with certificates from a private CA.
    pub ca_cert_pem: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportKind {
    Dns,
    Connect,
    Tls,
    Timeout,
    Other,
}

#[derive(Debug)]
pub enum ClientError {
    /// The server responded with an error.
    Api {
        status: u16,
        detail: ErrorDetail,
    },
    /// No response was obtained.
    Transport {
        kind: TransportKind,
        message: String,
    },
    /// The response does not have the expected format (e.g. it is not an onepack server).
    InvalidResponse(String),
    Config(String),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Api { status, detail } => {
                write!(f, "{}: {} (HTTP {status})", detail.code, detail.message)
            }
            Self::Transport { message, .. } => f.write_str(message),
            Self::InvalidResponse(m) => write!(f, "unexpected response from the server: {m}"),
            Self::Config(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for ClientError {}

impl ClientError {
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Api { status, .. } => Some(*status),
            _ => None,
        }
    }

    pub fn code(&self) -> Option<&str> {
        match self {
            Self::Api { detail, .. } => Some(&detail.code),
            _ => None,
        }
    }
}

/// Uninterpreted response, for the NuGet routes.
#[derive(Debug, Clone)]
pub struct RawResponse {
    pub status: u16,
    pub body: Vec<u8>,
    pub request_id: Option<String>,
}

impl RawResponse {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

#[derive(Clone, Copy)]
enum Auth {
    Bearer,
    NuGetApiKey,
    Basic,
    PyPi,
}

pub struct Client {
    base: String,
    token: Option<String>,
    agent: Agent,
}

impl Client {
    pub fn new(config: ClientConfig) -> Result<Self, ClientError> {
        let base = config.base_url.trim_end_matches('/').to_owned();
        if !(base.starts_with("http://") || base.starts_with("https://")) {
            return Err(ClientError::Config(format!(
                "invalid URL {base:?}: it must start with https:// or http://"
            )));
        }
        let root_certs = match &config.ca_cert_pem {
            None => RootCerts::PlatformVerifier,
            Some(pem) => {
                let certs: Vec<_> = ureq::tls::parse_pem(pem)
                    .filter_map(|item| match item {
                        Ok(PemItem::Certificate(c)) => Some(c),
                        _ => None,
                    })
                    .collect();
                if certs.is_empty() {
                    return Err(ClientError::Config(
                        "the CA file contains no PEM certificates".into(),
                    ));
                }
                RootCerts::new_with_certs(&certs)
            }
        };
        let agent: Agent = Agent::config_builder()
            .timeout_global(Some(config.timeout))
            .http_status_as_error(false)
            .user_agent(format!("onepack/{}", env!("CARGO_PKG_VERSION")))
            .tls_config(TlsConfig::builder().root_certs(root_certs).build())
            .build()
            .into();
        Ok(Self {
            base,
            token: config.token,
            agent,
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base
    }

    fn token(&self) -> Result<&str, ClientError> {
        self.token.as_deref().ok_or_else(|| ClientError::Api {
            status: 401,
            detail: ErrorDetail {
                code: "AUTH_REQUIRED".into(),
                message: "there is no credential for this context".into(),
                action: Some("run `onepack login` or set the --token-env variable".into()),
                request_id: None,
            },
        })
    }

    fn send(
        &self,
        method: Method,
        url: &str,
        auth: Auth,
        body: Option<(&str, &[u8])>,
        retry: bool,
    ) -> Result<RawResponse, ClientError> {
        let token = self.token()?;
        let idempotent = retry && matches!(method, Method::GET | Method::PUT | Method::DELETE);
        let mut attempt = 0;
        loop {
            attempt += 1;
            let mut req = Request::builder().method(method.clone()).uri(url);
            req = match auth {
                Auth::Bearer => req.header("Authorization", format!("Bearer {token}")),
                Auth::NuGetApiKey => req.header("X-NuGet-ApiKey", token),
                Auth::PyPi => req
                    .header("Accept", "application/vnd.pypi.simple.v1+json")
                    .header(
                        "Authorization",
                        format!("Basic {}", STANDARD.encode(format!("__token__:{token}"))),
                    ),
                Auth::Basic => req.header(
                    "Authorization",
                    format!("Basic {}", STANDARD.encode(format!("onepack:{token}"))),
                ),
            };
            let result = match body {
                Some((content_type, bytes)) => self.agent.run(
                    req.header("Content-Type", content_type)
                        .body(bytes)
                        .map_err(|e| ClientError::Config(e.to_string()))?,
                ),
                None => {
                    let req = req
                        .body(SendBody::none())
                        .map_err(|e| ClientError::Config(e.to_string()))?;
                    let req = if matches!(auth, Auth::PyPi) {
                        self.agent.configure_request(req).max_redirects(0).build()
                    } else {
                        req
                    };
                    self.agent.run(req)
                }
            };
            let retry_wait = match result {
                Ok(mut res) => {
                    let status = res.status().as_u16();
                    let header = |name: &str| {
                        res.headers()
                            .get(name)
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned)
                    };
                    let request_id = header("x-request-id");
                    let retry_after = header("retry-after").and_then(|v| v.parse::<u64>().ok());
                    let transient = matches!(status, 429 | 502 | 503 | 504);
                    if idempotent && transient && attempt < RETRIES {
                        Duration::from_secs(retry_after.unwrap_or(attempt as u64))
                    } else {
                        let body = res.body_mut().read_to_vec().map_err(transport)?;
                        return Ok(RawResponse {
                            status,
                            body,
                            request_id,
                        });
                    }
                }
                Err(e) => {
                    let e = transport(e);
                    let retryable = matches!(
                        e,
                        ClientError::Transport {
                            kind: TransportKind::Connect | TransportKind::Timeout,
                            ..
                        }
                    );
                    if idempotent && retryable && attempt < RETRIES {
                        Duration::from_secs(attempt as u64)
                    } else {
                        return Err(e);
                    }
                }
            };
            std::thread::sleep(retry_wait.min(MAX_RETRY_WAIT));
        }
    }

    fn api<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
    ) -> Result<T, ClientError> {
        let url = format!("{}/api/v1{path}", self.base);
        let res = self.send(
            method,
            &url,
            Auth::Bearer,
            body.as_deref().map(|b| ("application/json", b)),
            true,
        )?;
        if !(200..300).contains(&res.status) {
            return Err(api_error(&res));
        }
        let body = if res.body.is_empty() {
            b"null".as_slice()
        } else {
            &res.body
        };
        serde_json::from_slice(body).map_err(|e| ClientError::InvalidResponse(e.to_string()))
    }

    pub fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T, ClientError> {
        self.api(Method::GET, path, None)
    }

    pub fn post<B: Serialize, T: DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T, ClientError> {
        self.api(Method::POST, path, Some(to_json(body)?))
    }

    pub fn put<B: Serialize, T: DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T, ClientError> {
        self.api(Method::PUT, path, Some(to_json(body)?))
    }

    pub fn patch<B: Serialize, T: DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T, ClientError> {
        self.api(Method::PATCH, path, Some(to_json(body)?))
    }

    pub fn delete<T: DeserializeOwned>(&self, path: &str) -> Result<T, ClientError> {
        self.api(Method::DELETE, path, None)
    }

    /// Walks every page of a listing. `path` may already carry parameters.
    pub fn list_all<T: DeserializeOwned>(&self, path: &str) -> Result<Vec<T>, ClientError> {
        let separator = if path.contains('?') { '&' } else { '?' };
        let mut items = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let url = match &cursor {
                Some(c) => format!("{path}{separator}cursor={}", encode_query(c)),
                None => path.to_owned(),
            };
            let page: Page<T> = self.get(&url)?;
            items.extend(page.items);
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => return Ok(items),
            }
        }
    }

    /// Server capabilities. A server older than Phase 6 does not have the endpoint: it is
    /// treated as one without administrative capabilities.
    pub fn capabilities(&self) -> Result<Capabilities, ClientError> {
        match self.get::<Capabilities>("/capabilities") {
            Err(ClientError::Api { status: 404, .. }) => Ok(Capabilities {
                server_version: "unknown".into(),
                api_version: 1,
                capabilities: Vec::new(),
            }),
            other => other,
        }
    }

    /// Check the authenticated Simple API root. Never follow links from the
    /// index or include project names, proxy errors or response bodies in diagnostics.
    pub fn pypi_index(&self, feed: &str) -> Result<(), ClientError> {
        #[derive(serde::Deserialize)]
        struct Index {
            meta: Meta,
            #[serde(rename = "projects")]
            _projects: Vec<serde::de::IgnoredAny>,
        }
        #[derive(serde::Deserialize)]
        struct Meta {
            #[serde(rename = "api-version")]
            version: String,
        }
        let url = format!("{}/pypi/{}/simple/", self.base, encode_query(feed));
        let reply = self.send(Method::GET, &url, Auth::PyPi, None, true)?;
        if reply.status == 200 {
            if let Ok(index) = serde_json::from_slice::<Index>(&reply.body)
                && index.meta.version.strip_prefix("1.").is_some_and(|minor| {
                    !minor.is_empty() && minor.bytes().all(|b| b.is_ascii_digit())
                })
            {
                return Ok(());
            }
            return Err(ClientError::InvalidResponse(
                "expected a PyPI Simple API v1 JSON index".into(),
            ));
        }
        let (code, message, action) = match reply.status {
            401 => (
                "AUTH_REQUIRED",
                "PyPI rejected the credential",
                "renew the token and check Basic authentication at the proxy",
            ),
            403 => (
                "AUTH_SCOPE_MISSING",
                "PyPI access was denied",
                "request read access to the Python feed",
            ),
            _ => (
                "PYPI_INDEX_UNAVAILABLE",
                "the private Python index is unavailable",
                "check the PyPI path, proxy and feed permissions",
            ),
        };
        Err(ClientError::Api {
            status: reply.status,
            detail: ErrorDetail {
                code: code.into(),
                message: message.into(),
                action: Some(action.into()),
                request_id: None,
            },
        })
    }

    /// Probe only the configured origin, never a URL read from a project file.
    /// npm's error body can contain arbitrary proxy text. Do not echo it.
    pub fn npm_whoami(&self, feed: &str) -> Result<String, ClientError> {
        #[derive(serde::Deserialize)]
        struct Identity {
            username: String,
        }
        let url = format!("{}/npm/{}/-/whoami", self.base, encode_query(feed));
        let reply = self.send(Method::GET, &url, Auth::Bearer, None, true)?;
        if reply.status != 200 {
            let (code, message) = match reply.status {
                401 => ("AUTH_REQUIRED", "npm rejected the credential"),
                403 => (
                    "AUTH_SCOPE_MISSING",
                    "access to the npm registry was denied",
                ),
                _ => (
                    "NPM_REGISTRY_UNAVAILABLE",
                    "the npm identity endpoint did not respond successfully",
                ),
            };
            return Err(ClientError::Api {
                status: reply.status,
                detail: ErrorDetail {
                    code: code.into(),
                    message: message.into(),
                    action: Some(
                        "check the npm route, reverse proxy and registry credential".into(),
                    ),
                    request_id: reply.request_id,
                },
            });
        }
        serde_json::from_slice::<Identity>(&reply.body)
            .map(|id| id.username)
            .map_err(|_| ClientError::InvalidResponse("invalid npm identity response".into()))
    }

    /// Publishes a `.nupkg` through `PackagePublish` (the same route as `dotnet nuget push`).
    /// It is not retried: a retry after an unconfirmed success would return `409`.
    pub fn nuget_push(&self, feed: &str, nupkg: &[u8]) -> Result<RawResponse, ClientError> {
        let mut body = format!(
            "--{MULTIPART_BOUNDARY}\r\nContent-Disposition: form-data; name=\"package\"; filename=\"package.nupkg\"\r\nContent-Type: application/octet-stream\r\n\r\n"
        )
        .into_bytes();
        body.extend_from_slice(nupkg);
        body.extend_from_slice(format!("\r\n--{MULTIPART_BOUNDARY}--\r\n").as_bytes());
        let content_type = format!("multipart/form-data; boundary={MULTIPART_BOUNDARY}");
        self.send(
            Method::PUT,
            &format!("{}/nuget/{feed}/v2/package", self.base),
            Auth::NuGetApiKey,
            Some((&content_type, &body)),
            false,
        )
    }

    /// Authenticated `GET` as a NuGet client would perform it (Basic with the token).
    pub fn nuget_get(&self, url: &str) -> Result<RawResponse, ClientError> {
        self.send(Method::GET, url, Auth::Basic, None, true)
    }

    /// `GET` without credentials: useful to identify the server (e.g. in `doctor`).
    pub fn probe(&self, url: &str) -> Result<RawResponse, ClientError> {
        let res = self
            .agent
            .run(
                Request::builder()
                    .method(Method::GET)
                    .uri(url)
                    .body(SendBody::none())
                    .map_err(|e| ClientError::Config(e.to_string()))?,
            )
            .map_err(transport);
        let mut res = res?;
        let request_id = res
            .headers()
            .get("x-request-id")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        Ok(RawResponse {
            status: res.status().as_u16(),
            body: res.body_mut().read_to_vec().map_err(transport)?,
            request_id,
        })
    }
}

fn to_json<B: Serialize>(body: &B) -> Result<Vec<u8>, ClientError> {
    serde_json::to_vec(body).map_err(|e| ClientError::Config(e.to_string()))
}

/// Interprets an error: JSON from `/api/v1` or `CODE: message` text from the NuGet routes.
pub fn api_error(res: &RawResponse) -> ClientError {
    let detail = serde_json::from_slice::<crate::ErrorBody>(&res.body)
        .map(|b| b.error)
        .unwrap_or_else(|_| {
            let text = res.text();
            let (code, message) = match text.split_once(": ") {
                Some((code, message))
                    if !code.is_empty()
                        && code.chars().all(|c| c.is_ascii_uppercase() || c == '_') =>
                {
                    (code.to_owned(), message.trim().to_owned())
                }
                _ => (
                    match res.status {
                        401 => "AUTH_REQUIRED",
                        403 => "FORBIDDEN",
                        404 => "NOT_FOUND",
                        _ => "HTTP_ERROR",
                    }
                    .to_owned(),
                    if text.trim().is_empty() {
                        format!("HTTP {}", res.status)
                    } else {
                        text.trim().to_owned()
                    },
                ),
            };
            ErrorDetail {
                code,
                message,
                action: None,
                request_id: None,
            }
        });
    let mut detail = detail;
    if detail.request_id.is_none() {
        detail.request_id = res.request_id.clone();
    }
    ClientError::Api {
        status: res.status,
        detail,
    }
}

fn transport(e: ureq::Error) -> ClientError {
    let message = e.to_string();
    let kind = match &e {
        ureq::Error::HostNotFound => TransportKind::Dns,
        ureq::Error::ConnectionFailed => TransportKind::Connect,
        ureq::Error::Timeout(_) => TransportKind::Timeout,
        ureq::Error::Tls(_) | ureq::Error::Pem(_) => TransportKind::Tls,
        ureq::Error::Io(io) => match io.kind() {
            std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::NotConnected => TransportKind::Connect,
            std::io::ErrorKind::TimedOut => TransportKind::Timeout,
            _ if message.to_lowercase().contains("certificate")
                || message.to_lowercase().contains("tls") =>
            {
                TransportKind::Tls
            }
            _ => TransportKind::Other,
        },
        _ => TransportKind::Other,
    };
    ClientError::Transport { kind, message }
}

/// Escapes a value for the query string.
pub fn encode_query(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(status: u16, body: &str) -> RawResponse {
        RawResponse {
            status,
            body: body.as_bytes().to_vec(),
            request_id: Some("r1".into()),
        }
    }

    #[test]
    fn parses_api_and_nuget_errors() {
        let e = api_error(&raw(
            403,
            r#"{"error":{"code":"AUTH_SCOPE_MISSING","message":"m","action":"a"}}"#,
        ));
        assert_eq!(e.code(), Some("AUTH_SCOPE_MISSING"));
        let ClientError::Api { detail, .. } = e else {
            panic!()
        };
        assert_eq!(detail.request_id.as_deref(), Some("r1"));

        let e = api_error(&raw(409, "PACKAGE_VERSION_EXISTS: A@1.0.0 already exists"));
        assert_eq!(e.code(), Some("PACKAGE_VERSION_EXISTS"));
        assert_eq!(api_error(&raw(404, "")).code(), Some("NOT_FOUND"));
        assert_eq!(api_error(&raw(500, "boom")).code(), Some("HTTP_ERROR"));
    }

    #[test]
    fn rejects_urls_without_scheme() {
        let config = ClientConfig {
            base_url: "packages.example.com".into(),
            token: None,
            timeout: Duration::from_secs(1),
            ca_cert_pem: None,
        };
        assert!(matches!(Client::new(config), Err(ClientError::Config(_))));
    }

    #[test]
    fn query_encoding() {
        assert_eq!(encode_query("a b/c=d"), "a%20b%2Fc%3Dd");
    }
}
