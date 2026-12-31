//! PyPI contract against the authenticated router, real SQLite and staging.
use axum::{
    Router,
    body::Body,
    http::{Request, header},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use flate2::{Compression, write::GzEncoder};
use http_body_util::BodyExt;
use onepack_core::{Feed, FeedFormat, FeedName, FeedQuota, PrincipalKind, PrincipalName};
use onepack_server::{Limits, app};
use onepack_storage::{AuditQuery, Store, migrate};
use serde_json::Value;
use std::io::{Cursor, Write};
use std::sync::Arc;
use tempfile::TempDir;
use tower::ServiceExt;
use zip::write::SimpleFileOptions;

struct Registry {
    router: Router,
    store: Arc<Store>,
    token: String,
    expired: String,
    feed: Feed,
    _dir: TempDir,
}

impl Registry {
    async fn new() -> Self {
        let dir = TempDir::new().unwrap();
        migrate(dir.path()).await.unwrap();
        let store = Arc::new(Store::open(dir.path()).await.unwrap());
        let feed = store
            .create_feed_with_format(&FeedName::parse("py").unwrap(), FeedFormat::PyPi, "test")
            .await
            .unwrap();
        let admin = store
            .create_principal(
                &PrincipalName::parse("admin").unwrap(),
                PrincipalKind::User,
                true,
                "test",
            )
            .await
            .unwrap();
        let token = store
            .create_token(&admin, None, 3600, "test")
            .await
            .unwrap()
            .token;
        let expired = store
            .create_token(&admin, None, -1, "test")
            .await
            .unwrap()
            .token;
        let router = app(
            store.clone(),
            "https://packages.example/base/",
            Limits {
                max_package_bytes: 1 << 20,
                ..Limits::default()
            },
        );
        Self {
            router,
            store,
            token,
            expired,
            feed,
            _dir: dir,
        }
    }
    async fn call(&self, method: &str, path: &str, body: Vec<u8>, token: &str) -> (u16, Value) {
        let req = Request::builder()
            .method(method)
            .uri(path)
            .header(
                header::AUTHORIZATION,
                format!("Basic {}", STANDARD.encode(format!("__token__:{token}"))),
            )
            .header(
                header::CONTENT_TYPE,
                "multipart/form-data; boundary=boundary",
            )
            .header(header::ACCEPT, "application/vnd.pypi.simple.v1+json")
            .body(Body::from(body))
            .unwrap();
        let response = self.router.clone().oneshot(req).await.unwrap();
        let status = response.status().as_u16();
        let data = response.into_body().collect().await.unwrap().to_bytes();
        assert!(!String::from_utf8_lossy(&data).contains(token));
        (status, serde_json::from_slice(&data).unwrap_or_default())
    }
    async fn upload(&self, body: Vec<u8>, expected: u16, code: &str) {
        let (status, data) = self.call("POST", "/pypi/py/", body, &self.token).await;
        assert_eq!(status, expected, "{data}");
        if !code.is_empty() {
            assert_eq!(data["code"], code);
        }
    }
    async fn audit(&self) -> Vec<onepack_storage::AuditRow> {
        self.store
            .list_audit(&AuditQuery {
                feed_id: Some(self.feed.id),
                action_prefix: Some("package.publish".into()),
                limit: 100,
                ..Default::default()
            })
            .await
            .unwrap()
    }
}

const WHEEL: &str = "demo_lib-1.0-py3-none-any.whl";
const META: &str = "demo_lib-1.0.dist-info/METADATA";
const GOOD: &str = "Metadata-Version: 2.2\nName: Demo.Lib\nVersion: 1.0\nRequires-Python: >=3.10\nSummary: Test\nClassifier: Example\n\n";
fn form(filename: &str, data: &[u8], extra: &[(&str, &str)]) -> Vec<u8> {
    let mut body = Vec::new();
    let mut fields = std::collections::BTreeMap::from([
        (":action", "file_upload"),
        ("protocol_version", "1"),
        ("name", "demo-lib"),
        ("version", "v1.0"),
        ("filetype", "bdist_wheel"),
        ("pyversion", "py3"),
    ]);
    fields.extend(extra.iter().copied());
    for (key, value) in fields {
        write!(
            body,
            "--boundary\r\nContent-Disposition: form-data; name=\"{key}\"\r\n\r\n{value}\r\n"
        )
        .unwrap();
    }
    write!(body,"--boundary\r\nContent-Disposition: form-data; name=\"content\"; filename=\"{filename}\"\r\n\r\n").unwrap();
    body.extend_from_slice(data);
    body.extend_from_slice(b"\r\n--boundary--\r\n");
    body
}

fn zip(entries: &[(&str, &str)]) -> Vec<u8> {
    let mut archive = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, value) in entries {
        if *name == "symlink" {
            archive
                .add_symlink(*name, *value, SimpleFileOptions::default())
                .unwrap();
        } else {
            archive
                .start_file(*name, SimpleFileOptions::default())
                .unwrap();
            archive.write_all(value.as_bytes()).unwrap();
        }
    }
    archive.finish().unwrap().into_inner()
}

