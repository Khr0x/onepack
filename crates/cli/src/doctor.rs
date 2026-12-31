//! `onepack doctor` (ADR-015): end-to-end diagnosis, as a product. Each
//! check reports a status, a stable code when it fails, and the action to take. It never
//! shows the token.

use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::time::Duration;

use onepack_api_client::client::{ClientError, TransportKind};
use onepack_api_client::{Feed, WhoAmI};
use serde::Serialize;

use crate::app::{App, DEFAULT_TIMEOUT, Target, seg};
use crate::credentials::{Source, token_id};
use crate::error::{CliError, CliResult, exit};
use crate::nuget::{feed_url, find_config_in};
use crate::nuget_config::Document;
use crate::{DoctorArgs, ScopeArg};
use crate::{npm, python};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Status {
    Ok,
    Warn,
    Fail,
    Skip,
}

#[derive(Debug, Serialize)]
struct Check {
    name: &'static str,
    status: Status,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<String>,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    action: Option<String>,
}

#[derive(Serialize)]
struct Report {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    context: Option<String>,
    url: Option<String>,
    checks: Vec<Check>,
}

struct Checks(Vec<Check>);

impl Checks {
    fn ok(&mut self, name: &'static str, message: impl Into<String>) {
        self.push(name, Status::Ok, None, message, None);
    }

    fn skip(&mut self, name: &'static str, message: impl Into<String>) {
        self.push(name, Status::Skip, None, message, None);
    }

    fn warn(&mut self, name: &'static str, code: &str, message: impl Into<String>, action: &str) {
        self.push(name, Status::Warn, Some(code), message, Some(action));
    }

    fn fail(&mut self, name: &'static str, code: &str, message: impl Into<String>, action: &str) {
        self.push(name, Status::Fail, Some(code), message, Some(action));
    }

    fn fail_with(&mut self, name: &'static str, e: CliError) {
        self.0.push(Check {
            name,
            status: Status::Fail,
            code: Some(e.code),
            message: e.message,
            action: e.action,
        });
    }

    fn push(
        &mut self,
        name: &'static str,
        status: Status,
        code: Option<&str>,
        message: impl Into<String>,
        action: Option<&str>,
    ) {
        self.0.push(Check {
            name,
            status,
            code: code.map(str::to_owned),
            message: message.into(),
            action: action.map(str::to_owned),
        });
    }
}

fn host_port(url: &str) -> Option<(String, u16)> {
    let (scheme, rest) = url.split_once("://")?;
    let authority = rest.split('/').next()?;
    let authority = authority.rsplit_once('@').map_or(authority, |(_, a)| a);
    let default = if scheme == "https" { 443 } else { 80 };
    if let Some(v6) = authority.strip_prefix('[') {
        let (host, after) = v6.split_once(']')?;
        let port = after
            .strip_prefix(':')
            .and_then(|p| p.parse().ok())
            .unwrap_or(default);
        return Some((host.to_owned(), port));
    }
    match authority.rsplit_once(':') {
        Some((host, port)) => Some((host.to_owned(), port.parse().ok()?)),
        None => Some((authority.to_owned(), default)),
    }
}

fn is_loopback(host: &str) -> bool {
    host == "localhost" || host.starts_with("127.") || host == "::1"
}

/// Searches for `NuGet.Config` in the current directory and its parents, as `dotnet` does.
fn locate_config(explicit: Option<PathBuf>) -> Option<PathBuf> {
    if explicit.is_some() {
        return explicit;
    }
    let mut dir = std::env::current_dir().ok()?;
    loop {
        if let Some(found) = find_config_in(&dir) {
            return Some(found);
        }
        if !dir.pop() {
            return None;
        }
    }
}

fn same_url(a: &str, b: &str) -> bool {
    a.trim_end_matches('/')
        .eq_ignore_ascii_case(b.trim_end_matches('/'))
}

