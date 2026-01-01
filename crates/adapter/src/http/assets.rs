//! 资产端点：导入、元数据、文本、缩略图与 Range 读取。

use super::*;

#[derive(Debug, Deserialize)]
pub(super) struct AssetListQuery {
    kind: Option<String>,
    limit: Option<u32>,
}

pub(super) async fn asset_list(
    State(service): State<HttpService>,
    Query(query): Query<AssetListQuery>,
) -> ApiResult<Json<Value>> {
    service
        .read(move |store| {
            let assets =
                gswiki_engine::list_assets(store, query.kind.as_deref(), query.limit.unwrap_or(50))
                    .map_err(search_error)?;
            Ok(Json(json!({"count": assets.len(), "assets": assets})))
        })
        .await
}

#[derive(Debug, Deserialize)]
pub(super) struct AssetIngestRequest {
    /// Absolute path on the server host.
    path: String,
    /// Optional document/section to attach the asset to.
    document_id: Option<String>,
    section_index: Option<i64>,
}

/// Filesystem roots an asset import may read from.
///
/// Default: `<data-root>/imports`. `GSWIKI_IMPORT_ROOTS` (colon separated) overrides it
/// for deployments that keep media elsewhere. The capability layer replaces this
/// environment variable; the invariant — a request cannot name an arbitrary host path —
/// does not change.
pub(super) fn import_roots(data_root: &std::path::Path) -> Vec<std::path::PathBuf> {
    let configured = std::env::var("GSWIKI_IMPORT_ROOTS").ok();
    let parsed: Vec<std::path::PathBuf> = configured
        .as_deref()
        .map(|value| {
            value
                .split(':')
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .map(std::path::PathBuf::from)
                .collect()
        })
        .unwrap_or_default();
    if parsed.is_empty() {
        vec![data_root.join("imports")]
    } else {
        parsed
    }
}

/// True when `path` resolves inside one of `roots` after canonicalisation.
///
/// Canonicalising both sides is what rejects `..`, `a/../../b` and symlinks that point
/// outside; a lexical prefix check would pass all three. A path that does not exist is
/// also rejected, so the answer is not an existence oracle.
pub(super) fn path_within_roots(path: &std::path::Path, roots: &[std::path::PathBuf]) -> bool {
    let Ok(canonical) = std::fs::canonicalize(path) else {
        return false;
    };
    roots.iter().any(|root| {
        std::fs::canonicalize(root)
            .map(|root| canonical.starts_with(&root))
            .unwrap_or(false)
    })
}

