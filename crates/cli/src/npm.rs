//! Configure project npmrc files without expanding environment variables.
//! Existing lines are never included in previews or diagnostics.
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use clap::Subcommand;
use onepack_api_client::{WhoAmI, capability};
use serde::Serialize;

use crate::app::App;
use crate::credentials::TOKEN_ENV;
use crate::error::{CliError, CliResult, exit};

#[derive(Subcommand)]
pub enum NpmCommand {
    /// Add explicit registry mappings and a token variable to a project .npmrc.
    Init {
        /// Private npm feed on the selected server.
        #[arg(long)]
        feed: String,
        /// Map only this scope (e.g. @acme). Repeat for multiple scopes.
        #[arg(long = "scope", value_name = "SCOPE", required_unless_present = "default_registry", value_parser = scope)]
        scopes: Vec<String>,
        /// Use this feed for all packages without a scope override.
        #[arg(long)]
        default_registry: bool,
        /// Project file to update.
        #[arg(long, default_value = ".npmrc")]
        config: PathBuf,
        /// Show additions without writing.
        #[arg(long)]
        dry_run: bool,
        /// Confirm the additions without prompting.
        #[arg(long)]
        yes: bool,
    },
}

pub fn scope(s: &str) -> Result<String, String> {
    if s.strip_prefix('@').is_some_and(|name| {
        !name.is_empty()
            && name.len() <= 211
            && !name.starts_with(['.', '_'])
            && name
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"._-".contains(&c))
    }) {
        Ok(s.into())
    } else {
        Err("expected a lowercase npm scope such as @acme".into())
    }
}

#[derive(Serialize)]
struct Changes {
    path: PathBuf,
    registry: String,
    token_env: String,
    additions: Vec<String>,
    created: bool,
    changed: bool,
    written: bool,
}

pub struct Registry {
    pub url: String,
    auth_key: String,
    variable: String,
}

fn invalid_config() -> CliError {
    CliError::new(
        exit::USAGE,
        "INVALID_NPM_CONFIG",
        "the npm configuration contains ambiguous or conflicting settings",
    )
    .with_action("review the registry and authentication entries in .npmrc, or use --config with a separate file")
}

fn unsafe_credentials() -> CliError {
    CliError::new(
        exit::USAGE,
        "NPM_CREDENTIAL_UNSAFE",
        "found an inline or unscoped credential, or a token variable shared with another destination",
    )
    .with_action("remove literal secrets, rotate exposed tokens and use a dedicated --token-env variable per registry")
}

fn valid_variable(name: &str) -> bool {
    !name.starts_with("opk_")
        && name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}
fn placeholder(s: &str) -> Option<&str> {
    s.strip_prefix("${")?
        .strip_suffix('}')
        .filter(|v| valid_variable(v))
}

impl Registry {
    pub fn new(base: &str, feed: &str, variable: Option<&str>) -> CliResult<Self> {
        let variable = variable.unwrap_or(TOKEN_ENV);
        if !valid_variable(variable) {
            return Err(CliError::usage(
                "--token-env expects an environment variable name",
            ));
        }
        let url = crate::app::registry_base(base, feed, "INVALID_NPM_URL")?;
        let registry = format!("{}/npm/{feed}/", url.as_str().trim_end_matches('/'));
        let auth_key = format!("{}:_authToken", &registry[url.scheme().len() + 1..]);
        Ok(Self {
            url: registry,
            auth_key,
            variable: variable.into(),
        })
    }

