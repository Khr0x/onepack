//! Authenticated private npm endpoints. All names are decoded exactly once.
use crate::{
    AppState,
    auth::{Surface, resolve_feed},
    nuget_api::ApiError,
    ops::metrics,
};
use axum::{
    Extension, Json,
    body::{Body, to_bytes},
    extract::{Request, State},
    http::{Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use futures_util::StreamExt;
use onepack_core::{Access, AuthContext, Feed, FeedFormat, PublishError};
use onepack_npm as npm;
use onepack_storage::{PublicationTags, StagingError};
use percent_encoding::percent_decode_str;
use serde_json::json;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio_util::io::ReaderStream;

type Result<T> = std::result::Result<T, ApiError>;

fn missing() -> ApiError {
    ApiError::Coded(
        StatusCode::NOT_FOUND,
        "PACKAGE_NOT_FOUND",
        "package not found".into(),
    )
}

fn tag_target() -> ApiError {
    ApiError::Coded(
        StatusCode::NOT_FOUND,
        "VERSION_NOT_FOUND",
        "tag target not found".into(),
    )
}

fn rejection(err: npm::Error) -> ApiError {
    let code = err.code();
    let message = match err {
        npm::Error::Io(e) => return e.into(),
        npm::Error::TooLarge => return ApiError::PayloadTooLarge,
        npm::Error::Limit => {
            return ApiError::Coded(
                StatusCode::PAYLOAD_TOO_LARGE,
                code,
                "inspection budget exceeded".into(),
            );
        }
        npm::Error::Body => "invalid publication document",
        npm::Error::Path => "unsafe tarball entry",
        npm::Error::Tarball => "invalid tarball or package manifest",
        npm::Error::InvalidTag => "invalid distribution tag",
    };
    ApiError::Coded(StatusCode::BAD_REQUEST, code, message.into())
}

fn created() -> Response {
    (StatusCode::CREATED, Json(json!({"ok":true}))).into_response()
}

pub async fn handle(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<Arc<AuthContext>>,
    request: Request,
) -> Response {
    dispatch(&state, &auth, request)
        .await
        .unwrap_or_else(|e| e.render(Surface::Npm))
}

async fn dispatch(state: &AppState, auth: &AuthContext, request: Request) -> Result<Response> {
    let (parts, body) = request.into_parts();
    let path = parts.uri.path().strip_prefix("/npm/").ok_or_else(missing)?;
    let (feed_name, raw) = path.split_once('/').ok_or_else(missing)?;
    let method = parts.method;
    if method == Method::GET {
        match raw {
            "-/whoami" => {
                return Ok(Json(json!({"username":auth.principal.name.as_str()})).into_response());
            }
            "-/ping" => return Ok(Json(json!({})).into_response()),
            _ => {}
        }
    }
    let feed = resolve_feed(state, auth, feed_name, Access::Read, Some(FeedFormat::Npm)).await?;
    let (tags, rest) = raw
        .strip_prefix("-/package/")
        .map_or((false, raw), |r| (true, r));
    let mut segments = rest.split('/');
    let decode = |s: &str| {
        percent_decode_str(s)
            .decode_utf8()
            .map(|s| s.into_owned())
            .map_err(|_| missing())
    };
    let mut name = decode(segments.next().ok_or_else(missing)?)?;
    if name.starts_with('@') && !name.contains('/') {
        name.push('/');
        name.push_str(&decode(segments.next().ok_or_else(missing)?)?);
    }
    if !npm::valid_name(&name) {
        return Err(if method == Method::PUT {
            rejection(npm::Error::Body)
        } else {
            missing()
        });
    }
    let tail = segments.take(3).map(decode).collect::<Result<Vec<_>>>()?;
    if tags {
        return match tail.as_slice() {
            [kind] if kind == "dist-tags" && method == Method::GET => {
                let labels = state.store.tags(&feed, &name).await?;
                if labels.is_empty() && state.store.versions(&feed, &name).await?.is_empty() {
                    return Err(missing());
                }
                Ok(Json(labels).into_response())
            }
            [kind, tag]
                if kind == "dist-tags" && matches!(method, Method::PUT | Method::DELETE) =>
            {
                authorize(state, auth, &feed, &name, "package.tag").await?;
                change_tag(
                    state,
                    auth,
                    &feed,
                    &name,
                    tag,
                    method == Method::DELETE,
                    body,
                )
                .await
            }
            _ => Err(missing()),
        };
    }
    let base = format!("{}/npm/{}", state.public_url, feed.name);
    match tail.as_slice() {
        [] if method == Method::PUT => {
            authorize(state, auth, &feed, &name, "package.publish").await?;
            let json_type = parts
                .headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| {
                    v.split(';')
                        .next()
                        .unwrap_or_default()
                        .trim()
                        .eq_ignore_ascii_case("application/json")
                });
            let result = if json_type {
                publish(state, auth, &feed, &name, body).await
            } else {
                Err(rejection(npm::Error::Body))
            };
            match &result {
                Ok(_) => metrics().record_upload("published"),
                Err(ApiError::Coded(StatusCode::CONFLICT, ..)) => {
                    metrics().record_upload("conflict")
                }
                Err(e) => {
                    metrics().record_upload("rejected");
                    if !matches!(e, ApiError::Quota(_)) {
                        state
                            .store
                            .record_denied(
                                "package.publish",
                                &auth.actor(),
                                Some(&feed),
                                Some(&name),
                                e.parts().1,
                            )
                            .await;
                    }
                }
            }
            result
        }
        [] if method == Method::GET => {
            let short = parts
                .headers
                .get(header::ACCEPT)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|accept| accept.contains("application/vnd.npm.install-v1+json"));
            let (rows, tags) = state.store.versions_and_tags(&feed, &name).await?;
            if rows.is_empty() {
                return Err(missing());
            }
            let doc = npm::packument(rows, tags, &base, short).ok_or_else(invalid_metadata)?;
            Ok(([(header::VARY, "Accept")], Json(doc)).into_response())
        }
        [version] if method == Method::GET => {
            let key = npm::version_key(version).ok_or_else(missing)?;
            let row = state
                .store
                .version(&feed, &name, &key)
                .await?
                .ok_or_else(missing)?;
            Ok(
                Json(npm::manifest(&row, &base, false).ok_or_else(invalid_metadata)?)
                    .into_response(),
            )
        }
        [sep, file] if sep == "-" && matches!(method, Method::GET | Method::HEAD) => {
            let prefix = format!("{}-", name.rsplit('/').next().unwrap());
            let version = file
                .strip_prefix(&prefix)
                .and_then(|s| s.strip_suffix(".tgz"))
                .and_then(npm::version_key)
                .ok_or_else(missing)?;
            let row = state
                .store
                .version(&feed, &name, &version)
                .await?
                .ok_or_else(missing)?;
            if *file != npm::filename(&name, &row.full_version) {
                return Err(missing());
            }
            if row.blocked {
                return Err(ApiError::Blocked);
            }
            let stream = state.store.blobs().open_blob(&row.blob_sha256).await?;
            Ok((
                [
                    (header::CONTENT_TYPE, "application/octet-stream".to_string()),
                    (header::CONTENT_LENGTH, row.size.to_string()),
                ],
                Body::from_stream(ReaderStream::new(stream)),
            )
                .into_response())
        }
        _ => Err(missing()),
    }
}
fn invalid_metadata() -> ApiError {
    ApiError::Internal("invalid stored npm metadata".into())
}

