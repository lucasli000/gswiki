//! 技能目录端点。

use super::*;

pub(super) async fn skill_list(State(service): State<HttpService>) -> ApiResult<Json<Value>> {
    service
        .read(|store| {
            let skills = gswiki_engine::skill::list(store, false).map_err(search_error)?;
            Ok(Json(json!({"count": skills.len(), "skills": skills})))
        })
        .await
}

pub(super) async fn skill_report(State(service): State<HttpService>) -> ApiResult<Json<Value>> {
    service
        .read(|store| {
            Ok(Json(
                gswiki_engine::skill::report(store).map_err(search_error)?,
            ))
        })
        .await
}

#[derive(Debug, Deserialize)]
pub(super) struct SkillSearchQuery {
    query: String,
    limit: Option<u32>,
}

pub(super) async fn skill_search(
    State(service): State<HttpService>,
    Query(query): Query<SkillSearchQuery>,
) -> ApiResult<Json<Value>> {
    service
        .read(move |store| {
            let hits = gswiki_engine::skill::search(store, &query.query, query.limit.unwrap_or(10))
                .map_err(search_error)?;
            Ok(Json(
                json!({"query": query.query, "count": hits.len(), "skills": hits}),
            ))
        })
        .await
}

pub(super) async fn skill_import(State(service): State<HttpService>) -> ApiResult<Json<Value>> {
    let sources = gswiki_engine::skill::default_sources();
    // Import writes, so it needs the writer connection: the read pool is read-only
    // and would fail with "attempt to write a readonly database".
    let report = service
        .write(move |store| {
            let report =
                gswiki_engine::skill::import(store, &sources, false).map_err(search_error)?;
            serde_json::to_value(report).map_err(internal)
        })
        .await?;
    Ok(Json(report))
}
