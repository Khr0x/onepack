//! Inspect in place. Never extract files or run package scripts.
use crate::{Error, filename, version_key};
use base64::{Engine, engine::general_purpose::STANDARD};

use onepack_core::NewVersion;
use serde_json::{Value, json};
use sha1::Sha1;
use sha2::{Digest, Sha512};
use std::io::{self, Read};
use struson::reader::{
    DuplicateNameDetection, JsonReader, JsonStreamReader, ReaderErrorKind, ReaderSettings,
};

pub use onepack_archive::Inspection;
struct DigestReader<R> {
    source: R,
    sha1: Sha1,
    sha512: Sha512,
}
impl<R: Read> Read for DigestReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.source.read(buf)?;
        self.sha1.update(&buf[..n]);
        self.sha512.update(&buf[..n]);
        Ok(n)
    }
}
fn package_json(data: &[u8]) -> Result<Value, Error> {
    // Check raw nesting and duplicate keys before deserialization can collapse
    // duplicate names or allocate the manifest tree.
    let mut reader = JsonStreamReader::new_custom(
        data,
        ReaderSettings {
            max_nesting_depth: Some(64),
            duplicate_name_detection: DuplicateNameDetection::AllNames,
            ..Default::default()
        },
    );
    reader.skip_value().map_err(|err| match err.kind() {
        ReaderErrorKind::MaxNestingDepthExceeded { .. } => Error::Limit,
        _ => Error::Tarball,
    })?;
    serde_json::from_slice(data).map_err(|_| Error::Tarball)
}

impl From<io::Error> for Error {
    fn from(_: io::Error) -> Self {
        Self::Tarball
    }
}

pub fn inspect(
    reader: impl Read,
    name: &str,
    version: &str,
    limits: Inspection,
) -> Result<NewVersion, Error> {
    let input = DigestReader {
        source: reader,
        sha1: Sha1::new(),
        sha512: Sha512::new(),
    };
    let (digests, data) =
        onepack_archive::tar_manifest(input, "package", "package/package.json", limits).map_err(
            |err| match err {
                onepack_archive::Error::Path => Error::Path,
                onepack_archive::Error::Limit | onepack_archive::Error::Metadata => Error::Limit,
                onepack_archive::Error::Invalid => Error::Tarball,
            },
        )?;
    let mut manifest = package_json(&data)?;
    if manifest["name"] != name || manifest["version"] != version || !crate::valid_name(name) {
        return Err(Error::Tarball);
    }
    let key = version_key(version).ok_or(Error::Tarball)?;
    let file = filename(name, version);
    manifest
        .as_object_mut()
        .ok_or(Error::Tarball)?
        .retain(|k, _| {
            !k.starts_with('_')
                && !matches!(
                    k.as_str(),
                    "scripts" | "dist" | "dist-tags" | "versions" | "time"
                )
        });
    let mut search = manifest["description"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    if let Some(keys) = manifest["keywords"].as_array() {
        for k in keys.iter().filter_map(Value::as_str) {
            search.push(' ');
            search.push_str(k);
        }
    }
    let shasum = digests
        .sha1
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    let integrity = format!("sha512-{}", STANDARD.encode(digests.sha512.finalize()));
    let metadata =
        json!({"manifest":manifest,"filename":file,"integrity":integrity,"shasum":shasum});
    Ok(NewVersion {
        filename: file,
        file_kind: "tarball".into(),
        package_id: name.into(),
        package_key: name.into(),
        is_prerelease: key.contains('-'),
        version: key.clone(),
        version_key: key,
        full_version: version.into(),
        is_semver2: false,
        metadata: metadata.to_string(),
        search_text: search.to_lowercase(),
    })
}