fn tar(extra: &str, kind: u8) -> Vec<u8> {
    let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    for (path, data, ty) in [
        ("demo_lib-1.0/PKG-INFO", GOOD, b'0'),
        (extra, "raise RuntimeError()", kind),
    ] {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::new(ty));
        h.set_size(data.len() as u64);
        h.as_mut_bytes()[..path.len()].copy_from_slice(path.as_bytes());
        h.set_cksum();
        builder.append(&h, data.as_bytes()).unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap()
}
fn source(data: &[u8]) -> Vec<u8> {
    form(
        "demo_lib-1.0.tar.gz",
        data,
        &[("filetype", "sdist"), ("pyversion", "source")],
    )
}

#[tokio::test]
async fn file_scoped_retry_quota_and_audit() {
    let r = Registry::new().await;
    let original = zip(&[(META, GOOD)]);
    let other = zip(&[(META, GOOD), ("diff", "changed")]);
    let upload = || form(WHEEL, &original, &[]);
    tokio::join!(r.upload(upload(), 200, ""), r.upload(upload(), 200, ""));
    let first = r
        .store
        .version(&r.feed, "demo-lib", "1.0")
        .await
        .unwrap()
        .unwrap();
    assert!(first.search_text.unwrap().contains("test example"));
    r.store
        .set_feed_quota(
            &r.feed,
            FeedQuota {
                max_versions: Some(1),
                max_storage_bytes: None,
            },
            "test",
        )
        .await
        .unwrap();
    let sdist = tar("demo_lib-1.0/setup.py", b'0');
    r.upload(source(&sdist), 200, "").await;
    let after = r
        .store
        .version(&r.feed, "demo-lib", "1.0")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.published_at, after.published_at);
    assert_eq!(first.blob_sha256, after.blob_sha256);
    let second = zip(&[(
        "demo_lib-2.0.dist-info/METADATA",
        &GOOD.replace("1.0", "2.0"),
    )]);
    r.upload(
        form(
            "demo_lib-2.0-py3-none-any.whl",
            &second,
            &[("version", "2.0")],
        ),
        403,
        "FEED_QUOTA_VERSIONS",
    )
    .await;
    let usage = r.store.feed_usage(&r.feed).await.unwrap();
    assert_eq!(usage.versions, 1);
    assert_eq!(usage.storage_bytes, (original.len() + sdist.len()) as u64);
    r.store
        .set_feed_quota(
            &r.feed,
            FeedQuota {
                max_versions: Some(1),
                max_storage_bytes: Some(usage.storage_bytes),
            },
            "test",
        )
        .await
        .unwrap();
    r.upload(upload(), 200, "").await;
    r.upload(form(WHEEL, &other, &[]), 409, "VERSION_FILE_CONFLICT")
        .await;
    r.upload(
        form("demo_lib-1.0-2-py3-none-any.whl", &original, &[]),
        413,
        "FEED_QUOTA_STORAGE",
    )
    .await;
    let rows = r.audit().await;
    assert_eq!(
        rows.iter().filter(|row| row.outcome == "success").count(),
        2
    );
    assert!(rows.iter().any(|row| {
        row.outcome == "denied"
            && row.resource.as_deref() == Some(WHEEL)
            && row
                .detail
                .as_ref()
                .unwrap()
                .contains("VERSION_FILE_CONFLICT")
    }));
    for path in [
        "/pypi/py/simple/",
        "/pypi/py/simple/demo-lib/",
        &format!("/pypi/py/packages/{WHEEL}"),
    ] {
        assert_eq!(r.call("GET", path, vec![], &r.expired).await.0, 401)
    }
    assert_eq!(
        r.call("POST", "/pypi/py/", upload(), &r.expired).await.0,
        401
    );
}

