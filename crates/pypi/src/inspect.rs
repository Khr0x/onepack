use crate::{Distribution, Error, package_key, version_key};
use onepack_archive::{Inspection, declared_entries, safe, tar_manifest};
use onepack_core::NewVersion;
use pep440_rs::{Version, VersionSpecifiers};
use std::{
    collections::HashSet,
    io::{Read, Seek},
    time::Instant,
};

const METADATA: u64 = 1 << 20;
const EXPANDED: u64 = 512 << 20;

fn wheel(
    mut reader: impl Read + Seek,
    dist: &Distribution<'_>,
    deadline: Instant,
) -> Result<Vec<u8>, Error> {
    let count = declared_entries(&mut reader)
        .map_err(|_| Error::Wheel)?
        .ok_or(Error::Wheel)?;
    if count > 20_000 {
        return Err(Error::Limit);
    }
    let mut zip = zip::ZipArchive::new(reader).map_err(|_| Error::Wheel)?;
    if zip.len() as u64 != count {
        return Err(Error::Path);
    }
    let mut paths = HashSet::new();
    let mut remaining = EXPANDED;
    let mut metadata = None;
    let expected = format!("{}.dist-info/METADATA", dist.stem);
    for index in 0..zip.len() {
        if Instant::now() >= deadline {
            return Err(Error::Limit);
        }
        let entry = zip.by_index_raw(index).map_err(|_| Error::Wheel)?;
        let name = entry.name().map_err(|_| Error::Wheel)?.into_owned();
        let path = name.strip_suffix('/').unwrap_or(&name);
        if name.len() > 4096
            || !safe(path)
            || name.contains('%')
            || !paths.insert(path.to_lowercase())
            || entry.is_symlink()
            || entry.encrypted()
            || entry
                .unix_mode()
                .is_some_and(|mode| !matches!(mode & 0o170000, 0 | 0o040000 | 0o100000))
        {
            return Err(Error::Path);
        }
        let size = entry.size();
        drop(entry);
        remaining = remaining.checked_sub(size).ok_or(Error::Limit)?;
        if name.ends_with(".dist-info/METADATA") {
            if metadata.is_some() || name != expected {
                return Err(Error::Wheel);
            }
            if size > METADATA {
                return Err(Error::Metadata);
            }
            let mut bytes = Vec::new();
            zip.by_index(index)
                .map_err(|_| Error::Wheel)?
                .take(METADATA + 1)
                .read_to_end(&mut bytes)
                .map_err(|_| Error::Wheel)?;
            if bytes.len() as u64 != size {
                return Err(Error::Metadata);
            }
            metadata = Some(bytes)
        }
    }
    metadata.ok_or(Error::Wheel)
}

// Only parse headers, with a bounded UTF-8 input. Reject ambiguous singleton fields.
fn metadata(data: &[u8], d: &Distribution<'_>) -> Result<NewVersion, Error> {
    let text = std::str::from_utf8(data).map_err(|_| Error::Metadata)?;
    let mut headers: Vec<(&str, String)> = Vec::new();
    for line in text.lines().take_while(|s| !s.is_empty()) {
        if line.chars().any(|c| c.is_control() && c != '\t') {
            return Err(Error::Metadata);
        }
        if line.starts_with([' ', '\t']) {
            let value = &mut headers.last_mut().ok_or(Error::Metadata)?.1;
            value.push(' ');
            value.push_str(line.trim());
            continue;
        }
        let (k, v) = line.split_once(':').ok_or(Error::Metadata)?;
        if k.is_empty() || !k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            return Err(Error::Metadata);
        }
        headers.push((k, v.trim().to_owned()));
    }
    let field = |key: &str| {
        let mut matches = headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.as_str());
        let value = matches.next();
        if matches.next().is_some() {
            return Err(Error::Metadata);
        }
        Ok(value)
    };
    let name = field("Name")?.ok_or(Error::Metadata)?;
    let version = field("Version")?.ok_or(Error::Metadata)?;
    let format = field("Metadata-Version")?.ok_or(Error::Metadata)?;
    if !format
        .split_once('.')
        .is_some_and(|(major, minor)| matches!(major, "1" | "2") && minor.parse::<u16>().is_ok())
        || package_key(name).as_ref() != Some(&d.name)
        || version_key(version).as_ref() != Some(&d.version)
    {
        return Err(Error::Metadata);
    }
    let python = field("Requires-Python")?;
    if python
        .is_some_and(|s| s.len() > 4096 || s.is_empty() || s.parse::<VersionSpecifiers>().is_err())
    {
        return Err(Error::Metadata);
    }
    let mut search = d.name.clone();
    for (key, value) in &headers {
        if key.eq_ignore_ascii_case("summary") || key.eq_ignore_ascii_case("classifier") {
            search.push(' ');
            search.push_str(&value.to_lowercase())
        }
    }
    let version = d.version.clone();
    Ok(NewVersion {
        filename: d.filename.to_owned(),
        file_kind: if d.wheel { "wheel" } else { "sdist" }.into(),
        package_id: name.to_owned(),
        package_key: d.name.clone(),
        is_prerelease: version
            .parse::<Version>()
            .map_err(|_| Error::Metadata)?
            .any_prerelease(),
        version_key: version.clone(),
        full_version: version.clone(),
        version,
        is_semver2: false,
        metadata: serde_json::json!({"requires-python":python}).to_string(),
        search_text: search,
    })
}

pub fn inspect(
    reader: impl Read + Seek,
    filename: &str,
    deadline: Instant,
) -> Result<NewVersion, Error> {
    let d = Distribution::parse(filename)?;
    let data = if d.wheel {
        wheel(reader, &d, deadline)?
    } else {
        tar_manifest(
            reader,
            d.stem,
            &format!("{}/PKG-INFO", d.stem),
            Inspection {
                max_entries: 50_000,
                max_bytes: EXPANDED,
                deadline,
            },
        )
        .map_err(|err| match err {
            onepack_archive::Error::Limit => Error::Limit,
            onepack_archive::Error::Metadata => Error::Metadata,
            onepack_archive::Error::Path => Error::Path,
            onepack_archive::Error::Invalid => Error::Sdist,
        })?
        .1
    };
    let result = metadata(&data, &d)?;
    if Instant::now() >= deadline {
        return Err(Error::Limit);
    }
    Ok(result)
}
