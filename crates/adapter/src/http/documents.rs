//! 文档投影端点：列表、检索与单文档读取。

use super::*;

#[derive(Debug, Deserialize)]
pub(super) struct DocumentListQuery {
    limit: Option<u32>,
    query: Option<String>,
}

/// Reading entry point: browse documents derived from the raw import.
pub(super) async fn document_list(
    State(service): State<HttpService>,
    Query(query): Query<DocumentListQuery>,
) -> ApiResult<Json<Value>> {
    let text = query.query;
    let limit = query.limit.unwrap_or(60);
    service
        .read(move |store| {
            let documents = match text.as_deref().map(str::trim) {
                Some(text) if !text.is_empty() => {
                    gswiki_engine::search_documents(store, text, limit).map_err(search_error)?
                }
                _ => gswiki_engine::list_documents(store, limit).map_err(search_error)?,
            };
            Ok(Json(
                json!({ "documents": documents, "count": documents.len() }),
            ))
        })
        .await
}

#[derive(Debug, Deserialize)]
pub(super) struct DocumentSearchQuery {
    q: String,
    limit: Option<u32>,
}

pub(super) async fn document_search(
    State(service): State<HttpService>,
    Query(query): Query<DocumentSearchQuery>,
) -> ApiResult<Json<Value>> {
    service
        .read(move |store| {
            let documents =
                gswiki_engine::search_documents(store, &query.q, query.limit.unwrap_or(30))
                    .map_err(search_error)?;
            Ok(Json(
                json!({ "documents": documents, "count": documents.len() }),
            ))
        })
        .await
}

pub(super) async fn document_get(
    State(service): State<HttpService>,
    AxumPath(document_id): AxumPath<String>,
) -> ApiResult<Json<Value>> {
    service
        .read(move |store| {
            let document = gswiki_engine::load_document(store, &document_id)
                .map_err(|e| self::error(StatusCode::NOT_FOUND, e))?;
            Ok(Json(serde_json::to_value(&document).map_err(internal)?))
        })
        .await
}

/// Reverse lookup so a search hit can jump into the document that owns it.
pub(super) async fn knowledge_document(
    State(service): State<HttpService>,
    AxumPath(knowledge_id): AxumPath<String>,
) -> ApiResult<Json<Value>> {
    service
        .read(move |store| {
            match gswiki_engine::locate_knowledge(store, &knowledge_id).map_err(search_error)? {
                Some((document_id, section_index)) => Ok(Json(json!({
                    "document_id": document_id,
                    "section_index": section_index
                }))),
                None => Err(self::error(
                    StatusCode::NOT_FOUND,
                    gswiki_engine::EngineError::NotFound(format!("document for {knowledge_id}")),
                )),
            }
        })
        .await
}