#[tokio::test]
async fn rejects_bad_forms_and_archives_before_persistence() {
    let r = Registry::new().await;
    let good = zip(&[(META, GOOD)]);
    for (key, value) in [
        (":action", "register"),
        ("sha256_digest", "invalid"),
        ("protocol_version", "2"),
        ("pyversion", "py2"),
        ("filetype", "sdist"),
    ] {
        r.upload(
            form(WHEEL, &good, &[(key, value)]),
            400,
            "PUBLISH_BODY_INVALID",
        )
        .await;
    }
    r.upload(
        form(WHEEL, &good, &[("name", "other")]),
        400,
        "FILENAME_MISMATCH",
    )
    .await;
    r.upload(
        form(WHEEL, &vec![0; 1 + (1 << 20)], &[]),
        413,
        "PACKAGE_TOO_LARGE",
    )
    .await;
    r.upload(
        form(WHEEL, &good, &[("summary", &"a".repeat(1 << 20))]),
        413,
        "PACKAGE_LIMIT_EXCEEDED",
    )
    .await;
    for (data, code) in [
        (vec![0; 8], "WHEEL_INVALID"),
        (zip(&[("demo.py", "")]), "WHEEL_INVALID"),
        (
            zip(&[("extra-1.0.dist-info/METADATA", GOOD)]),
            "WHEEL_INVALID",
        ),
        (zip(&[(META, "not a header")]), "METADATA_INVALID"),
        (
            zip(&[(META, &GOOD.replace("Demo.Lib", "other"))]),
            "METADATA_INVALID",
        ),
        (
            zip(&[(
                META,
                &GOOD.replace("Version: 1.0", "Version: 1.0\nVersion: 1.0"),
            )]),
            "METADATA_INVALID",
        ),
        (
            zip(&[(META, &"x".repeat(1 + (1 << 20)))]),
            "METADATA_INVALID",
        ),
        (zip(&[(META, GOOD), ("../a", "")]), "PACKAGE_UNSAFE_PATH"),
        (
            zip(&[(META, GOOD), ("symlink", "file")]),
            "PACKAGE_UNSAFE_PATH",
        ),
        (
            zip(&[(META, GOOD), ("a", ""), ("A", "")]),
            "PACKAGE_UNSAFE_PATH",
        ),
    ] {
        r.upload(form(WHEEL, &data, &[]), 400, code).await;
    }
    let pos = good.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
    let mut encrypted = good.clone();
    encrypted[pos + 8] |= 1;
    r.upload(form(WHEEL, &encrypted, &[]), 400, "PACKAGE_UNSAFE_PATH")
        .await;
    let mut large = good;
    large[pos + 24..pos + 28].copy_from_slice(&(513_u32 << 20).to_le_bytes());
    r.upload(form(WHEEL, &large, &[]), 413, "PACKAGE_LIMIT_EXCEEDED")
        .await;
    for (path, kind) in [
        ("demo_lib-1.0/../etc", b'0'),
        ("/foo", b'0'),
        ("other/foo", b'0'),
        ("demo_lib-1.0/link", b'1'),
        ("demo_lib-1.0/link", b'2'),
        ("demo_lib-1.0/dev", b'3'),
        ("demo_lib-1.0/pipe", b'6'),
    ] {
        r.upload(source(&tar(path, kind)), 400, "PACKAGE_UNSAFE_PATH")
            .await;
    }
    let sdist = tar("demo_lib-1.0/setup.py", b'0');
    r.upload(source(&sdist.repeat(2)), 400, "SDIST_INVALID")
        .await;
    assert_eq!(r.store.feed_usage(&r.feed).await.unwrap().versions, 0);
    assert_eq!(
        std::fs::read_dir(r.store.blobs().staging_dir())
            .unwrap()
            .count(),
        0
    );
    let events = r.audit().await;
    assert!(events.len() >= 28 && events.iter().all(|e| e.outcome == "denied"));
}