async fn authorize(
    state: &AppState,
    auth: &AuthContext,
    feed: &Feed,
    name: &str,
    action: &str,
) -> Result<()> {
    if let Err(d) = auth.check_publish(feed.id, name) {
        state
            .store
            .record_denied(action, &auth.actor(), Some(feed), Some(name), d.code())
            .await;
        return Err(ApiError::Forbidden(d));
    }
    Ok(())
}

async fn change_tag(
    state: &AppState,
    auth: &AuthContext,
    feed: &Feed,
    name: &str,
    tag: &str,
    delete: bool,
    body: Body,
) -> Result<Response> {
    if !npm::valid_tag(tag) {
        return Err(rejection(npm::Error::InvalidTag));
    }
    if delete && tag == "latest" {
        return Err(ApiError::Coded(
            StatusCode::BAD_REQUEST,
            "DIST_TAG_PROTECTED",
            "latest cannot be deleted".into(),
        ));
    }
    let version = if delete {
        None
    } else {
        let bytes = tokio::time::timeout(state.limits.upload_timeout, to_bytes(body, 4096))
            .await
            .map_err(|_| ApiError::UploadTimeout)?
            .map_err(|_| rejection(npm::Error::Body))?;
        let raw =
            serde_json::from_slice::<String>(&bytes).map_err(|_| rejection(npm::Error::Body))?;
        Some(npm::version_key(&raw).ok_or_else(tag_target)?)
    };
    if !state
        .store
        .change_tag(feed, name, tag, version.as_deref(), &auth.actor())
        .await?
    {
        return Err(if delete { missing() } else { tag_target() });
    }
    Ok(if delete {
        Json(json!({"ok":true})).into_response()
    } else {
        created()
    })
}

