//! Basic-authenticated Simple API and streaming Twine uploads.
use crate::{
    AppState,
    auth::{Surface, resolve_feed},
    nuget_api::ApiError,
    ops::metrics,
};
use axum::{
    Extension,
    body::Body,
    extract::{FromRequest, Multipart, Request, State, multipart::MultipartError},
    http::{Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use onepack_core::{Access, AuthContext, Feed, FeedFormat, PublishError};
use onepack_pypi::{self as pypi, Distribution, Error};
use onepack_storage::StagedBlob;
use percent_encoding::percent_decode_str;
use std::{
    collections::HashMap,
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
fn reject(e: Error) -> ApiError {
    let msg = match e {
        Error::Limit => "inspection budget exceeded",
        Error::Path => "unsafe archive entry",
        Error::Body => "invalid upload fields or digest",
        Error::Filename => "invalid or inconsistent distribution filename",
        Error::Metadata => "invalid or inconsistent distribution metadata",
        Error::Wheel => "invalid wheel",
        Error::Sdist => "invalid source distribution",
    };
    ApiError::Coded(
        if e == Error::Limit {
            StatusCode::PAYLOAD_TOO_LARGE
        } else {
            StatusCode::BAD_REQUEST
        },
        e.code(),
        msg.into(),
    )
}

pub async fn handle(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<Arc<AuthContext>>,
    req: Request,
) -> Response {
    let mut response = dispatch(&state, &auth, req)
        .await
        .unwrap_or_else(|err| err.render(Surface::PyPi));
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("private, no-store"),
    );
    response
}

fn prefers_json(accept: &str) -> bool {
    let mut json = 0.0_f32;
    let mut html = 0.0_f32;
    for media in accept.split(',') {
        let mut params = media.split(';').map(str::trim);
        let kind = params.next().unwrap_or_default();
        let q = params
            .find_map(|s| s.strip_prefix("q="))
            .map_or(1., |s| s.parse::<f32>().unwrap_or(0.));
        match kind {
            "application/vnd.pypi.simple.v1+json" | "application/vnd.pypi.simple.latest+json" => {
                json = json.max(q)
            }
            "application/vnd.pypi.simple.v1+html" | "text/html" => html = html.max(q),
            _ => {}
        }
    }
    json > 0. && json >= html
}

async fn dispatch(state: &AppState, auth: &AuthContext, req: Request) -> Result<Response> {
    let path = req
        .uri()
        .path()
        .strip_prefix("/pypi/")
        .ok_or_else(missing)?;
    let (name, tail) = path.split_once('/').unwrap_or((path, ""));
    let post = req.method() == Method::POST && tail.is_empty();
    let access = if post { Access::Publish } else { Access::Read };
    let feed = resolve_feed(state, auth, name, access, Some(FeedFormat::PyPi)).await?;
    if post {
        let mut resource = None;
        let result = publish(state, auth, &feed, req, &mut resource).await;
        match &result {
            Ok(_) => metrics().record_upload("published"),
            Err(e) => {
                metrics().record_upload(
                    if matches!(e, ApiError::Coded(StatusCode::CONFLICT, ..)) {
                        "conflict"
                    } else {
                        "rejected"
                    },
                );
                if !matches!(e, ApiError::Quota(_)) {
                    state
                        .store
                        .record_denied(
                            "package.publish",
                            &auth.actor(),
                            Some(&feed),
                            resource.as_deref(),
                            e.parts().1,
                        )
                        .await;
                }
            }
        }
        return result;
    }
    if let Some(raw) = tail.strip_prefix("packages/")
        && matches!(*req.method(), Method::GET | Method::HEAD)
    {
        let file = percent_decode_str(raw)
            .decode_utf8()
            .map_err(|_| missing())?;
        let d = Distribution::parse(&file).map_err(|_| missing())?;
        let row = state
            .store
            .version_file(&feed, &d.name, &d.version, &file)
            .await?
            .ok_or_else(missing)?;
        if row.blocked {
            return Err(ApiError::Blocked);
        }
        let stream = state.store.blobs().open_blob(&row.sha256).await?;
        let body = if req.method() == Method::HEAD {
            Body::empty()
        } else {
            Body::from_stream(ReaderStream::new(stream))
        };
        return Ok((
            [
                (header::CONTENT_TYPE, "application/octet-stream".to_string()),
                (header::CONTENT_LENGTH, row.size.to_string()),
            ],
            body,
        )
            .into_response());
    }
    if req.method() != Method::GET {
        return Err(missing());
    }
    let json = prefers_json(
        req.headers()
            .get(header::ACCEPT)
            .and_then(|s| s.to_str().ok())
            .unwrap_or_default(),
    );
    let base = format!("{}/pypi/{}", state.public_url, feed.name);
    let path = tail.strip_suffix('/').unwrap_or(tail);
    let index = if path == "simple" {
        pypi::root(&base, state.store.project_names(&feed).await?, json)
    } else {
        let raw = path.strip_prefix("simple/").ok_or_else(missing)?;
        let key = pypi::package_key(
            &percent_decode_str(raw)
                .decode_utf8()
                .map_err(|_| missing())?,
        )
        .ok_or_else(missing)?;
        let rows = state.store.project_files(&feed, &key).await?;
        if rows.is_empty() {
            return Err(missing());
        }
        let mut files = Vec::new();
        for row in rows.into_iter().filter(|r| !r.blocked) {
            let metadata: serde_json::Value = serde_json::from_str(&row.metadata)
                .map_err(|_| ApiError::Internal("invalid file metadata".into()))?;
            files.push(pypi::File {
                filename: row.filename,
                sha256: row.sha256,
                requires_python: metadata["requires-python"].as_str().map(str::to_owned),
            });
        }
        pypi::project(&base, &key, files, json)
    };
    Ok((
        [
            (header::CONTENT_TYPE, index.media_type),
            (header::VARY, "Accept"),
        ],
        index.body,
    )
        .into_response())
}

fn multipart_error(e: MultipartError) -> ApiError {
    if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
        ApiError::PayloadTooLarge
    } else {
        reject(Error::Body)
    }
}

async fn receive(state: &AppState, req: Request) -> Result<(String, StagedBlob)> {
    let invalid = || reject(Error::Body);
    let mut form = Multipart::from_request(req, &())
        .await
        .map_err(|_| invalid())?;
    let mut fields = HashMap::new();
    let mut content = None;
    let mut remaining = 1 << 20;
    while let Some(mut field) = form.next_field().await.map_err(multipart_error)? {
        let key = field.name().ok_or_else(invalid)?.to_owned();
        if key == "content" {
            if content.is_some() {
                return Err(invalid());
            }
            let filename = field.file_name().ok_or_else(invalid)?.to_owned();
            Distribution::parse(&filename).map_err(reject)?;
            let mut writer = state
                .store
                .blobs()
                .begin_staging(state.limits.max_package_bytes)
                .await?;
            while let Some(chunk) = field.chunk().await.map_err(multipart_error)? {
                writer.write(&chunk).await?
            }
            content = Some((filename, writer.finish().await?));
        } else {
            let known = matches!(
                key.as_str(),
                ":action"
                    | "protocol_version"
                    | "name"
                    | "version"
                    | "filetype"
                    | "pyversion"
                    | "sha256_digest"
            );
            let mut data = Vec::new();
            while let Some(chunk) = field.chunk().await.map_err(multipart_error)? {
                if chunk.len() > remaining {
                    return Err(reject(Error::Limit));
                }
                remaining -= chunk.len();
                if known {
                    data.extend_from_slice(&chunk)
                }
            }
            if known
                && fields
                    .insert(key, String::from_utf8(data).map_err(|_| invalid())?)
                    .is_some()
            {
                return Err(invalid());
            }
        }
    }
    let (filename, staged) = content.ok_or_else(invalid)?;
    let get = |name: &str| fields.get(name).map(String::as_str).ok_or_else(invalid);
    if get(":action")? != "file_upload"
        || get("protocol_version")? != "1"
        || fields
            .get("sha256_digest")
            .is_some_and(|digest| !digest.eq_ignore_ascii_case(staged.sha256()))
    {
        return Err(invalid());
    }
    Distribution::parse(&filename)
        .map_err(reject)?
        .validate(
            get("name")?,
            get("version")?,
            get("filetype")?,
            get("pyversion")?,
        )
        .map_err(reject)?;
    Ok((filename, staged))
}

async fn publish(
    state: &AppState,
    auth: &AuthContext,
    feed: &Feed,
    req: Request,
    resource: &mut Option<String>,
) -> Result<Response> {
    let _slot = state
        .uploads
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError::Busy)?;
    let _active = metrics().upload_started();
    let (filename, staged) = tokio::time::timeout(state.limits.upload_timeout, receive(state, req))
        .await
        .map_err(|_| ApiError::UploadTimeout)??;
    let d = Distribution::parse(&filename).map_err(reject)?;
    *resource = Some(filename.clone());
    auth.check_publish(feed.id, &d.name)
        .map_err(ApiError::Forbidden)?;
    let permit = state
        .inspections
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| ApiError::Busy)?;
    let timeout = state.limits.inspection.timeout.min(Duration::from_secs(30));
    let (new, staged) = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let new = pypi::inspect(
            std::fs::File::open(staged.path())?,
            &filename,
            Instant::now() + timeout,
        )
        .map_err(reject)?;
        Ok::<_, ApiError>((new, staged))
    })
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))??;
    match state
        .store
        .publish_file(feed, &new, staged, &auth.actor())
        .await
    {
        Ok(()) | Err(PublishError::Conflict { identical: true }) => {
            Ok(StatusCode::OK.into_response())
        }
        Err(PublishError::Conflict { identical: false }) => Err(ApiError::Coded(
            StatusCode::CONFLICT,
            "VERSION_FILE_CONFLICT",
            "distribution filename already exists with different bytes".into(),
        )),
        Err(PublishError::QuotaExceeded(kind)) => Err(ApiError::Quota(kind)),
        Err(PublishError::StorageFull) => Err(ApiError::InsufficientStorage),
        Err(PublishError::Io(e)) => Err(e.into()),
        Err(PublishError::Database(e)) => Err(ApiError::Internal(e)),
    }
}