#[tokio::test]
async fn concurrent_additions_keep_independent_metadata() {
    let r = Registry::new().await;
    r.store
        .set_feed_quota(
            &r.feed,
            FeedQuota {
                max_versions: Some(1),
                max_storage_bytes: None,
            },
            "test",
        )
        .await
        .unwrap();
    let a = zip(&[(META, GOOD)]);
    let b = zip(&[(META, &GOOD.replace("3.10", "3.12"))]);
    tokio::join!(
        r.upload(form(WHEEL, &a, &[]), 200, ""),
        r.upload(form("demo_lib-1.0-2-py3-none-any.whl", &b, &[]), 200, "")
    );
    let (status, doc) = r
        .call("GET", "/pypi/py/simple/Demo_Lib", vec![], &r.token)
        .await;
    assert_eq!(status, 200);
    assert_eq!(doc["files"][0]["requires-python"], ">=3.12");
    assert_eq!(doc["files"][1]["requires-python"], ">=3.10");
    let (status, doc) = r
        .call("GET", "/pypi/py/simple/demo-lib/", vec![], &r.token)
        .await;
    assert_eq!(status, 200);
    assert!(
        doc["files"][0]["url"]
            .as_str()
            .unwrap()
            .starts_with("https://packages.example/base/pypi/py/packages/")
    );
}

#[test]
fn bounded_sdist_and_zip_inspection() {
    use onepack_pypi::{Error, inspect};
    use std::time::{Duration, Instant};
    let end = Instant::now() + Duration::from_secs(30);
    let archive = tar("demo_lib-1.0/setup.py", b'0');
    let filename = "demo_lib-1.0.tar.gz";
    assert_eq!(
        inspect(Cursor::new(&archive), filename, Instant::now()).unwrap_err(),
        Error::Limit
    );
    // Exercise the same expansion guard on a reduced budget instead of allocating 512 MiB.
    let limits = onepack_archive::Inspection {
        max_entries: 50_000,
        max_bytes: 1024,
        deadline: end,
    };
    assert!(matches!(
        onepack_archive::tar_manifest(
            &archive[..],
            "demo_lib-1.0",
            "demo_lib-1.0/PKG-INFO",
            limits
        ),
        Err(onepack_archive::Error::Limit)
    ));
    let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    for i in 0..=50_000 {
        let mut header = tar::Header::new_gnu();
        header.set_size(0);
        builder
            .append_data(&mut header, format!("demo_lib-1.0/{i}"), std::io::empty())
            .unwrap();
    }
    let many = builder.into_inner().unwrap().finish().unwrap();
    assert_eq!(
        inspect(Cursor::new(many), filename, end).unwrap_err(),
        Error::Limit
    );
    let mut wheel = zip(&[(META, GOOD)]);
    let count = wheel.len() - 12;
    wheel[count..count + 2].copy_from_slice(&20001_u16.to_le_bytes());
    assert_eq!(
        inspect(Cursor::new(wheel), WHEEL, end).unwrap_err(),
        Error::Limit
    );
}