    /// Return only absent entries. Never guess precedence for duplicate keys.
    pub fn additions(
        &self,
        old: &str,
        scopes: &[String],
        default_registry: bool,
    ) -> CliResult<Vec<String>> {
        let var = format!("${{{}}}", self.variable);
        let mut values = BTreeMap::new();
        for line in old.trim_start_matches('\u{feff}').lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with(['#', ';']) {
                continue;
            }
            let (key, value) = line.split_once('=').ok_or_else(invalid_config)?;
            let key = key.trim();
            let value = value.trim();
            if key.is_empty()
                || key.contains(['"', '\'', '\\', '$'])
                || key.contains(char::is_whitespace)
            {
                return Err(invalid_config());
            }
            let field = key.rsplit(':').next().unwrap_or(key);
            if field.ends_with("[]")
                && matches!(
                    field.trim_end_matches("[]").to_ascii_lowercase().as_str(),
                    "registry" | "_auth" | "_authtoken" | "_password" | "password"
                )
            {
                return Err(invalid_config());
            }
            if matches!(
                field.to_ascii_lowercase().as_str(),
                "_auth" | "_authtoken" | "_password" | "password"
            ) && (!key.starts_with("//") || placeholder(value).is_none())
            {
                return Err(unsafe_credentials());
            }
            if key != self.auth_key && value.contains(&var) {
                return Err(unsafe_credentials());
            }
            if field.eq_ignore_ascii_case("registry")
                && (field != "registry" || value.contains('@'))
            {
                return Err(invalid_config());
            }
            if (field == "registry" || key == self.auth_key) && values.insert(key, value).is_some()
            {
                return Err(invalid_config());
            }
        }
        let mut additions = Vec::new();
        let mut keys = std::collections::BTreeSet::new();
        if default_registry {
            keys.insert("registry".to_owned());
        }
        for name in scopes {
            keys.insert(format!("{name}:registry"));
        }
        for key in keys {
            match values.get(key.as_str()) {
                None => additions.push(format!("{key}={}", self.url)),
                Some(value) if value.trim_end_matches('/') == self.url.trim_end_matches('/') => {}
                Some(_) => return Err(invalid_config()),
            }
        }
        match values.get(self.auth_key.as_str()) {
            None => additions.push(format!("{}={var}", self.auth_key)),
            Some(value) if **value == var => {}
            Some(_) => return Err(invalid_config()),
        }
        Ok(additions)
    }

    pub fn check(&self, old: &str, requested: Option<&str>) -> CliResult<()> {
        let scopes: Vec<String> = requested.into_iter().map(str::to_owned).collect();
        let additions = self.additions(old, &scopes, false)?;
        let mapped = old.lines().any(|line| {
            let Some((key, value)) = line.trim_start_matches('\u{feff}').split_once('=') else {
                return false;
            };
            let key = key.trim();
            (key == "registry"
                || key
                    .strip_suffix(":registry")
                    .is_some_and(|s| scope(s).is_ok()))
                && value.trim().trim_end_matches('/') == self.url.trim_end_matches('/')
        });
        if !mapped || !additions.is_empty() {
            return Err(CliError::new(
                exit::USAGE,
                "NPM_CONFIG_MISSING",
                "the registry or its token reference is missing",
            )
            .with_action(
                "run `onepack npm init` with the intended --scope or --default-registry",
            ));
        }
        Ok(())
    }
}

pub fn read(path: &Path) -> CliResult<Option<String>> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if !m.is_file() => Err(invalid_config()),
        Ok(_) => std::fs::read_to_string(path)
            .map(Some)
            .map_err(|e| CliError::io("reading npm configuration", &e)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(CliError::io("checking npm configuration", &e)),
    }
}

fn save(path: &Path, old: Option<&str>, lines: &[String]) -> CliResult<()> {
    let io = |e| CliError::io("updating npm configuration", &e);
    let mut tmp =
        tempfile::NamedTempFile::new_in(path.parent().unwrap_or(Path::new("."))).map_err(io)?;
    if old.is_some() {
        let permissions = std::fs::metadata(path).map_err(io)?.permissions();
        tmp.as_file().set_permissions(permissions).map_err(io)?;
    }
    let text = old.unwrap_or_default();
    let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
    tmp.write_all(text.as_bytes()).map_err(io)?;
    if !text.is_empty() && !text.ends_with('\n') {
        tmp.write_all(newline.as_bytes()).map_err(io)?;
    }
    for line in lines {
        write!(tmp, "{line}{newline}").map_err(io)?;
    }
    tmp.as_file().sync_all().map_err(io)?;
    if read(path)?.as_deref() != old {
        return Err(invalid_config());
    }
    if old.is_some() {
        tmp.persist(path).map_err(|e| io(e.error))?;
    } else {
        tmp.persist_noclobber(path).map_err(|e| io(e.error))?;
    }
    Ok(())
}

