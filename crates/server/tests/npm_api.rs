//! npm contract against the authenticated router, real SQLite and staging.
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
use serde_json::{Value, json};
use std::sync::Arc;
use tempfile::TempDir;
use tower::ServiceExt;

const URL: &str = "/npm/js/%40acme%2Fwidget";
const TAG: &str = "/npm/js/-/package/@acme%2fwidget/dist-tags";
struct Registry {
    router: Router,
    store: Arc<Store>,
    token: String,
    feed: Feed,
    _dir: TempDir,
}

impl Registry {
    async fn new() -> Self {
        let dir = TempDir::new().unwrap();
        migrate(dir.path()).await.unwrap();
        let store = Arc::new(Store::open(dir.path()).await.unwrap());
        let feed = store
            .create_feed_with_format(&FeedName::parse("js").unwrap(), FeedFormat::Npm, "test")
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
        let router = app(
            store.clone(),
            "https://packages.example/base/",
            Limits::default(),
        );
        Self {
            router,
            store,
            token,
            feed,
            _dir: dir,
        }
    }
    async fn request(&self, method: &str, path: &str, body: &Value, status: u16) -> Value {
        let req = Request::builder()
            .method(method)
            .uri(path)
            .header(header::AUTHORIZATION, format!("Bearer {}", self.token))
            .header(header::CONTENT_TYPE, "application/json")
            .header(
                header::ACCEPT,
                if path.ends_with("?short") {
                    "application/vnd.npm.install-v1+json"
                } else {
                    "application/json"
                },
            )
            .body(Body::from(body.to_string()))
            .unwrap();
        let reply = self.router.clone().oneshot(req).await.unwrap();
        let got = reply.status().as_u16();
        let data = reply.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(got, status, "{method} {path} {data:?}");
        if method == "HEAD" {
            assert!(data.is_empty());
            return Value::Null;
        }
        serde_json::from_slice(&data).unwrap()
    }
    async fn get(&self, path: &str) -> Value {
        self.request("GET", path, &Value::Null, 200).await
    }
}

fn publication(version: &str, description: &str) -> Value {
    let name = "@acme/widget";
    let data=json!({"name":name,"version":version,"description":description,"dependencies":{"dep":"1.0.0"},"scripts":{"postinstall":"never"}}).to_string();
    let mut tar = tar::Builder::new(GzEncoder::new(vec![], Compression::fast()));
    let mut header = tar::Header::new_gnu();
    header.set_size(data.len() as u64);
    header.set_mode(0o644);
    tar.append_data(&mut header, "package/package.json", data.as_bytes())
        .unwrap();
    let bytes = tar.into_inner().unwrap().finish().unwrap();
    json!({"name":name,"versions":{(version):{"name":name,"version":version,"description":"fake"}},
        "_attachments":{(format!("{name}-{version}.tgz")):{"data":STANDARD.encode(&bytes),"content_type":"application/octet-stream","length":bytes.len()}}})
}

