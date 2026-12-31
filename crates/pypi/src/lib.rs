//! Private Python distributions. No Python runtime or package code is invoked.
mod inspect;
mod simple;
pub use inspect::inspect;
pub use simple::{File, Index, project, root};

use onepack_core::PublishedVersion;
use pep440_rs::Version;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Body,
    Filename,
    Wheel,
    Sdist,
    Path,
    Metadata,
    Limit,
}
impl Error {
    pub fn code(self) -> &'static str {
        match self {
            Self::Body => "PUBLISH_BODY_INVALID",
            Self::Filename => "FILENAME_MISMATCH",
            Self::Wheel => "WHEEL_INVALID",
            Self::Sdist => "SDIST_INVALID",
            Self::Path => "PACKAGE_UNSAFE_PATH",
            Self::Metadata => "METADATA_INVALID",
            Self::Limit => "PACKAGE_LIMIT_EXCEEDED",
        }
    }
}

pub fn package_key(raw: &str) -> Option<String> {
    if raw.len() > 100
        || !raw.starts_with(|c: char| c.is_ascii_alphanumeric())
        || !raw.ends_with(|c: char| c.is_ascii_alphanumeric())
    {
        return None;
    }
    let mut name = String::new();
    for c in raw.chars() {
        match c {
            '-' | '_' | '.' => {
                if !name.ends_with('-') {
                    name.push('-')
                }
            }
            c if c.is_ascii_alphanumeric() => name.push(c.to_ascii_lowercase()),
            _ => return None,
        }
    }
    Some(name)
}

pub fn version_key(raw: &str) -> Option<String> {
    if raw.len() > 255 || !raw.is_ascii() {
        return None;
    }
    Some(raw.parse::<Version>().ok()?.to_string())
}

pub fn sort_versions(rows: &mut [PublishedVersion]) {
    rows.sort_by_cached_key(|v| (v.version_key.parse::<Version>().ok(), v.version_key.clone()));
}

#[derive(Debug)]
pub struct Distribution<'a> {
    pub name: String,
    pub version: String,
    pub filename: &'a str,
    pub python: &'a str,
    pub wheel: bool,
    stem: &'a str,
}
impl<'a> Distribution<'a> {
    pub fn parse(filename: &'a str) -> Result<Self, Error> {
        if filename.len() > 255
            || !filename
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-+!".contains(&b))
        {
            return Err(Error::Filename);
        }
        let (stem, name, version, python, wheel) =
            if let Some(base) = filename.strip_suffix(".tar.gz") {
                let (name, version) = base.rsplit_once('-').ok_or(Error::Filename)?;
                (base, name, version, "source", false)
            } else if let Some(base) = filename.strip_suffix(".whl") {
                let fields = base.split('-').collect::<Vec<_>>();
                let [name, version, tail @ ..] = fields.as_slice() else {
                    return Err(Error::Filename);
                };
                let tags = match tail {
                    [build, tags @ ..]
                        if tags.len() == 3
                            && build.starts_with(|c: char| c.is_ascii_digit())
                            && build
                                .bytes()
                                .all(|c| c.is_ascii_alphanumeric() || c == b'_') =>
                    {
                        tags
                    }
                    [_, _, _] => tail,
                    _ => return Err(Error::Filename),
                };
                if tags.iter().any(|v| {
                    v.split('.').any(|s| {
                        s.is_empty() || !s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
                    })
                }) || name.contains("__")
                {
                    return Err(Error::Filename);
                }
                (
                    &base[..name.len() + 1 + version.len()],
                    *name,
                    *version,
                    tags[0],
                    true,
                )
            } else {
                return Err(Error::Filename);
            };
        Ok(Self {
            name: package_key(name).ok_or(Error::Filename)?,
            version: version_key(version).ok_or(Error::Filename)?,
            filename,
            python,
            wheel,
            stem,
        })
    }
    pub fn validate(
        &self,
        name: &str,
        version: &str,
        kind: &str,
        python: &str,
    ) -> Result<(), Error> {
        let expected = if self.wheel { "bdist_wheel" } else { "sdist" };
        if kind != expected || python != self.python {
            return Err(Error::Body);
        }
        if package_key(name).as_ref() != Some(&self.name)
            || version_key(version).as_ref() != Some(&self.version)
        {
            return Err(Error::Filename);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn python_identities() {
        for (input, key) in [
            ("Hemia._-LOGGING", "hemia-logging"),
            ("Zope.Interface", "zope-interface"),
            ("a", "a"),
        ] {
            assert_eq!(package_key(input).unwrap(), key);
        }
        for bad in ["", "Hemía", "-bad", "bad.", "a/b", &"x".repeat(101)] {
            assert!(package_key(bad).is_none())
        }
        for (input, key) in [
            ("v1.0", "1.0"),
            ("01!02.0", "1!2.0"),
            ("1.0Alpha1", "1.0a1"),
            ("1.0-1", "1.0.post1"),
            ("1.0.dev2", "1.0.dev2"),
            ("1.0+Ubuntu_1", "1.0+ubuntu.1"),
        ] {
            assert_eq!(version_key(input).unwrap(), key)
        }
        assert_ne!(version_key("1.0"), version_key("1.0.0"));
        let versions = [
            "1.0.dev1",
            "1.0a1",
            "1.0b1",
            "1.0rc1",
            "1.0",
            "1.0+ubuntu.1",
            "1.0.post1",
            "1!0",
        ]
        .map(|v| v.parse::<Version>().unwrap());
        assert!(versions.is_sorted());
        assert!(versions[0].any_prerelease());
    }
    #[test]
    fn filename_corpus() {
        for file in [
            "a-1.tar.gz",
            "zope_interface-1!2.0+local-py2.py3-none-any.whl",
            "a-1-2b-cp313-abi3-manylinux_2_17_x86_64.whl",
        ] {
            Distribution::parse(file).unwrap();
        }
        for bad in [
            "a.zip",
            "a-1.egg",
            "../a-1.tar.gz",
            "x-bad.tar.gz",
            "a-1-py3.whl",
            "a-1-xxx-py3-none-any.whl",
            "a-1-py3..py4-none-any.whl",
            "a__b-1-py3-none-any.whl",
        ] {
            assert!(Distribution::parse(bad).is_err(), "{bad}")
        }
    }
}
