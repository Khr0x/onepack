//! Project-local pip and Twine settings. Native clients receive credentials separately.
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use clap::Subcommand;
use onepack_api_client::capability;
use serde::Serialize;

use crate::app::{App, registry_base};
use crate::error::{CliError, CliResult, exit};

pub const DEFAULT_DIR: &str = ".onepack-python";

#[derive(Subcommand)]
pub enum PythonCommand {
    /// Create a private pip.conf and .pypirc without credentials.
    Init {
        /// Private PyPI feed on the selected server.
        #[arg(long)]
        feed: String,
        /// Dedicated directory for both files. Its parent must exist.
        #[arg(long,default_value=DEFAULT_DIR,value_name="DIR")]
        config: PathBuf,
        /// Validate access and preview changes without writing.
        #[arg(long)]
        dry_run: bool,
        /// Confirm creation without prompting.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Serialize)]
pub struct Registry {
    index_url: String,
    repository_url: String,
}

#[derive(Serialize)]
struct Plan {
    #[serde(flatten)]
    registry: Registry,
    directory: PathBuf,
    additions: Vec<&'static str>,
    changed: bool,
    written: bool,
}

fn conflict() -> CliError {
    CliError::new(
        exit::USAGE,
        "INVALID_PYTHON_CONFIG",
        "the Python configuration is unsafe or differs from the selected feed",
    )
    .with_action(
        "review pip.conf and .pypirc, remove any stored credentials or choose an empty directory with --config DIR",
    )
}

fn file_error(e: io::Error) -> CliError {
    CliError::io("accessing the Python configuration", &e)
}

fn exists(path: &Path, directory: bool) -> CliResult<bool> {
    match fs::symlink_metadata(path) {
        Ok(m)
            if (directory && m.is_dir()) || (!directory && m.is_file() && m.len() <= 64 * 1024) =>
        {
            Ok(true)
        }
        Ok(_) => Err(conflict()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(file_error(e)),
    }
}

impl Registry {
    pub fn new(base: &str, feed: &str) -> CliResult<Self> {
        let base = registry_base(base, feed, "INVALID_PYPI_URL")?;
        let repository_url = format!("{}/pypi/{feed}/", base.as_str().trim_end_matches('/'));
        Ok(Self {
            index_url: format!("{repository_url}simple/"),
            repository_url,
        })
    }

    fn files(&self) -> [(&'static str, String); 2] {
        // An install section inherited from a lower priority file takes precedence
        // over global settings. Pin both and clear alternate resolution sources.
        let sources = format!(
            "index-url = {}\nextra-index-url =\nfind-links =\nno-index = false\n",
            self.index_url
        );
        [
            (
                "pip.conf",
                format!(
                    "[global]\ndisable-pip-version-check = true\n{sources}\n[install]\n{sources}"
                ),
            ),
            (
                ".pypirc",
                format!(
                    "[distutils]\nindex-servers =\n    onepack\n\n[onepack]\nrepository = {}\nusername = __token__\n",
                    self.repository_url
                ),
            ),
        ]
    }

    /// These files are wholly managed. Never interpolate values from a project,
    /// merge arbitrary INI sections or report the contents of an existing file.
    pub fn additions(&self, dir: &Path) -> CliResult<Vec<&'static str>> {
        let found = exists(dir, true)?;
        if found
            && let Some(home) = std::env::home_dir()
            && dir.canonicalize().map_err(file_error)? == home.canonicalize().unwrap_or(home)
        {
            return Err(conflict());
        }
        let mut missing = Vec::new();
        for (name, expected) in self.files() {
            let path = dir.join(name);
            if !found || !exists(&path, false)? {
                missing.push(name);
            } else {
                let actual = fs::read_to_string(&path).map_err(|_| conflict())?;
                if actual.replace("\r\n", "\n") != expected {
                    return Err(conflict());
                }
            }
        }
        Ok(missing)
    }

    fn create(&self, dir: &Path, additions: &[&str]) -> CliResult<()> {
        if !exists(dir, true)? {
            fs::create_dir(dir).map_err(file_error)?
        }
        let mut files = Vec::new();
        for (name, contents) in self.files() {
            if additions.contains(&name) {
                let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(file_error)?;
                tmp.write_all(contents.as_bytes()).map_err(file_error)?;
                tmp.as_file().sync_all().map_err(file_error)?;
                files.push((tmp, dir.join(name)));
            }
        }
        if self.additions(dir)? != additions {
            return Err(conflict());
        }
        for (tmp, path) in files {
            tmp.persist_noclobber(path)
                .map_err(|e| file_error(e.error))?;
        }
        Ok(())
    }

    pub fn environment(&self, dir: &Path) -> CliResult<()> {
        for (key, expected) in [
            ("PIP_INDEX_URL", Some(self.index_url.as_str())),
            ("PIP_EXTRA_INDEX_URL", None),
            ("PIP_FIND_LINKS", None),
            ("PIP_NO_INDEX", None),
            ("PIP_TRUSTED_HOST", None),
            ("TWINE_REPOSITORY_URL", Some(self.repository_url.as_str())),
            ("TWINE_REPOSITORY", Some("onepack")),
        ] {
            if let Some(value) = std::env::var_os(key)
                && !value.is_empty()
                && expected.is_none_or(|v| value != v)
            {
                return Err(override_error(key));
            }
        }
        if let Some(value) = std::env::var_os("PIP_CONFIG_FILE")
            && !value.is_empty()
        {
            let selected = Path::new(&value)
                .canonicalize()
                .map_err(|_| override_error("PIP_CONFIG_FILE"))?;
            if dir.join("pip.conf").canonicalize().ok().as_ref() != Some(&selected) {
                return Err(override_error("PIP_CONFIG_FILE"));
            }
        }
        Ok(())
    }
}

fn override_error(key: &str) -> CliError {
    CliError::new(
        exit::USAGE,
        "PYTHON_SOURCE_OVERRIDE",
        format!("{key} can override the private registry settings"),
    )
    .with_action(format!(
        "unset {key} and check the selected Python configuration before using pip or Twine"
    ))
}

pub fn init(app: &App, cmd: PythonCommand) -> CliResult<i32> {
    let PythonCommand::Init {
        feed,
        config,
        dry_run,
        yes,
    } = cmd;
    let registry = Registry::new(&app.target()?.url, &feed)?;
    let client = app.registry_client(&feed, "pypi", capability::FORMATS_PYPI)?;
    client.pypi_index(&feed)?;
    let additions = registry.additions(&config)?;
    let changed = !additions.is_empty();
    let written = changed && !dry_run;
    if written {
        app.out.confirm(
            &format!(
                "Create {} in {} for {}?",
                additions.join(" and "),
                config.display(),
                registry.repository_url
            ),
            yes,
        )?;
        registry.create(&config, &additions)?;
    }
    let plan = Plan {
        registry,
        directory: config,
        additions,
        changed,
        written,
    };
    app.out.data(&plan, || {
        let summary = if !changed {
            "already configured".to_owned()
        } else {
            let verb = if written { "created" } else { "would create" };
            format!("{verb} {}", plan.additions.join(" and "))
        };
        format!(
            "{} ({summary})\npip index {}\nTwine repository onepack {}\n\
             Check the project with onepack doctor --feed {feed} and the same --config directory. \
             Supply credentials separately to pip and Twine.",
            plan.directory.display(),
            plan.registry.index_url,
            plan.registry.repository_url,
        )
    });
    Ok(exit::OK)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_urls_are_fully_qualified_and_safe() {
        let r = Registry::new("https://REG.example:8043/prefix/", "py").unwrap();
        assert_eq!(r.repository_url, "https://reg.example:8043/prefix/pypi/py/");
        assert_eq!(
            r.index_url,
            "https://reg.example:8043/prefix/pypi/py/simple/"
        );
        assert!(Registry::new("http://[::1]:8000", "py").is_ok());
        for base in [
            "http://private.test",
            "https://user:password@private.test",
            "https://private.test/?q=x",
            "https://private.test/\n[global]",
        ] {
            assert!(Registry::new(base, "py").is_err())
        }
        assert!(Registry::new("https://private.test", "../bad").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn never_write_through_links_or_over_an_intervening_change() {
        let d = tempfile::tempdir().unwrap();
        let r = Registry::new("https://reg.example", "py").unwrap();
        let path = d.path().join("managed");
        std::fs::create_dir(&path).unwrap();
        let links = d.path().join("link");
        std::os::unix::fs::symlink(&path, &links).unwrap();
        assert!(r.additions(&links).is_err());
        let pending = r.additions(&path).unwrap();
        std::os::unix::fs::symlink(d.path().join("other"), path.join(".pypirc")).unwrap();
        assert!(r.create(&path, &pending).is_err());
        assert!(!path.join("pip.conf").exists());
        assert!(!d.path().join("other").exists());
    }
}