#[tokio::test]
async fn metadata_is_authoritative_and_tagged_versions_are_immutable() {
    let r = Registry::new().await;
    let first = publication("1.2.3+build", "original");
    r.request("PUT", URL, &first, 201).await;
    let doc = r.get("/npm/js/@acme/widget").await;
    assert_eq!(doc["dist-tags"], json!({"latest":"1.2.3"}));
    assert_eq!(doc["description"], "original");
    let v = &doc["versions"]["1.2.3"];
    assert_eq!(v["version"], "1.2.3+build");
    assert_eq!(
        v["dist"]["tarball"],
        "https://packages.example/base/npm/js/@acme/widget/-/widget-1.2.3+build.tgz"
    );
    assert_eq!(v["dist"]["shasum"].as_str().unwrap().len(), 40);
    assert!(v["scripts"].is_null());
    assert_eq!(&r.get(&format!("{URL}/1.2.3")).await, v);
    let short = r.get(&format!("{URL}?short")).await;
    assert!(short.get("time").is_none());
    assert!(short["versions"]["1.2.3"].get("description").is_none());
    assert_eq!(
        short["versions"]["1.2.3"]["dependencies"],
        v["dependencies"]
    );
    r.request(
        "HEAD",
        &format!("{URL}/-/widget-1.2.3+build.tgz"),
        &Value::Null,
        200,
    )
    .await;
    for duplicate in [first, publication("1.2.3+other", "different")] {
        assert_eq!(
            r.request("PUT", URL, &duplicate, 409).await["code"],
            "VERSION_EXISTS"
        );
    }
    let mut next = publication("1.2.4-beta.1", "second");
    next["dist-tags"] = json!({"next":"1.2.4-beta.1"});
    r.request("PUT", URL, &next, 201).await;
    let tags = r.get(TAG).await;
    assert_eq!(tags, json!({"latest":"1.2.3","next":"1.2.4-beta.1"}));
    for (method, tag, status, code) in [
        ("DELETE", "latest", 400, "DIST_TAG_PROTECTED"),
        ("PUT", "1.x", 400, "DIST_TAG_INVALID"),
        ("PUT", "next", 404, "VERSION_NOT_FOUND"),
        ("DELETE", "missing", 404, "PACKAGE_NOT_FOUND"),
    ] {
        assert_eq!(
            r.request(method, &format!("{TAG}/{tag}"), &json!("5.0.0"), status)
                .await["code"],
            code
        );
    }
    assert_eq!(tags, r.get(TAG).await);
    for path in [
        "/npm/js/%2540acme%252fwidget",
        "/npm/js/@acme//widget",
        "/npm/js/../widget",
        "/npm/js/a%00",
        "/npm/js/-/v1/search",
        "/npm/js/@acme/widget/-/other.tgz",
    ] {
        r.request("GET", path, &Value::Null, 404).await;
    }
}

#[tokio::test]
async fn rejection_is_audited_and_does_not_publish_or_leave_staging() {
    let r = Registry::new().await;
    let doc = publication("1.0.0", "first");
    let mut bad = doc.clone();
    bad["_attachments"]["@acme/widget-1.0.0.tgz"]["data"] = json!("AAAA");
    bad["_attachments"]["@acme/widget-1.0.0.tgz"]["length"] = json!(3);
    assert_eq!(
        r.request("PUT", URL, &bad, 400).await["code"],
        "TARBALL_INVALID"
    );
    bad = doc.clone();
    bad["dist-tags"] = json!({"next":"2.0.0"});
    assert_eq!(
        r.request("PUT", URL, &bad, 404).await["code"],
        "VERSION_NOT_FOUND"
    );
    r.store
        .set_feed_quota(
            &r.feed,
            FeedQuota {
                max_storage_bytes: Some(1),
                max_versions: None,
            },
            "test",
        )
        .await
        .unwrap();
    assert_eq!(
        r.request("PUT", URL, &doc, 413).await["code"],
        "FEED_QUOTA_STORAGE"
    );
    assert_eq!(r.store.feed_usage(&r.feed).await.unwrap().versions, 0);
    assert_eq!(
        std::fs::read_dir(r.store.blobs().staging_dir())
            .unwrap()
            .count(),
        0
    );
    let rows = r
        .store
        .list_audit(&AuditQuery {
            feed_id: Some(r.feed.id),
            action_prefix: Some("package.publish".into()),
            limit: 10,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(rows.len(), 3);
    assert!(
        rows.iter().all(|row| row.outcome == "denied"
            && row.actor.as_deref().unwrap().contains("admin (token "))
    );
    r.store
        .set_feed_quota(
            &r.feed,
            FeedQuota {
                max_storage_bytes: None,
                max_versions: Some(1),
            },
            "test",
        )
        .await
        .unwrap();
    r.request("PUT", URL, &doc, 201).await;
    assert_eq!(
        r.request("PUT", URL, &publication("2.0.0", "second"), 403)
            .await["code"],
        "FEED_QUOTA_VERSIONS"
    );
    assert_eq!(r.get(TAG).await, json!({"latest":"1.0.0"}));
}