pub fn run(app: &App, args: DoctorArgs) -> CliResult<i32> {
    let mut checks = Checks(Vec::new());
    let target = match app.target() {
        Ok(t) if t.url.contains(['@', '?', '#']) || t.url.contains(char::is_control) => {
            checks.fail(
                "url",
                "INVALID_URL",
                "unsafe registry URL",
                "use the server base URL without userinfo, query or fragment",
            );
            None
        }
        Ok(t) => {
            checks.ok(
                "context",
                match &t.name {
                    Some(n) => format!("context {n} -> {}", t.url),
                    None => format!("--url {}", t.url),
                },
            );
            Some(t)
        }
        Err(e) => {
            checks.fail_with("context", e);
            None
        }
    };
    if let Some(target) = &target {
        diagnose(app, &args, target, &mut checks);
    }

    let ok = !checks.0.iter().any(|c| c.status == Status::Fail);
    let report = Report {
        ok,
        context: target.as_ref().and_then(|t| t.name.clone()),
        url: target.as_ref().map(|t| t.url.clone()),
        checks: checks.0,
    };
    app.out.data(&report, || {
        let mut lines: Vec<String> = report
            .checks
            .iter()
            .map(|c| {
                let mark = match c.status {
                    Status::Ok => "ok  ",
                    Status::Warn => "WARN",
                    Status::Fail => "FAIL",
                    Status::Skip => "--  ",
                };
                let mut line = format!("[{mark}] {:<15} {}", c.name, c.message);
                if let Some(code) = &c.code {
                    line.push_str(&format!(" ({code})"));
                }
                if let Some(action) = &c.action {
                    line.push_str(&format!("\n       action: {action}"));
                }
                line
            })
            .collect();
        lines.push(if ok {
            "No failures.".to_owned()
        } else {
            "There are failures.".to_owned()
        });
        lines.join("\n")
    });
    Ok(if ok { exit::OK } else { exit::CHECKS_FAILED })
}

