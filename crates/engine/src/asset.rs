//! Content-addressed asset store and media ingestion.
//!
//! The knowledge graph has been text-only. Real corpora also contain images,
//! PDFs, decks and spreadsheets, and they need three different things:
//!
//! - the bytes must be stored and served (streaming, with range support)
//! - whatever text they carry must be extracted so search can reach it
//! - the reading view must be able to embed them
//!
//! Bytes live on the filesystem keyed by their SHA-256; only metadata and
//! references live in SQLite. Storing media as blobs would bloat the database
//! and make backups unusable, while content addressing gives deduplication and
//! immutability for free.

use crate::{EngineError, Result, Store};
use chrono::Utc;
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// Upper bound on a single ingested asset. Video files are large, but an
/// unbounded ingest turns a typo into a full disk.
const MAX_ASSET_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Cap on extracted text kept for one asset. A spreadsheet with a million cells
/// must not become a million-token search document.
const MAX_EXTRACTED_CHARS: usize = 200_000;

/// Thumbnail width in pixels. Fixed width keeps the store small and predictable.
const THUMBNAIL_WIDTH: u32 = 480;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssetKind {
    Image,
    Pdf,
    Spreadsheet,
    Deck,
    Video,
    Audio,
    Text,
    Binary,
}

impl AssetKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::Pdf => "pdf",
            Self::Spreadsheet => "spreadsheet",
            Self::Deck => "deck",
            Self::Video => "video",
            Self::Audio => "audio",
            Self::Text => "text",
            Self::Binary => "binary",
        }
    }

    pub fn parse(value: &str) -> Self {
        match value {
            "image" => Self::Image,
            "pdf" => Self::Pdf,
            "spreadsheet" => Self::Spreadsheet,
            "deck" => Self::Deck,
            "video" => Self::Video,
            "audio" => Self::Audio,
            "text" => Self::Text,
            _ => Self::Binary,
        }
    }

    /// Whether this kind can be rendered inline by the reader.
    pub fn renderable(self) -> bool {
        matches!(
            self,
            Self::Image | Self::Pdf | Self::Spreadsheet | Self::Deck | Self::Video | Self::Audio
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Asset {
    pub asset_id: String,
    pub sha256: String,
    pub kind: String,
    pub mime: String,
    pub bytes: i64,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub duration_ms: Option<i64>,
    pub page_count: Option<i64>,
    pub source_path: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssetText {
    pub asset_id: String,
    pub kind: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IngestOutcome {
    pub asset: Asset,
    /// True when the identical bytes were already stored.
    pub deduplicated: bool,
    pub extracted_chars: usize,
    pub texts: Vec<String>,
    pub warnings: Vec<String>,
}

/// Resolve the on-disk root for asset bytes.
pub fn asset_root(store: &Store) -> PathBuf {
    store.root().join("assets")
}

fn shard_path(root: &Path, sha: &str) -> PathBuf {
    let prefix = &sha[..2.min(sha.len())];
    root.join(prefix).join(sha)
}

/// Ingest one file from disk.
pub fn ingest_file(store: &mut Store, path: &Path) -> Result<IngestOutcome> {
    let metadata = std::fs::metadata(path)
        .map_err(|error| EngineError::InvalidData(format!("read {}: {error}", path.display())))?;
    if !metadata.is_file() {
        return Err(EngineError::InvalidData(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    if metadata.len() > MAX_ASSET_BYTES {
        return Err(EngineError::InvalidData(format!(
            "{} exceeds the {} byte asset limit",
            path.display(),
            MAX_ASSET_BYTES
        )));
    }
    let bytes = std::fs::read(path)
        .map_err(|error| EngineError::InvalidData(format!("read {}: {error}", path.display())))?;
    ingest_bytes(store, &bytes, Some(path.to_string_lossy().into_owned()))
}

/// Ingest raw bytes, detecting the format from the content itself.
pub fn ingest_bytes(
    store: &mut Store,
    bytes: &[u8],
    source_path: Option<String>,
) -> Result<IngestOutcome> {
    if bytes.is_empty() {
        return Err(EngineError::InvalidData("asset is empty".into()));
    }
    let sha = hex::encode(Sha256::digest(bytes));
    let kind = detect_kind(bytes);
    let mime = detect_mime(bytes, kind);
    let root = asset_root(store);
    let target = shard_path(&root, &sha);
    let deduplicated = target.exists();
    if !deduplicated {
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // Write to a temporary sibling first so a crash never leaves a
        // half-written file under its final content address.
        let temporary = target.with_extension("partial");
        std::fs::write(&temporary, bytes)?;
        std::fs::rename(&temporary, &target)?;
    }

    let mut warnings = Vec::new();
    let mut width = None;
    let mut height = None;
    let duration_ms: Option<i64> = None;
    let mut page_count = None;
    let mut texts: Vec<(String, String)> = Vec::new();

    match kind {
        AssetKind::Image => match inspect_image(&target, &root, &sha) {
            Ok((w, h)) => {
                width = Some(i64::from(w));
                height = Some(i64::from(h));
            }
            Err(error) => warnings.push(format!("image inspection failed: {error}")),
        },
        AssetKind::Pdf => match inspect_pdf(&target, &root, &sha) {
            Ok((pages, text)) => {
                page_count = Some(pages);
                if !text.trim().is_empty() {
                    texts.push(("pdf_text".to_owned(), text));
                } else {
                    warnings.push("PDF has no text layer; pages were rasterized only".into());
                }
            }
            Err(error) => warnings.push(format!("pdf inspection failed: {error}")),
        },
        AssetKind::Spreadsheet => match extract_spreadsheet(&target) {
            Ok(text) => texts.push(("sheet".to_owned(), text)),
            Err(error) => warnings.push(format!("spreadsheet extraction failed: {error}")),
        },
        AssetKind::Deck => match extract_deck(&target, &root, &sha) {
            Ok((text, slides)) => {
                page_count = Some(slides);
                texts.push(("slide".to_owned(), text));
            }
            Err(error) => warnings.push(format!("deck extraction failed: {error}")),
        },
        _ => {}
    }

    let created_at = Utc::now().to_rfc3339();
    let asset_id = format!("ast_{}", &sha[..24]);
    let extracted_chars: usize = texts.iter().map(|(_, text)| text.chars().count()).sum();

    store.connection().execute(
        "INSERT INTO canonical_asset(
            asset_id,sha256,kind,mime,bytes,width,height,duration_ms,page_count,source_path,created_at
         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)
         ON CONFLICT(asset_id) DO UPDATE SET
            source_path=COALESCE(excluded.source_path, canonical_asset.source_path)",
        params![
            asset_id,
            sha,
            kind.as_str(),
            mime,
            bytes.len() as i64,
            width,
            height,
            duration_ms,
            page_count,
            source_path,
            created_at
        ],
    )?;
    for (text_kind, text) in &texts {
        let clipped: String = text.chars().take(MAX_EXTRACTED_CHARS).collect();
        store.connection().execute(
            "INSERT INTO canonical_asset_text(asset_id,kind,text) VALUES (?1,?2,?3)
             ON CONFLICT(asset_id,kind) DO UPDATE SET text=excluded.text",
            params![asset_id, text_kind, clipped],
        )?;
    }

    let asset = load_asset(store, &asset_id)?.ok_or_else(|| {
        EngineError::InvalidState(format!("asset {asset_id} disappeared after insert"))
    })?;
    Ok(IngestOutcome {
        asset,
        deduplicated,
        extracted_chars,
        texts: texts.into_iter().map(|(kind, _)| kind).collect(),
        warnings,
    })
}

/// Detect the asset kind from magic bytes rather than the file extension, which
/// is frequently wrong for exports and downloads.
pub fn detect_kind(bytes: &[u8]) -> AssetKind {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        return AssetKind::Image;
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return AssetKind::Image;
    }
    if bytes.len() > 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return AssetKind::Image;
    }
    if bytes.starts_with(b"GIF8") {
        return AssetKind::Image;
    }
    if bytes.starts_with(b"%PDF") {
        return AssetKind::Pdf;
    }
    if bytes.len() > 8 && &bytes[4..8] == b"ftyp" {
        return AssetKind::Video;
    }
    if bytes.len() > 12 && &bytes[4..8] == b"ftyp" {
        return AssetKind::Video;
    }
    if bytes.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        // Matroska / WebM; treat as video unless it is audio-only, which we
        // cannot tell without parsing tracks.
        return AssetKind::Video;
    }
    if bytes.starts_with(&[0x7F, b'E', b'L', b'F']) {
        return AssetKind::Binary;
    }
    if let Some(kind) = detect_ooxml(bytes) {
        return kind;
    }
    if bytes.starts_with(&[0xD0, 0xCF, 0x11, 0xE0]) {
        // Legacy Office binary format.
        return AssetKind::Binary;
    }
    if std::str::from_utf8(bytes).is_ok() {
        return AssetKind::Text;
    }
    AssetKind::Binary
}

/// Office Open XML files are ZIP containers; the entry names identify the type.
fn detect_ooxml(bytes: &[u8]) -> Option<AssetKind> {
    if !bytes.starts_with(b"PK\x03\x04") {
        return None;
    }
    let cursor = std::io::Cursor::new(bytes);
    let mut archive = zip::ZipArchive::new(cursor).ok()?;
    for index in 0..archive.len().min(64) {
        let Ok(entry) = archive.by_index(index) else {
            continue;
        };
        let Ok(name) = entry.name() else {
            continue;
        };
        let name = name.as_ref();
        if name.starts_with("xl/") {
            return Some(AssetKind::Spreadsheet);
        }
        if name.starts_with("ppt/") {
            return Some(AssetKind::Deck);
        }
        if name.starts_with("word/") {
            return Some(AssetKind::Text);
        }
    }
    None
}

fn detect_mime(bytes: &[u8], kind: AssetKind) -> String {
    match kind {
        AssetKind::Image => {
            if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
                "image/png".into()
            } else if bytes.starts_with(&[0xFF, 0xD8]) {
                "image/jpeg".into()
            } else if bytes.starts_with(b"GIF8") {
                "image/gif".into()
            } else {
                "image/webp".into()
            }
        }
        AssetKind::Pdf => "application/pdf".into(),
        AssetKind::Spreadsheet => {
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet".into()
        }
        AssetKind::Deck => {
            "application/vnd.openxmlformats-officedocument.presentationml.presentation".into()
        }
        AssetKind::Video => "video/mp4".into(),
        AssetKind::Audio => "audio/mpeg".into(),
        AssetKind::Text => "text/plain; charset=utf-8".into(),
        AssetKind::Binary => "application/octet-stream".into(),
    }
}

fn inspect_image(path: &Path, root: &Path, sha: &str) -> std::result::Result<(u32, u32), String> {
    let reader = image::ImageReader::open(path).map_err(|error| error.to_string())?;
    let reader = reader
        .with_guessed_format()
        .map_err(|error| error.to_string())?;
    let image = reader.decode().map_err(|error| error.to_string())?;
    let (width, height) = (image.width(), image.height());
    // Thumbnails are generated eagerly so the reader never waits on decode.
    let scale = THUMBNAIL_WIDTH as f32 / width as f32;
    let target_height = (height as f32 * scale).max(1.0) as u32;
    let thumb = image.thumbnail(THUMBNAIL_WIDTH, target_height);
    let thumb_path = shard_path(&root.join("thumb"), sha).with_extension("webp");
    if let Some(parent) = thumb_path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    thumb
        .save_with_format(&thumb_path, image::ImageFormat::WebP)
        .map_err(|error| error.to_string())?;
    Ok((width, height))
}

fn inspect_pdf(path: &Path, root: &Path, sha: &str) -> std::result::Result<(i64, String), String> {
    let info = std::process::Command::new("pdfinfo")
        .arg(path)
        .output()
        .map_err(|error| format!("pdfinfo unavailable: {error}"))?;
    if !info.status.success() {
        return Err(String::from_utf8_lossy(&info.stderr).into_owned());
    }
    let info_text = String::from_utf8_lossy(&info.stdout);
    let pages = info_text
        .lines()
        .find_map(|line| line.strip_prefix("Pages:"))
        .and_then(|value| value.trim().parse::<i64>().ok())
        .unwrap_or(0);

    // Text layer when the PDF has one; scanned PDFs fall back to rasterization.
    let mut text = String::new();
    if let Ok(output) = std::process::Command::new("pdftotext")
        .args(["-layout", &path.to_string_lossy(), "-"])
        .output()
    {
        if output.status.success() {
            text = String::from_utf8_lossy(&output.stdout).into_owned();
        }
    }

    // Render the first page as the cover thumbnail.
    let thumb_dir = root.join("thumb");
    std::fs::create_dir_all(&thumb_dir).map_err(|error| error.to_string())?;
    let output_base = thumb_dir.join(format!("{sha}-page"));
    let _ = std::process::Command::new("pdftoppm")
        .args([
            "-png",
            "-r",
            "72",
            "-f",
            "1",
            "-l",
            "1",
            &path.to_string_lossy(),
            &output_base.to_string_lossy(),
        ])
        .output();
    // pdftoppm appends -1.png to the base name; normalise it to the sharded path
    // the serving layer expects.
    let rendered = thumb_dir.join(format!("{sha}-page-1.png"));
    let target = shard_path(&thumb_dir, sha).with_extension("png");
    if rendered.exists() {
        if let Some(parent) = target.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::rename(&rendered, &target);
    }
    Ok((pages, text))
}

fn extract_spreadsheet(path: &Path) -> std::result::Result<String, String> {
    use calamine::{open_workbook_auto, Reader};
    let mut workbook = open_workbook_auto(path).map_err(|error| error.to_string())?;
    let mut out = String::new();
    let names = workbook.sheet_names().to_vec();
    for name in names {
        out.push_str(&format!("## 工作表：{name}\n\n"));
        let Ok(range) = workbook.worksheet_range(&name) else {
            continue;
        };
        let mut rows = 0usize;
        for row in range.rows() {
            if rows >= 500 {
                out.push_str("…（已截断，超过 500 行）\n");
                break;
            }
            let cells: Vec<String> = row.iter().map(cell_text).collect();
            if cells.iter().all(|cell| cell.is_empty()) {
                continue;
            }
            out.push_str(&cells.join(" | "));
            out.push('\n');
            rows += 1;
        }
        out.push('\n');
    }
    Ok(out)
}

fn cell_text(cell: &calamine::Data) -> String {
    use calamine::Data;
    match cell {
        Data::Empty => String::new(),
        Data::String(value) => value.clone(),
        Data::Float(value) => value.to_string(),
        Data::Int(value) => value.to_string(),
        Data::Bool(value) => value.to_string(),
        Data::DateTime(value) => value.to_string(),
        _ => String::new(),
    }
}

fn extract_deck(
    path: &Path,
    root: &Path,
    _sha: &str,
) -> std::result::Result<(String, i64), String> {
    let file = std::fs::File::open(path).map_err(|error| error.to_string())?;
    let mut archive = zip::ZipArchive::new(file).map_err(|error| error.to_string())?;

    // Slide order is defined by presentation.xml through relationship ids, but a
    // numeric sort on slideN.xml matches every deck we have seen and avoids a
    // second relationship parse.
    let mut slide_names: Vec<String> = (0..archive.len())
        .filter_map(|index| {
            archive
                .by_index(index)
                .ok()
                .and_then(|entry| entry.name().ok().map(|name| name.into_owned()))
        })
        .filter(|name| name.starts_with("ppt/slides/slide") && name.ends_with(".xml"))
        .collect();
    slide_names.sort_by_key(|name| {
        name.trim_start_matches("ppt/slides/slide")
            .trim_end_matches(".xml")
            .parse::<u32>()
            .unwrap_or(u32::MAX)
    });

    let mut text = String::new();
    for (order, name) in slide_names.iter().enumerate() {
        let mut xml = String::new();
        {
            use std::io::Read;
            let mut entry = archive.by_name(name).map_err(|error| error.to_string())?;
            entry
                .read_to_string(&mut xml)
                .map_err(|error| error.to_string())?;
        }
        let runs = extract_ppt_text_runs(&xml);
        text.push_str(&format!("## 第 {} 页\n\n", order + 1));
        if runs.is_empty() {
            text.push_str("（本页无文本）\n\n");
        } else {
            for run in runs {
                text.push_str(&run);
                text.push('\n');
            }
            text.push('\n');
        }
    }

    // Extract embedded media so slide images become readable assets.
    let media_names: Vec<String> = (0..archive.len())
        .filter_map(|index| {
            archive
                .by_index(index)
                .ok()
                .and_then(|entry| entry.name().ok().map(|name| name.into_owned()))
        })
        .filter(|name| name.starts_with("ppt/media/"))
        .collect();
    let media_dir = root.join("media");
    for name in media_names {
        let Some(file_name) = name.rsplit('/').next() else {
            continue;
        };
        let mut bytes = Vec::new();
        {
            use std::io::Read;
            let Ok(mut entry) = archive.by_name(&name) else {
                continue;
            };
            if entry.read_to_end(&mut bytes).is_err() {
                continue;
            }
        }
        if bytes.is_empty() {
            continue;
        }
        let media_sha = hex::encode(Sha256::digest(&bytes));
        let target = shard_path(&media_dir, &media_sha).join(file_name);
        if let Some(parent) = target.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(&target, &bytes);
    }

    Ok((text, slide_names.len() as i64))
}

/// Pull `<a:t>text</a:t>` runs out of a slide's XML.
fn extract_ppt_text_runs(xml: &str) -> Vec<String> {
    let mut runs = Vec::new();
    let mut cursor = 0usize;
    while let Some(start) = xml[cursor..].find("<a:t>") {
        let absolute = cursor + start + "<a:t>".len();
        let Some(end) = xml[absolute..].find("</a:t>") else {
            break;
        };
        let text = &xml[absolute..absolute + end];
        let decoded = decode_xml_entities(text);
        if !decoded.trim().is_empty() {
            runs.push(decoded);
        }
        cursor = absolute + end + "</a:t>".len();
    }
    runs
}

fn decode_xml_entities(value: &str) -> String {
    value
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

/// Load asset metadata by id.
pub fn load_asset(store: &Store, asset_id: &str) -> Result<Option<Asset>> {
    Ok(store
        .connection()
        .query_row(
            "SELECT asset_id,sha256,kind,mime,bytes,width,height,duration_ms,page_count,
                    source_path,created_at
             FROM canonical_asset WHERE asset_id=?1",
            [asset_id],
            row_to_asset,
        )
        .optional()?)
}

/// Load assets by content hash (deduplicated identity).
pub fn load_asset_by_sha(store: &Store, sha: &str) -> Result<Option<Asset>> {
    Ok(store
        .connection()
        .query_row(
            "SELECT asset_id,sha256,kind,mime,bytes,width,height,duration_ms,page_count,
                    source_path,created_at
             FROM canonical_asset WHERE sha256=?1",
            [sha],
            row_to_asset,
        )
        .optional()?)
}

fn row_to_asset(row: &rusqlite::Row<'_>) -> rusqlite::Result<Asset> {
    Ok(Asset {
        asset_id: row.get(0)?,
        sha256: row.get(1)?,
        kind: row.get(2)?,
        mime: row.get(3)?,
        bytes: row.get(4)?,
        width: row.get(5)?,
        height: row.get(6)?,
        duration_ms: row.get(7)?,
        page_count: row.get(8)?,
        source_path: row.get(9)?,
        created_at: row.get(10)?,
    })
}

/// List assets, newest first.
pub fn list_assets(store: &Store, kind: Option<&str>, limit: u32) -> Result<Vec<Asset>> {
    let limit = i64::from(limit.clamp(1, 500));
    let kind = kind.unwrap_or("");
    let mut statement = store.connection().prepare(
        "SELECT asset_id,sha256,kind,mime,bytes,width,height,duration_ms,page_count,
                source_path,created_at
         FROM canonical_asset WHERE (?1='' OR kind=?1)
         ORDER BY created_at DESC LIMIT ?2",
    )?;
    let rows = statement.query_map(params![kind, limit], row_to_asset)?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// Extracted text for one asset.
pub fn load_texts(store: &Store, asset_id: &str) -> Result<Vec<AssetText>> {
    let mut statement = store
        .connection()
        .prepare("SELECT asset_id,kind,text FROM canonical_asset_text WHERE asset_id=?1")?;
    let rows = statement.query_map([asset_id], |row| {
        Ok(AssetText {
            asset_id: row.get(0)?,
            kind: row.get(1)?,
            text: row.get(2)?,
        })
    })?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// Filesystem path for an asset's bytes.
pub fn asset_path(store: &Store, asset: &Asset) -> PathBuf {
    shard_path(&asset_root(store), &asset.sha256)
}

/// Filesystem path for an asset's thumbnail, if one exists.
pub fn thumbnail_path(store: &Store, asset: &Asset) -> Option<PathBuf> {
    let root = asset_root(store).join("thumb");
    let webp = shard_path(&root, &asset.sha256).with_extension("webp");
    if webp.exists() {
        return Some(webp);
    }
    let png = shard_path(&root, &asset.sha256).with_extension("png");
    if png.exists() {
        return Some(png);
    }
    None
}

/// Attach an asset to a document section so the reader can render it inline.
pub fn attach_to_section(
    store: &Store,
    document_id: &str,
    section_index: i64,
    asset_id: &str,
    role: &str,
) -> Result<()> {
    store.connection().execute(
        "INSERT OR REPLACE INTO canonical_attachment(
            document_id,section_index,asset_id,role,created_at
         ) VALUES (?1,?2,?3,?4,?5)",
        params![
            document_id,
            section_index,
            asset_id,
            role,
            Utc::now().to_rfc3339()
        ],
    )?;
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Attachment {
    pub asset_id: String,
    pub role: String,
    pub kind: String,
    pub mime: String,
    pub width: Option<i64>,
    pub height: Option<i64>,
}

/// Attachments for one document section.
pub fn attachments_for(
    store: &Store,
    document_id: &str,
    section_index: i64,
) -> Result<Vec<Attachment>> {
    let mut statement = store.connection().prepare(
        "SELECT a.asset_id, t.role, a.kind, a.mime, a.width, a.height
         FROM canonical_attachment t
         JOIN canonical_asset a ON a.asset_id = t.asset_id
         WHERE t.document_id=?1 AND t.section_index=?2
         ORDER BY t.created_at",
    )?;
    let rows = statement.query_map(params![document_id, section_index], |row| {
        Ok(Attachment {
            asset_id: row.get(0)?,
            role: row.get(1)?,
            kind: row.get(2)?,
            mime: row.get(3)?,
            width: row.get(4)?,
            height: row.get(5)?,
        })
    })?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// Coverage report for the self-management panel.
pub fn asset_report(store: &Store) -> Result<serde_json::Value> {
    let count =
        |sql: &str| -> Result<i64> { Ok(store.connection().query_row(sql, [], |row| row.get(0))?) };
    Ok(serde_json::json!({
        "assets": count("SELECT COUNT(*) FROM canonical_asset")?,
        "texts": count("SELECT COUNT(*) FROM canonical_asset_text")?,
        "attachments": count("SELECT COUNT(*) FROM canonical_attachment")?,
        "bytes": count("SELECT COALESCE(SUM(bytes),0) FROM canonical_asset")?,
    }))
}

/// Reject asset ids that are not exactly the shape we issue.
///
/// The serving path is built from this value, so anything else risks path
/// traversal.
pub fn validate_asset_id(asset_id: &str) -> Result<()> {
    let valid = asset_id.len() == 28
        && asset_id.starts_with("ast_")
        && asset_id[4..].chars().all(|c| c.is_ascii_hexdigit());
    if valid {
        Ok(())
    } else {
        Err(EngineError::InvalidData(format!(
            "invalid asset id {asset_id}"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_png_by_magic() {
        let bytes = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        assert_eq!(detect_kind(&bytes), AssetKind::Image);
    }

    #[test]
    fn detects_pdf_by_magic() {
        assert_eq!(detect_kind(b"%PDF-1.7"), AssetKind::Pdf);
    }

    #[test]
    fn rejects_lookalike_asset_ids() {
        assert!(validate_asset_id("ast_0123456789abcdef01234567").is_ok());
        assert!(validate_asset_id("../../etc/passwd").is_err());
        assert!(validate_asset_id("ast_short").is_err());
    }
}