async fn publish(
    state: &AppState,
    auth: &AuthContext,
    feed: &Feed,
    name: &str,
    body: Body,
) -> Result<Response> {
    let _slot = state
        .uploads
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError::Busy)?;
    let _active = metrics().upload_started();
    let max = state.limits.max_package_bytes;
    let receive = async {
        let mut input = state
            .store
            .blobs()
            .begin_staging(npm::body_limit(max))
            .await?;
        let mut stream = body.into_data_stream();
        while let Some(chunk) = stream.next().await {
            input
                .write(&chunk.map_err(|_| rejection(npm::Error::Body))?)
                .await?;
        }
        Ok::<_, ApiError>(input.finish().await?)
    };
    let input = tokio::time::timeout(state.limits.upload_timeout, receive)
        .await
        .map_err(|_| ApiError::UploadTimeout)??;
    let mut writer = state.store.blobs().begin_staging(max).await?;
    let permit = state
        .inspections
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| ApiError::Busy)?;
    let id = name.to_owned();
    let timeout = state.limits.inspection.timeout.min(Duration::from_secs(30));
    let (staged, new, targets) = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let deadline = Instant::now() + timeout;
        let runtime = tokio::runtime::Handle::current();
        let mut buffer = Vec::with_capacity(65536);
        let decoded = npm::decode(
            std::fs::File::open(input.path())?,
            &id,
            max,
            deadline,
            |chunk| {
                buffer.extend_from_slice(chunk);
                if buffer.len() >= 65536 {
                    runtime
                        .block_on(writer.write(&buffer))
                        .map_err(|e| match e {
                            StagingError::Io(e) => npm::Error::Io(e),
                            StagingError::TooLarge { .. } => npm::Error::TooLarge,
                        })?;
                    buffer.clear();
                }
                Ok(())
            },
        );
        if Instant::now() >= deadline {
            return Err(rejection(npm::Error::Limit));
        }
        let doc = decoded.map_err(rejection)?;
        runtime.block_on(writer.write(&buffer))?;
        let staged = runtime.block_on(writer.finish())?;
        let new = npm::inspect(
            std::fs::File::open(staged.path())?,
            &id,
            &doc.version,
            npm::Inspection {
                max_bytes: 512 << 20,
                max_entries: 50000,
                deadline,
            },
        )
        .map_err(rejection)?;
        Ok::<_, ApiError>((staged, new, doc.tags))
    })
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))??;
    for target in targets.values() {
        if target != &new.version_key && state.store.version(feed, name, target).await?.is_none() {
            return Err(tag_target());
        }
    }
    let tags = PublicationTags {
        targets,
        initial: Some("latest"),
    };
    match state
        .store
        .publish_with_tags(feed, &new, staged, Some(&auth.actor()), &tags)
        .await
    {
        Ok(()) => Ok(created()),
        Err(PublishError::Conflict { .. }) => Err(ApiError::Coded(
            StatusCode::CONFLICT,
            "VERSION_EXISTS",
            "version already exists".into(),
        )),
        Err(PublishError::QuotaExceeded(kind)) => Err(ApiError::Quota(kind)),
        Err(PublishError::StorageFull) => Err(ApiError::InsufficientStorage),
        Err(PublishError::Io(e)) => Err(e.into()),
        Err(PublishError::Database(e)) => Err(ApiError::Internal(e)),
    }
}