pub fn init(app: &App, cmd: NpmCommand) -> CliResult<i32> {
    let NpmCommand::Init {
        feed,
        scopes,
        default_registry,
        config,
        dry_run,
        yes,
    } = cmd;
    let target = app.target()?;
    let registry = Registry::new(&target.url, &feed, app.global.token_env.as_deref())?;
    let client = app.registry_client(&feed, "npm", capability::FORMATS_NPM)?;
    let me: WhoAmI = client.get("/whoami")?;
    if client.npm_whoami(&feed)? != me.principal {
        return Err(CliError::new(
            exit::INCOMPATIBLE,
            "NPM_IDENTITY_MISMATCH",
            "npm and the administrative API returned different principals",
        ));
    }
    let old = read(&config)?;
    let additions = registry.additions(
        old.as_deref().unwrap_or_default(),
        &scopes,
        default_registry,
    )?;
    let changed = !additions.is_empty();
    if !app.out.json && changed {
        for line in &additions {
            app.out.note(format!("+ {line}"));
        }
    }
    let written = changed && !dry_run;
    if written {
        app.out
            .confirm(&format!("Write {}?", config.display()), yes)?;
        save(&config, old.as_deref(), &additions)?;
    }
    let result = Changes {
        path: config,
        registry: registry.url,
        token_env: registry.variable,
        additions,
        created: written && old.is_none(),
        changed,
        written,
    };
    app.out.data(&result, || {
        let status = if written {
            "updated"
        } else if changed {
            "preview only"
        } else {
            "already configured"
        };
        format!(
            "{} ({status})\nRegistry {}\nSet {} in the npm process environment.",
            result.path.display(),
            result.registry,
            result.token_env
        )
    });
    Ok(exit::OK)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_registry_paths_receive_credentials() {
        let registry =
            Registry::new("https://EXAMPLE.org:8443/base/", "js", Some("WEB_TOKEN")).unwrap();
        assert_eq!(
            registry.additions("", &["@acme".into()], false).unwrap(),
            [
                "@acme:registry=https://example.org:8443/base/npm/js/",
                "//example.org:8443/base/npm/js/:_authToken=${WEB_TOKEN}"
            ]
        );
        let local = Registry::new("http://[::1]:7777", "js", None).unwrap();
        let lines = local.additions("", &[], true).unwrap();
        local.check(&lines.join("\n"), None).unwrap();
        for bad in [
            "http://127.example.org",
            "https://user:secret@registry.test",
            "http://registry.test",
            "https://registry.test/?a",
            "https://registry.test/../p",
            "https://registry.test/\nother=1",
        ] {
            assert!(Registry::new(bad, "js", None).is_err());
        }
        for invalid in [
            "",
            "@",
            "@Bad",
            "acme",
            "@scope/name",
            "@a\nregistry",
            "@.abc",
        ] {
            assert!(scope(invalid).is_err());
        }
        assert!(Registry::new("https://packages.test", "../other", None).is_err());
        assert!(Registry::new("https://packages.test", "js", Some("NAME}\nkey")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn refuse_symlinks_and_concurrent_edits() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("original");
        let link = dir.path().join(".npmrc");
        std::fs::write(&target, "fund=false").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(read(&link).is_err());
        assert!(save(&target, Some(""), &["registry=other".into()]).is_err());
        assert_eq!(std::fs::read_to_string(target).unwrap(), "fund=false");
    }
}
