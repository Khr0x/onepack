use onepack_core::PublishedVersion;
use semver::Version;
use serde::{Serialize, Serializer};
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub fn manifest(v: &PublishedVersion, base: &str, short: bool) -> Option<Value> {
    let mut metadata: Value = serde_json::from_str(v.metadata.as_ref()?).ok()?;
    let mut value = metadata["manifest"].take();
    if short {
        value.as_object_mut()?.retain(|key, _| {
            matches!(
                key.as_str(),
                "name"
                    | "version"
                    | "dependencies"
                    | "optionalDependencies"
                    | "peerDependencies"
                    | "peerDependenciesMeta"
                    | "bundleDependencies"
                    | "bundledDependencies"
                    | "bin"
                    | "engines"
                    | "os"
                    | "cpu"
                    | "dist"
                    | "deprecated"
            )
        });
    }
    value["dist"] = json!({
        "tarball":format!("{base}/{}/-/{}",v.package_key,metadata["filename"].as_str()?),
        "integrity":metadata["integrity"],"shasum":metadata["shasum"]
    });
    Some(value)
}

// Keep SemVer precedence on the wire without changing the workspace-wide
// serde_json map ordering (which would sort 1.10.0 before 1.2.0).
#[derive(Serialize)]
pub struct Packument {
    #[serde(flatten)]
    fields: Value,
    versions: Versions,
}

struct Versions(Vec<(String, Value)>);
impl Serialize for Versions {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(self.0.iter().map(|(key, value)| (key, value)))
    }
}

pub fn packument(
    mut rows: Vec<PublishedVersion>,
    tags: BTreeMap<String, String>,
    base: &str,
    short: bool,
) -> Option<Packument> {
    let mut result = json!({"name":rows.first()?.package_key,"dist-tags":tags});
    let mut versions = Vec::with_capacity(rows.len());
    if !short {
        // Rows are in publication order, including millisecond ties.
        let last = rows.last()?;
        result["_id"] = json!(last.package_key);
        result["time"] = json!({"created":rows.first()?.published_at,"modified":last.published_at});
        let latest = manifest(last, base, false)?;
        for field in ["description", "keywords", "license", "repository"] {
            if let Some(v) = latest.get(field) {
                result[field] = v.clone();
            }
        }
    }
    rows.sort_by_cached_key(|v| Version::parse(&v.version_key).ok());
    for row in rows {
        if !short {
            result["time"][&row.version_key] = json!(row.published_at);
        }
        let value = manifest(&row, base, short)?;
        versions.push((row.version_key, value));
    }
    Some(Packument {
        fields: result,
        versions: Versions(versions),
    })
}
