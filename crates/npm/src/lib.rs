//! npm identity, publication and packuments. No HTTP, SQL or Node runtime.
mod archive;
mod document;
mod read;
pub use archive::{Inspection, inspect};
pub use document::{Publication, body_limit, decode};
pub use read::{manifest, packument};

use semver::Version;

#[derive(Debug)]
pub enum Error {
    Body,
    InvalidTag,
    Tarball,
    Path,
    Limit,
    TooLarge,
    Io(std::io::Error),
}

impl Error {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Body => "PUBLISH_BODY_INVALID",
            Self::InvalidTag => "DIST_TAG_INVALID",
            Self::Tarball => "TARBALL_INVALID",
            Self::Path => "PACKAGE_UNSAFE_PATH",
            Self::Limit => "PACKAGE_LIMIT_EXCEEDED",
            Self::TooLarge => "PACKAGE_TOO_LARGE",
            Self::Io(_) => "INTERNAL",
        }
    }
}

pub fn valid_name(name: &str) -> bool {
    fn component(s: &str) -> bool {
        !s.is_empty()
            && !s.starts_with(['.', '_'])
            && s.bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"._-".contains(&c))
    }
    name.len() <= 214
        && !matches!(name, "node_modules" | "favicon.ico")
        && match name.strip_prefix('@') {
            Some(scoped) => scoped
                .split_once('/')
                .is_some_and(|(scope, id)| component(scope) && component(id)),
            None => component(name),
        }
}

pub fn version_key(raw: &str) -> Option<String> {
    let mut version = Version::parse(raw).ok()?;
    version.build = semver::BuildMetadata::EMPTY;
    Some(version.to_string())
}

pub fn valid_tag(tag: &str) -> bool {
    !tag.is_empty()
        && tag.len() <= 214
        && !matches!(tag, "." | ".." | "__proto__")
        && tag
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-._~".contains(&c))
        && node_semver::Range::parse(tag).is_err()
}

pub fn filename(name: &str, version: &str) -> String {
    format!("{}-{version}.tgz", name.rsplit('/').next().unwrap_or(name))
}