/// Map an import failure to a stable code.
///
/// The previous path returned the SQLite/OS error verbatim, which told an unauthenticated
/// caller whether a host path exists and what its layout is. Detail goes to the log.
pub(super) fn ingest_error(error: EngineError) -> (StatusCode, Json<Value>) {
    eprintln!("asset ingest failed: {error}");
    let status = match error {
        EngineError::InvalidData(_) | EngineError::InvalidState(_) => StatusCode::BAD_REQUEST,
        EngineError::NotFound(_) => StatusCode::NOT_FOUND,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    let code = match status {
        StatusCode::BAD_REQUEST => "EINGEST",
        StatusCode::NOT_FOUND => "ENOENT",
        _ => "EIO",
    };
    self::error(status, code)
}

pub(super) async fn asset_ingest(
    State(service): State<HttpService>,
    Json(request): Json<AssetIngestRequest>,
) -> ApiResult<Json<Value>> {
    // The allowed roots are resolved from process configuration, never from the request:
    // a caller-supplied path is a *name inside* a root, not a host path.
    let roots = import_roots(&service.root());
    service
        .write(move |store| {
            let path = std::path::PathBuf::from(&request.path);
            if !path_within_roots(&path, &roots) {
                return Err(self::error(
                    StatusCode::FORBIDDEN,
                    "EOUTSIDE: import path is outside the allowed roots",
                ));
            }
            let outcome = gswiki_engine::ingest_file(store, &path).map_err(ingest_error)?;
            if let (Some(document_id), Some(section_index)) =
                (request.document_id, request.section_index)
            {
                gswiki_engine::attach_to_section(
                    store,
                    &document_id,
                    section_index,
                    &outcome.asset.asset_id,
                    "inline",
                )
                .map_err(search_error)?;
            }
            Ok(Json(serde_json::to_value(outcome).map_err(internal)?))
        })
        .await
}

pub(super) async fn asset_meta(
    State(service): State<HttpService>,
    AxumPath(asset_id): AxumPath<String>,
) -> ApiResult<Json<Value>> {
    service
        .read(move |store| {
            gswiki_engine::validate_asset_id(&asset_id).map_err(search_error)?;
            let asset = gswiki_engine::load_asset(store, &asset_id)
                .map_err(search_error)?
                .ok_or_else(|| {
                    self::error(
                        StatusCode::NOT_FOUND,
                        gswiki_engine::EngineError::NotFound(format!("asset {asset_id}")),
                    )
                })?;
            let texts = gswiki_engine::load_texts(store, &asset_id).map_err(search_error)?;
            Ok(Json(json!({"asset": asset, "texts": texts})))
        })
        .await
}

pub(super) async fn asset_text(
    State(service): State<HttpService>,
    AxumPath(asset_id): AxumPath<String>,
) -> ApiResult<Json<Value>> {
    service
        .read(move |store| {
            gswiki_engine::validate_asset_id(&asset_id).map_err(search_error)?;
            let texts = gswiki_engine::load_texts(store, &asset_id).map_err(search_error)?;
            Ok(Json(serde_json::to_value(texts).map_err(internal)?))
        })
        .await
}

/// Serve the raw asset with range support so video can seek.
pub(super) async fn asset_get(
    State(service): State<HttpService>,
    AxumPath(asset_id): AxumPath<String>,
    request: Request<Body>,
) -> ApiResult<Response> {
    let located = service
        .read(move |store| {
            gswiki_engine::validate_asset_id(&asset_id).map_err(search_error)?;
            let asset = gswiki_engine::load_asset(store, &asset_id)
                .map_err(search_error)?
                .ok_or_else(|| {
                    self::error(
                        StatusCode::NOT_FOUND,
                        gswiki_engine::EngineError::NotFound(format!("asset {asset_id}")),
                    )
                })?;
            let path = gswiki_engine::asset_path(store, &asset);
            Ok((asset.mime.clone(), asset.kind.clone(), path))
        })
        .await?;
    let (mime, kind, path) = located;
    let response = serve_file_with_range(&path, &mime, &kind, request).await?;
    Ok(response)
}

pub(super) async fn asset_thumb(
    State(service): State<HttpService>,
    AxumPath(asset_id): AxumPath<String>,
    request: Request<Body>,
) -> ApiResult<Response> {
    let located = service
        .read(move |store| {
            gswiki_engine::validate_asset_id(&asset_id).map_err(search_error)?;
            let asset = gswiki_engine::load_asset(store, &asset_id)
                .map_err(search_error)?
                .ok_or_else(|| {
                    self::error(
                        StatusCode::NOT_FOUND,
                        gswiki_engine::EngineError::NotFound(format!("asset {asset_id}")),
                    )
                })?;
            // Fall back to the original bytes when no thumbnail was generated.
            let path = gswiki_engine::thumbnail_path(store, &asset)
                .unwrap_or_else(|| gswiki_engine::asset_path(store, &asset));
            Ok(path)
        })
        .await?;
    serve_file_with_range(&located, "image/webp", "image", request).await
}

/// Serve a file honouring `Range`, and force attachment disposition for formats
/// a browser could execute.
pub(super) async fn serve_file_with_range(
    path: &std::path::Path,
    mime: &str,
    kind: &str,
    request: Request<Body>,
) -> ApiResult<Response> {
    let metadata = tokio::fs::metadata(path)
        .await
        .map_err(|error| internal(format!("asset read failed: {error}")))?;
    let total = metadata.len();
    let range = request
        .headers()
        .get(axum::http::header::RANGE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| parse_range(value, total));

    let disposition = if matches!(kind, "image" | "video" | "audio") {
        "inline"
    } else {
        "attachment"
    };
    let mut response = match range {
        Some((start, end)) => {
            let bytes = read_range(path, start, end).await?;
            let mut response = Response::new(Body::from(bytes));
            *response.status_mut() = StatusCode::PARTIAL_CONTENT;
            response.headers_mut().insert(
                axum::http::header::CONTENT_RANGE,
                HeaderValue::from_str(&format!("bytes {start}-{end}/{total}")).map_err(internal)?,
            );
            response
        }
        None => {
            // Stream instead of reading the whole file into memory: asset reads are
            // unauthenticated only locally, but a 2 GiB object would still move the whole
            // file into the process heap for every concurrent request.
            let file = tokio::fs::File::open(path)
                .await
                .map_err(|error| internal(format!("asset open failed: {error}")))?;
            Response::new(Body::from_stream(tokio_util::io::ReaderStream::new(file)))
        }
    };
    if range.is_none() {
        response.headers_mut().insert(
            axum::http::header::CONTENT_LENGTH,
            HeaderValue::from_str(&total.to_string()).map_err(internal)?,
        );
    }
    let headers = response.headers_mut();
    headers.insert(
        axum::http::header::CONTENT_TYPE,
        HeaderValue::from_str(mime).map_err(internal)?,
    );
    headers.insert(
        axum::http::header::ACCEPT_RANGES,
        HeaderValue::from_static("bytes"),
    );
    headers.insert(
        axum::http::header::CONTENT_DISPOSITION,
        HeaderValue::from_str(disposition).map_err(internal)?,
    );
    headers.insert(
        axum::http::header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=31536000, immutable"),
    );
    Ok(response)
}

/// Parse a single `bytes=start-end` range. Multi-range requests fall back to a
/// full response, which is always a valid answer.
pub(super) fn parse_range(value: &str, total: u64) -> Option<(u64, u64)> {
    let spec = value.strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None;
    }
    let (start, end) = spec.split_once('-')?;
    let start: u64 = start.trim().parse().ok()?;
    if start >= total {
        return None;
    }
    let end = if end.trim().is_empty() {
        total - 1
    } else {
        end.trim().parse::<u64>().ok()?.min(total - 1)
    };
    if end < start {
        return None;
    }
    Some((start, end))
}

pub(super) async fn read_range(path: &std::path::Path, start: u64, end: u64) -> ApiResult<Vec<u8>> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let mut file = tokio::fs::File::open(path)
        .await
        .map_err(|error| internal(format!("asset open failed: {error}")))?;
    file.seek(std::io::SeekFrom::Start(start))
        .await
        .map_err(|error| internal(format!("asset seek failed: {error}")))?;
    let length = (end - start + 1) as usize;
    let mut buffer = vec![0u8; length];
    file.read_exact(&mut buffer)
        .await
        .map_err(|error| internal(format!("asset read failed: {error}")))?;
    Ok(buffer)
}