fn diagnose(app: &App, args: &DoctorArgs, target: &Target, checks: &mut Checks) {
    // --- Network ---
    let Some((host, port)) = host_port(&target.url) else {
        checks.fail(
            "url",
            "INVALID_URL",
            format!("invalid URL: {}", target.url),
            "fix the context URL with `onepack context add`",
        );
        return;
    };
    if let Some(feed) = args.feed.as_ref()
        && args.scope.is_some()
        && let Err(e) = npm::Registry::new(&target.url, feed, app.global.token_env.as_deref())
    {
        checks.fail_with("npm-config", e);
        return;
    }
    let addrs: Vec<_> = match (host.as_str(), port).to_socket_addrs() {
        Ok(a) => a.collect(),
        Err(e) => {
            checks.fail(
                "dns",
                "DNS_FAILED",
                format!("could not resolve {host}: {e}"),
                "check the server name and the DNS configuration",
            );
            return;
        }
    };
    checks.ok("dns", format!("{host} -> {} address(es)", addrs.len()));
    let timeout = app
        .global
        .timeout
        .map_or(DEFAULT_TIMEOUT, Duration::from_secs);
    match addrs
        .iter()
        .find_map(|a| TcpStream::connect_timeout(a, timeout.min(Duration::from_secs(10))).ok())
    {
        Some(_) => checks.ok("tcp", format!("connected to {host}:{port}")),
        None => {
            checks.fail(
                "tcp",
                "CONNECT_FAILED",
                format!("could not connect to {host}:{port}"),
                "check that onepackd is running and not blocked by a firewall",
            );
            return;
        }
    }

    // --- TLS (without credential) ---
    let anonymous = match app.client_for(target, None, timeout) {
        Ok(c) => c,
        Err(e) => {
            checks.fail_with("tls", e);
            return;
        }
    };
    let probe = anonymous.probe(&format!("{}/api/v1/capabilities", target.url));
    if target.url.starts_with("https://") {
        match &probe {
            Err(ClientError::Transport {
                kind: TransportKind::Tls,
                message,
            }) => {
                checks.fail(
                    "tls",
                    "TLS_FAILED",
                    message.clone(),
                    "check the server certificate; with a private CA use --ca-cert",
                );
                return;
            }
            Err(e) => {
                checks.fail_with("tls", CliError::from(clone_err(e)));
                return;
            }
            Ok(_) => checks.ok("tls", "valid certificate"),
        }
    } else if is_loopback(&host) {
        checks.ok("tls", "HTTP without TLS on loopback");
    } else {
        checks.warn(
            "tls",
            "PLAINTEXT_HTTP",
            "HTTP without TLS: the token travels in clear text",
            "use https:// (direct TLS or behind a reverse proxy)",
        );
    }

    // --- Credential ---
    let credential = match app.credential(target) {
        Ok(Some(c)) => {
            checks.ok(
                "credentials",
                format!(
                    "token opk_{}_… from {}",
                    token_id(&c.token).unwrap_or("?"),
                    c.source.describe()
                ),
            );
            c
        }
        Ok(None) => {
            checks.fail(
                "credentials",
                "AUTH_REQUIRED",
                "there is no token for this context",
                "run `onepack login` or use --token-env <VAR>",
            );
            return;
        }
        Err(e) => {
            checks.fail_with("credentials", e);
            return;
        }
    };
    let client = match app.client_for(target, Some(credential.token.clone()), timeout) {
        Ok(c) => c,
        Err(e) => {
            checks.fail_with("auth", e);
            return;
        }
    };
    let me: WhoAmI = match client.get("/whoami") {
        Ok(me) => me,
        Err(e) => {
            checks.fail_with("auth", e.into());
            return;
        }
    };
    let expires = me.token_expires_at.clone().unwrap_or_else(|| "?".into());
    checks.ok(
        "auth",
        format!(
            "{} ({}{}); the token expires {expires}",
            me.principal,
            me.kind,
            if me.administrator {
                ", administrator"
            } else {
                ""
            }
        ),
    );

    // --- Server ---
    let caps = match client.capabilities() {
        Ok(caps) => caps,
        Err(e) => {
            checks.fail_with("server", e.into());
            return;
        }
    };
    if caps.capabilities.is_empty() {
        checks.warn(
            "server",
            "CAPABILITY_MISSING",
            format!(
                "onepackd {} (API v{}) without the full administrative API",
                caps.server_version, caps.api_version
            ),
            "upgrade onepackd to use every CLI command",
        );
    } else {
        checks.ok(
            "server",
            format!(
                "onepackd {} (API v{}, {} capabilities)",
                caps.server_version,
                caps.api_version,
                caps.capabilities.len()
            ),
        );
    }

    let Some(feed) = &args.feed else {
        checks.skip("permissions", "no --feed");
        checks.skip("service-index", "no --feed");
        checks.skip("nuget-config", "no --feed");
        return;
    };

    // --- Permissions ---
    let role = if me.administrator {
        Some(ScopeArg::Maintain)
    } else {
        me.grants
            .iter()
            .find(|g| &g.feed == feed)
            .map(|g| match g.role.as_str() {
                "maintainer" => ScopeArg::Maintain,
                "publisher" => ScopeArg::Publish,
                _ => ScopeArg::Read,
            })
    };
    let scope_name = |s: ScopeArg| match s {
        ScopeArg::Read => "packages:read",
        ScopeArg::Publish => "packages:publish",
        ScopeArg::Maintain => "packages:maintain",
    };
    let role_for = |s: ScopeArg| match s {
        ScopeArg::Read => "reader",
        ScopeArg::Publish => "publisher",
        ScopeArg::Maintain => "maintainer",
    };
    match role {
        None => checks.fail(
            "permissions",
            "FEED_NOT_FOUND",
            format!(
                "{} has no access to feed {feed} (or it does not exist)",
                me.principal
            ),
            &format!(
                "ask an administrator to run: onepack grant add --principal {} --feed {feed} --role {}",
                me.principal,
                role_for(args.require)
            ),
        ),
        Some(have) if have < args.require => checks.fail(
            "permissions",
            "AUTH_SCOPE_MISSING",
            format!(
                "{} has {} on {feed}, but lacks {}",
                me.principal,
                scope_name(have),
                scope_name(args.require)
            ),
            &format!(
                "ask an administrator to run: onepack grant add --principal {} --feed {feed} --role {}",
                me.principal,
                role_for(args.require)
            ),
        ),
        Some(have) => checks.ok("permissions", format!("{} on {feed}", scope_name(have))),
    }

    if role.is_none() {
        return;
    }
    let details: Feed = match client.get(&format!("/feeds/{}", seg(feed))) {
        Ok(details) => details,
        Err(e) => {
            checks.fail_with("format", e.into());
            return;
        }
    };
    let format = &details.format;
    let available = caps.serves(format);
    if !available {
        checks.fail(
            "format",
            "CAPABILITY_MISSING",
            format!(
                "{feed} is a {format} feed, but the server does not advertise formats.{format}"
            ),
            "use a server with the corresponding package adapter",
        );
    } else {
        checks.ok("format", format!("{feed} uses {format}"));
    }
    if args.scope.is_some() && format != "npm" {
        checks.fail(
            "npm-config",
            "FEED_FORMAT_MISMATCH",
            "--scope requires an npm feed",
            "choose an npm feed or omit --scope",
        );
        return;
    }
    if available && format == "pypi" {
        match python::Registry::new(&target.url, feed) {
            Ok(registry) => {
                match client.pypi_index(feed) {
                    Ok(()) => checks.ok("pypi-index", "authenticated PyPI Simple API v1 index"),
                    Err(e) => checks.fail_with("pypi-index", e.into()),
                }
                python_config_checks(args, &registry, checks);
                if credential.source == Source::Keychain {
                    checks.warn(
                        "python-token",
                        "PYTHON_NATIVE_CREDENTIALS",
                        "pip and Twine do not read the Onepack keychain",
                        "supply a reader credential to pip and a publisher credential to Twine",
                    );
                }
            }
            Err(e) => checks.fail_with("python-config", e),
        }
    }
    if available && format == "npm" {
        match npm::Registry::new(&target.url, feed, app.global.token_env.as_deref()) {
            Ok(registry) => {
                match client.npm_whoami(feed) {
                    Ok(name) if name == me.principal => checks.ok(
                        "npm-whoami",
                        "npm and the administrative API confirmed the same principal",
                    ),
                    Ok(_) => checks.fail(
                        "npm-whoami",
                        "NPM_IDENTITY_MISMATCH",
                        "the two endpoints returned different principals",
                        "check the registry and proxy routing",
                    ),
                    Err(e) => checks.fail_with("npm-whoami", e.into()),
                }
                npm_config_checks(args, &registry, checks);
                if credential.source == Source::Keychain {
                    checks.warn(
                        "npm-token",
                        "NPM_TOKEN_ENV_MISSING",
                        "native npm cannot access the Onepack keychain",
                        "provide the feed token in ONEPACK_TOKEN when running npm",
                    );
                }
            }
            Err(e) => checks.fail_with("npm-config", e),
        }
    }
    if format != "nuget" || !available {
        checks.skip("service-index", "no active NuGet adapter for this feed");
        checks.skip("nuget-config", "no active NuGet adapter for this feed");
        return;
    }

    // --- Service index ---
    let index_url = feed_url(&target.url, feed);
    match client.nuget_get(&index_url) {
        Ok(res) if res.status == 200 => {
            let index: serde_json::Value = serde_json::from_slice(&res.body).unwrap_or_default();
            let ids: Vec<String> = index["resources"]
                .as_array()
                .map(|r| {
                    r.iter()
                        .filter_map(|x| x["@id"].as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let foreign: Vec<&String> = ids
                .iter()
                .filter(|id| !id.starts_with(&target.url))
                .collect();
            if ids.is_empty() {
                checks.fail(
                    "service-index",
                    "INVALID_SERVICE_INDEX",
                    "the service index advertises no resources",
                    "check that the URL points to onepackd",
                );
            } else if let Some(first) = foreign.first() {
                checks.fail(
                    "service-index",
                    "PUBLIC_URL_MISMATCH",
                    format!("the server advertises URLs with a different base ({first})"),
                    "make onepackd's --public-url match the context URL",
                );
            } else {
                checks.ok(
                    "service-index",
                    format!("{} resources at {index_url}", ids.len()),
                );
            }
        }
        Ok(res) => checks.fail_with(
            "service-index",
            onepack_api_client::client::api_error(&res).into(),
        ),
        Err(e) => checks.fail_with("service-index", e.into()),
    }

    // --- NuGet.Config ---
    nuget_config_checks(args.config.clone(), feed, &index_url, checks);
}

fn python_config_checks(args: &DoctorArgs, registry: &python::Registry, checks: &mut Checks) {
    let dir = args
        .config
        .as_deref()
        .unwrap_or(Path::new(python::DEFAULT_DIR));
    let action = "run `onepack python init --feed <feed>` with the intended --config directory";
    match registry.additions(dir) {
        Ok(files) if files.is_empty() => checks.ok(
            "python-config",
            "pip.conf and .pypirc match the selected feed",
        ),
        Ok(files) if files.len() == 2 && args.config.is_none() => checks.warn(
            "python-config",
            "PYTHON_CONFIG_MISSING",
            "no project configuration for pip or Twine",
            action,
        ),
        Ok(_) => checks.fail(
            "python-config",
            "PYTHON_CONFIG_MISSING",
            "the requested pip.conf or .pypirc is missing",
            action,
        ),
        Err(e) => checks.fail_with("python-config", e),
    }
    match registry.environment(dir) {
        Ok(()) => checks.ok(
            "python-sources",
            "no conflicting registry environment settings detected",
        ),
        Err(e) => checks.fail_with("python-sources", e),
    }
}

fn npm_config_checks(args: &DoctorArgs, registry: &npm::Registry, checks: &mut Checks) {
    let path = args.config.as_deref().unwrap_or(Path::new(".npmrc"));
    let action = "run `onepack npm init` with --scope or --default-registry in the project";
    match npm::read(path) {
        Ok(Some(contents)) => match registry.check(&contents, args.scope.as_deref()) {
            Ok(()) => checks.ok(
                "npm-config",
                "registry mapping and path-scoped token variable match the feed",
            ),
            Err(e) => checks.fail_with("npm-config", e),
        },
        Ok(None) if args.config.is_some() || args.scope.is_some() => checks.fail(
            "npm-config",
            "NPM_CONFIG_MISSING",
            "the requested npm configuration is missing",
            action,
        ),
        Ok(None) => checks.warn(
            "npm-config",
            "NPM_CONFIG_MISSING",
            "no .npmrc in the current directory",
            action,
        ),
        Err(e) => checks.fail_with("npm-config", e),
    }
}

fn nuget_config_checks(explicit: Option<PathBuf>, feed: &str, url: &str, checks: &mut Checks) {
    let init = format!("onepack nuget init --feed {feed} --pattern '<Prefix>.*'");
    let Some(path) = locate_config(explicit) else {
        checks.warn(
            "nuget-config",
            "NUGET_CONFIG_MISSING",
            "there is no NuGet.Config in this directory or its parents",
            &init,
        );
        return;
    };
    let doc = match read_doc(&path) {
        Ok(d) => d,
        Err(message) => {
            checks.fail(
                "nuget-config",
                "INVALID_NUGET_CONFIG",
                message,
                "fix the file's XML",
            );
            return;
        }
    };
    let Some((key, _)) = doc.sources().into_iter().find(|(_, v)| same_url(v, url)) else {
        checks.warn(
            "nuget-config",
            "SOURCE_MISSING",
            format!("{} does not declare {url}", path.display()),
            &init,
        );
        return;
    };
    checks.ok(
        "nuget-config",
        format!("source {key} in {}", path.display()),
    );
    if doc
        .cleartext_credentials()
        .iter()
        .any(|k| k.eq_ignore_ascii_case(&key))
    {
        checks.warn(
            "credentials-file",
            "CLEARTEXT_CREDENTIALS",
            format!(
                "{} stores the password for {key} in plain text",
                path.display()
            ),
            "delete it and use `onepack exec`, or NuGetPackageSourceCredentials_* in CI",
        );
    }
    match doc.mapping() {
        None => checks.warn(
            "source-mapping",
            "SOURCE_MAPPING_MISSING",
            "no packageSourceMapping: an internal package could be resolved from another source",
            &init,
        ),
        Some(mapping) => match mapping.iter().find(|(k, _)| k == &key) {
            Some((_, patterns)) if !patterns.is_empty() => {
                checks.ok("source-mapping", format!("{key}: {}", patterns.join(", ")));
            }
            _ => checks.warn(
                "source-mapping",
                "SOURCE_MAPPING_MISSING",
                format!("packageSourceMapping assigns no pattern to {key}"),
                &init,
            ),
        },
    }
}

fn read_doc(path: &Path) -> Result<Document, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    Document::parse(&text).map_err(|e| format!("{}: {e}", path.display()))
}

fn clone_err(e: &ClientError) -> ClientError {
    match e {
        ClientError::Api { status, detail } => ClientError::Api {
            status: *status,
            detail: detail.clone(),
        },
        ClientError::Transport { kind, message } => ClientError::Transport {
            kind: *kind,
            message: message.clone(),
        },
        ClientError::InvalidResponse(m) => ClientError::InvalidResponse(m.clone()),
        ClientError::Config(m) => ClientError::Config(m.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_host_and_port() {
        assert_eq!(
            host_port("https://packages.example.com/x"),
            Some(("packages.example.com".into(), 443))
        );
        assert_eq!(
            host_port("http://127.0.0.1:8080"),
            Some(("127.0.0.1".into(), 8080))
        );
        assert_eq!(host_port("http://[::1]:9000/"), Some(("::1".into(), 9000)));
        assert_eq!(host_port("nothing"), None);
    }
}
