//! 文件系统视图端点（/k、/evidence、/proposals）。

use super::*;

#[derive(Debug, Deserialize)]
pub(super) struct FsQuery {
    path: String,
}

pub(super) fn fs_status(error: gswiki_engine::fs::FsError) -> axum::http::StatusCode {
    match error {
        gswiki_engine::fs::FsError::NotFound(_) => axum::http::StatusCode::NOT_FOUND,
        gswiki_engine::fs::FsError::ReadOnly(_) => axum::http::StatusCode::FORBIDDEN,
        gswiki_engine::fs::FsError::Invalid(_) => axum::http::StatusCode::BAD_REQUEST,
    }
}

pub(super) async fn fs_list(
    State(service): State<HttpService>,
    Query(query): Query<FsQuery>,
) -> ApiResult<Json<Value>> {
    let path = gswiki_engine::fs::parse(&query.path).map_err(|error| {
        let code = error.code().to_owned();
        self::error(fs_status(error), code)
    })?;
    service
        .read(move |store| match gswiki_engine::fs::list(store, &path) {
            Ok(Ok(listing)) => Ok(Json(serde_json::to_value(listing).map_err(internal)?)),
            Ok(Err(error)) => Err({
                let code = error.code().to_owned();
                self::error(fs_status(error), code)
            }),
            Err(error) => Err(search_error(error)),
        })
        .await
}

#[derive(Debug, Deserialize)]
pub(super) struct FsWriteRequest {
    path: String,
    content: String,
}

pub(super) async fn fs_write(
    State(service): State<HttpService>,
    Json(request): Json<FsWriteRequest>,
) -> ApiResult<Json<Value>> {
    let path = gswiki_engine::fs::parse(&request.path).map_err(|error| {
        let code = error.code().to_owned();
        self::error(fs_status(error), code)
    })?;
    service
        .write(
            move |store| match gswiki_engine::fs::write(store, &path, &request.content) {
                Ok(Ok(submitted)) => Ok(Json(serde_json::to_value(submitted).map_err(internal)?)),
                Ok(Err(error)) => Err({
                    let code = error.code().to_owned();
                    self::error(fs_status(error), code)
                }),
                Err(error) => Err(search_error(error)),
            },
        )
        .await
}

pub(super) async fn fs_proposals(State(service): State<HttpService>) -> ApiResult<Json<Value>> {
    service
        .read(move |store| {
            let items = gswiki_engine::fs::submissions(store, 100).map_err(search_error)?;
            Ok(Json(json!({"count": items.len(), "proposals": items})))
        })
        .await
}

/// Read one staged submission, content included: the reviewer must see the file before
/// approving it, not only its metadata.
pub(super) async fn fs_proposal(
    State(service): State<HttpService>,
    AxumPath(proposal_id): AxumPath<String>,
) -> ApiResult<Json<Value>> {
    service
        .read(move |store| {
            match gswiki_engine::fs::read_proposal(store, &proposal_id).map_err(search_error)? {
                Some(view) => Ok(Json(serde_json::to_value(view).map_err(internal)?)),
                None => Err(self::error(StatusCode::NOT_FOUND, "ENOENT".to_owned())),
            }
        })
        .await
}

/// Approve a staged submission: the only HTTP path from a proposal into Canonical.
///
/// Admin-gated by the router-wide `require_admin` layer like every other mutation.
/// Idempotent by construction (see `fs::approve`), so a retried request is safe.
pub(super) async fn fs_approve(
    State(service): State<HttpService>,
    AxumPath(proposal_id): AxumPath<String>,
) -> ApiResult<Json<Value>> {
    service
        .write(move |store| {
            let approved = gswiki_engine::fs::approve(store, &proposal_id).map_err(search_error)?;
            Ok(Json(serde_json::to_value(approved).map_err(internal)?))
        })
        .await
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct FsRejectRequest {
    reason: Option<String>,
}

pub(super) async fn fs_reject(
    State(service): State<HttpService>,
    AxumPath(proposal_id): AxumPath<String>,
    Json(request): Json<FsRejectRequest>,
) -> ApiResult<Json<Value>> {
    service
        .write(move |store| {
            let rejected = gswiki_engine::fs::reject(
                store,
                &proposal_id,
                request.reason.as_deref().unwrap_or_default(),
            )
            .map_err(search_error)?;
            Ok(Json(serde_json::to_value(rejected).map_err(internal)?))
        })
        .await
}

pub(super) async fn fs_read(
    State(service): State<HttpService>,
    Query(query): Query<FsQuery>,
) -> ApiResult<Json<Value>> {
    let path = gswiki_engine::fs::parse(&query.path).map_err(|error| {
        let code = error.code().to_owned();
        self::error(fs_status(error), code)
    })?;
    let id = match path {
        gswiki_engine::fs::FsPath::Object(id) => id,
        // A reviewer has to read the submitted file before deciding on it.
        gswiki_engine::fs::FsPath::Proposal(name) => {
            let view = service
                .read(move |store| {
                    gswiki_engine::fs::read_proposal(store, &name)
                        .map_err(search_error)
                        .and_then(|found| {
                            found.map_or_else(
                                || Err(self::error(StatusCode::NOT_FOUND, "ENOENT".to_owned())),
                                |view| Ok(Json(serde_json::to_value(view).map_err(internal)?)),
                            )
                        })
                })
                .await?;
            return Ok(view);
        }
        _ => {
            return Err(self::error(
                StatusCode::BAD_REQUEST,
                "EISDIR: read /index or /domains via fs/list".to_owned(),
            ))
        }
    };
    service
        .read(move |store| match gswiki_engine::fs::read(store, &id) {
            Ok(Ok(content)) => Ok(Json(json!({"path": query.path, "content": content}))),
            Ok(Err(error)) => Err({
                let code = error.code().to_owned();
                self::error(fs_status(error), code)
            }),
            Err(error) => Err(search_error(error)),
        })
        .await
}
