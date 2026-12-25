//! `POST /api/v1/documents/import`：校验正文并把 `documents.import` 写入持久任务队列。

use super::*;

#[derive(Debug, Deserialize)]
pub(super) struct DocumentsImportRequest {
    pub(super) filename: String,
    pub(super) text: String,
    #[serde(default)]
    pub(super) import_key: Option<String>,
}

/// [修改内容→影响范围→验证方式] 校验上传文本与文件名，写入受控 imports/items 目录并
/// 通过公开 `job::enqueue` 入队 `documents.import`；鉴权沿用路由层中间件。
/// 由 `http::import::tests` 与端到端任务执行测试覆盖。
pub(super) async fn documents_import_post(
    State(service): State<HttpService>,
    Extension(principal): Extension<Principal>,
    Json(request): Json<DocumentsImportRequest>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    if request.filename.trim().is_empty() {
        return Err(super::error(
            StatusCode::BAD_REQUEST,
            EngineError::InvalidData("filename must not be empty".into()),
        ));
    }
    if let Some(extension) = std::path::Path::new(&request.filename)
        .extension()
        .and_then(|value| value.to_str())
    {
        let ext = extension.to_ascii_lowercase();
        if !matches!(ext.as_str(), "md" | "markdown" | "txt") {
            return Err(super::error(
                StatusCode::BAD_REQUEST,
                EngineError::InvalidData(format!(
                    "unsupported import file extension `{ext}`; expected md/markdown/txt"
                )),
            ));
        }
    }
    super::jobs::validate_import_text(&request.text).map_err(search_error)?;

    let owner = principal.actor();
    let job = service
        .write(move |store| {
            let prepared = super::jobs::prepare_import_markdown(
                store.root(),
                &request.filename,
                &request.text,
                request.import_key.as_deref(),
            )
            .map_err(search_error)?;
            let _ = prepared;
            let params = json!({
                "filename": request.filename,
                "text": request.text,
                "import_key": request.import_key,
            });
            gswiki_engine::job::enqueue(store, "documents.import", params, &owner)
                .map_err(search_error)
        })
        .await?;

    Ok((
        StatusCode::ACCEPTED,
        Json(json!({
            "job_id": job.job_id,
            "kind": job.kind,
            "state": job.state,
        })),
    ))
}

#[cfg(test)]
mod tests {
    use super::super::jobs::execute_job;
    use super::*;

    fn local_principal() -> Principal {
        Principal::Local {
            capabilities: BTreeSet::new(),
            owner: true,
        }
    }

    #[tokio::test]
    async fn http_documents_import_enqueues_and_runs_safely() {
        let directory = tempfile::tempdir().unwrap();
        let service = HttpService::new(directory.path()).unwrap();
        let text =
            "高山气象站夜间巡检规程：值守人员需核对风速阈值与蓄电池余量，确认遥测回传连续完整。";
        let (status, Json(body)) = documents_import_post(
            State(service.clone()),
            Extension(local_principal()),
            Json(DocumentsImportRequest {
                filename: "../outside/气象 报告.md".into(),
                text: text.into(),
                import_key: Some("wx-report".into()),
            }),
        )
        .await
        .unwrap();

        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(body["kind"], "documents.import");
        assert_eq!(body["state"], "queued");
        let job_id = body["job_id"].as_str().unwrap().to_owned();

        let items_dir = directory.path().join("imports").join("items");
        let files: Vec<_> = std::fs::read_dir(&items_dir).unwrap().collect();
        assert_eq!(files.len(), 1);
        assert!(!directory.path().join("outside").exists());
        let stored_name = files[0]
            .as_ref()
            .unwrap()
            .file_name()
            .to_string_lossy()
            .to_string();
        assert!(stored_name.ends_with(".md") && !stored_name.contains("气象"));

        let claimed = {
            let mut store = service.pool.writer();
            let queued = gswiki_engine::job::get(&store, &job_id).unwrap().unwrap();
            assert_eq!(queued.params["import_key"], "wx-report");
            assert_eq!(queued.params["text"], text);
            gswiki_engine::job::claim_next(&mut store, "test-worker")
                .unwrap()
                .unwrap()
        };
        let result =
            execute_job(&service.pool, directory.path(), &service.models, &claimed).unwrap();
        assert_eq!(result["source_kind"], "real");
        assert!(result["first_knowledge_id"].is_string());
    }

    #[tokio::test]
    async fn http_documents_import_rejects_bad_requests_with_400() {
        let directory = tempfile::tempdir().unwrap();
        let service = HttpService::new(directory.path()).unwrap();
        let long_text = "x".repeat(256 * 1024 + 1);
        for (filename, text) in [
            ("   ".to_owned(), "正文内容充足但不允许空文件名".to_owned()),
            ("note.md".to_owned(), "   ".to_owned()),
            ("note.md".to_owned(), long_text),
            (
                "payload.exe".to_owned(),
                "可执行文件扩展名不应被当作markdown导入".to_owned(),
            ),
        ] {
            let error = documents_import_post(
                State(service.clone()),
                Extension(local_principal()),
                Json(DocumentsImportRequest {
                    filename,
                    text,
                    import_key: None,
                }),
            )
            .await
            .unwrap_err();
            assert_eq!(error.0, StatusCode::BAD_REQUEST);
        }
    }
}
