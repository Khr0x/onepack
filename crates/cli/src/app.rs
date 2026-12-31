//! Common state for a run: global options, context, credential, and HTTP client.

use std::cell::OnceCell;
use std::path::PathBuf;
use std::time::Duration;

use onepack_api_client::client::{Client, ClientConfig};
use onepack_api_client::{Capabilities, Feed};
use onepack_core::FeedName;
use url::{Host, Url};

use crate::config::{Config, Context};
use crate::credentials::{self, Credential};
use crate::error::{CliError, CliResult, exit};
use crate::output::Out;

/// Global options (see `main.rs`).
#[derive(Debug, Clone)]
pub struct Global {
    pub context: Option<String>,
    pub url: Option<String>,
    pub token_env: Option<String>,
    pub timeout: Option<u64>,
    pub ca_cert: Option<PathBuf>,
}

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

pub struct App {
    pub global: Global,
    pub out: Out,
    pub config: Config,
    capabilities: OnceCell<Capabilities>,
}

/// Resolved context: name (if it comes from the configuration) and target.
#[derive(Debug, Clone)]
pub struct Target {
    pub name: Option<String>,
    pub url: String,
    pub ca_cert: Option<PathBuf>,
}

impl App {
    pub fn new(global: Global, out: Out) -> CliResult<Self> {
        Ok(Self {
            global,
            out,
            config: Config::load()?,
            capabilities: OnceCell::new(),
        })
    }

    /// `--url` takes precedence over the context (useful in pipelines without configuration).
    pub fn target(&self) -> CliResult<Target> {
        if let Some(url) = &self.global.url {
            return Ok(Target {
                name: None,
                url: url.trim_end_matches('/').to_owned(),
                ca_cert: self.global.ca_cert.clone(),
            });
        }
        let (name, Context { url, ca_cert }) =
            self.config.resolve(self.global.context.as_deref())?;
        Ok(Target {
            name: Some(name),
            url,
            ca_cert: self.global.ca_cert.clone().or(ca_cert),
        })
    }

    pub fn credential(&self, target: &Target) -> CliResult<Option<Credential>> {
        credentials::resolve(target.name.as_deref(), self.global.token_env.as_deref())
    }

    pub fn client_for(
        &self,
        target: &Target,
        token: Option<String>,
        default_timeout: Duration,
    ) -> CliResult<Client> {
        let ca_cert_pem = match &target.ca_cert {
            Some(path) => Some(
                std::fs::read(path).map_err(|e| CliError::io(&path.display().to_string(), &e))?,
            ),
            None => None,
        };
        Ok(Client::new(ClientConfig {
            base_url: target.url.clone(),
            token,
            timeout: self
                .global
                .timeout
                .map_or(default_timeout, Duration::from_secs),
            ca_cert_pem,
        })?)
    }

    /// Client authenticated with the context credential.
    pub fn client_with_timeout(&self, default_timeout: Duration) -> CliResult<Client> {
        let target = self.target()?;
        let credential = self.credential(&target)?;
        self.client_for(&target, credential.map(|c| c.token), default_timeout)
    }

    pub fn client(&self) -> CliResult<Client> {
        self.client_with_timeout(DEFAULT_TIMEOUT)
    }

    /// Verify adapter availability and access before a native client is configured.
    pub fn registry_client(&self, feed: &str, format: &str, capability: &str) -> CliResult<Client> {
        let client = self.client()?;
        self.require(&client, capability)?;
        let details: Feed = client.get(&format!("/feeds/{}", seg(feed)))?;
        if details.format != format {
            return Err(CliError::new(
                exit::USAGE,
                "FEED_FORMAT_MISMATCH",
                format!("this command requires a feed with format {format}"),
            )
            .with_action(format!(
                "use `onepack feed list` to select a feed with format {format}"
            )));
        }
        Ok(client)
    }

    /// Fails with a clear error if the server does not offer the capability (N/N-1, ADR-015).
    pub fn require(&self, client: &Client, capability: &str) -> CliResult<()> {
        let caps = match self.capabilities.get() {
            Some(c) => c,
            None => {
                let c = client.capabilities()?;
                self.capabilities.get_or_init(|| c)
            }
        };
        if caps.supports(capability) {
            Ok(())
        } else {
            Err(CliError::new(
                exit::INCOMPATIBLE,
                "CAPABILITY_MISSING",
                format!(
                    "the server (version {}) does not offer the capability {capability:?} this command needs",
                    caps.server_version
                ),
            )
            .with_action("upgrade onepackd or use a CLI version that matches the server"))
        }
    }
}

/// Escapes a path segment.
pub fn seg(value: &str) -> String {
    onepack_api_client::client::encode_query(value)
}

/// Registry URLs enter native configuration files. Reject ambiguous syntax and
/// insecure destinations before resolving credentials or making a request.
pub fn registry_base(base: &str, feed: &str, error_code: &str) -> CliResult<Url> {
    FeedName::parse(feed).map_err(|_| CliError::usage("invalid feed name"))?;
    let invalid = || {
        CliError::new(
            exit::USAGE,
            error_code,
            "use an HTTPS registry base URL without credentials, query or fragment (HTTP is allowed on loopback)",
        )
    };
    let url = Url::parse(base).map_err(|_| invalid())?;
    let local = match url.host() {
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        Some(Host::Domain("localhost")) => true,
        _ => false,
    };
    if !(url.scheme() == "https" || url.scheme() == "http" && local)
        || url.host().is_none()
        || base.contains(['@', '?', '#', '\\', '$', ';', '%', '='])
        || base.chars().any(|c| c.is_whitespace() || c.is_control())
        || base.split('/').any(|s| matches!(s, "." | ".."))
    {
        return Err(invalid());
    }
    Ok(url)
}
