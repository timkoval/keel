//! Hosted artifact bundles: immutable revisions on disk, metadata in SQLite.
//! The daemon is the only writer. The CLI/HTTP read paths validate every path.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::config::Config;
use crate::db::{Error, Result};

pub const MAX_DEPTH: u32 = 10;
pub const RESERVED_SLUGS: &[&str] = &["id", "api", "login", "logout", "v"];
const SKIP_DIRS: &[&str] = &[".git", "node_modules", "target", ".gradle", "__pycache__", ".venv"];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestFile {
    pub path: String,
    pub size: u64,
    pub sha256: String,
    pub mime: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub files: Vec<ManifestFile>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Artifact {
    pub id: String,
    pub slug: String,
    pub title: String,
    pub entry_path: String,
    pub sandbox: String,
    pub current_rev: i64,
    pub size_bytes: u64,
    pub sha256: String,
    pub note: String,
    pub created_at: String,
    pub updated_at: String,
    pub item_ids: Vec<String>,
    pub files: Vec<ManifestFile>,
}

pub struct PutInput {
    pub slug: String,
    pub title: Option<String>,
    pub entry: Option<String>,
    pub sandbox: Option<String>,
    pub note: Option<String>,
    pub items: Vec<String>,
    pub source: Source,
}

pub enum Source {
    Path(PathBuf),
    Inline { filename: String, content: String },
}

pub fn root(config: &Config) -> PathBuf {
    config
        .artifacts
        .dir
        .clone()
        .unwrap_or_else(|| config.data_dir.join("artifacts"))
}

pub fn valid_slug(slug: &str) -> bool {
    if slug.is_empty() || slug.len() > 80 || RESERVED_SLUGS.contains(&slug) {
        return false;
    }
    if slug.starts_with('-') || slug.ends_with('-') || slug.contains("--") {
        return false;
    }
    slug.chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

pub fn valid_sandbox(value: &str) -> bool {
    matches!(value, "strict" | "interactive")
}

pub fn validate_relpath(raw: &str) -> Result<String> {
    if raw.is_empty() || raw.len() > 256 || raw.starts_with('/') || raw.contains('\\') || raw.contains('\0') {
        return Err(Error::Invalid(format!("artifact path {raw:?} is not a relative path")));
    }
    let mut depth = 0u32;
    for segment in raw.split('/') {
        depth += 1;
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(Error::Invalid(format!("artifact path {raw:?} has a bad segment")));
        }
        if depth > MAX_DEPTH {
            return Err(Error::Invalid("artifact path is too deep".into()));
        }
    }
    Ok(raw.to_string())
}

fn mime_for(path: &str) -> &'static str {
    let ext = path
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "pdf" => "application/pdf",
        "md" => "text/markdown; charset=utf-8",
        "txt" => "text/plain; charset=utf-8",
        "csv" => "text/csv; charset=utf-8",
        "xml" => "application/xml",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "wasm" => "application/wasm",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "zip" => "application/zip",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        _ => "application/octet-stream",
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    crate::remote::hex(&hasher.finalize())
}

fn sha256_file(path: &Path) -> Result<(u64, String)> {
    use sha2::{Digest, Sha256};
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        hasher.update(&buf[..n]);
    }
    Ok((total, crate::remote::hex(&hasher.finalize())))
}

fn sql_now(conn: &Connection) -> Result<String> {
    Ok(conn.query_row("SELECT strftime('%Y-%m-%dT%H:%M:%SZ','now')", [], |row| {
        row.get(0)
    })?)
}

fn temp_name(prefix: &str) -> Result<String> {
    let id = crate::state::new_id(prefix)?;
    Ok(id.replace('_', "-"))
}

/// Walk `source` and return relative path -> absolute file path. Symlinks are refused.
fn collect_source(source: Source, limits: &crate::config::ArtifactsConfig) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut out = BTreeMap::new();
    match source {
        Source::Inline { filename, content } => {
            let rel = validate_relpath(&filename)?;
            let bytes = content.into_bytes();
            if bytes.len() as u64 > limits.max_file_bytes {
                return Err(Error::Invalid(format!(
                    "artifact file exceeds {} bytes", limits.max_file_bytes
                )));
            }
            out.insert(rel, bytes);
        }
        Source::Path(path) => {
            if !path.is_absolute() {
                return Err(Error::Invalid("artifact source_path must be absolute".into()));
            }
            let meta = fs::symlink_metadata(&path)?;
            if meta.file_type().is_symlink() {
                return Err(Error::Invalid("artifact source_path may not be a symlink".into()));
            }
            if meta.is_file() {
                let name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .ok_or_else(|| Error::Invalid("artifact file has no name".into()))?;
                let rel = validate_relpath(name)?;
                let bytes = fs::read(&path)?;
                if bytes.len() as u64 > limits.max_file_bytes {
                    return Err(Error::Invalid(format!(
                        "artifact file {name} exceeds {} bytes", limits.max_file_bytes
                    )));
                }
                out.insert(rel, bytes);
            } else if meta.is_dir() {
                let mut stack = vec![(path.clone(), String::new(), 0u32)];
                while let Some((dir, prefix, depth)) = stack.pop() {
                    if depth > MAX_DEPTH {
                        return Err(Error::Invalid("artifact source is too deep".into()));
                    }
                    let mut entries = fs::read_dir(&dir)?
                        .collect::<std::io::Result<Vec<_>>>()?;
                    entries.sort_by_key(|entry| entry.file_name());
                    for entry in entries {
                        let name = entry.file_name();
                        let name = name.to_string_lossy();
                        if name == ".DS_Store" || name.starts_with(".git") {
                            continue;
                        }
                        let child = entry.path();
                        let meta = fs::symlink_metadata(&child)?;
                        if meta.file_type().is_symlink() {
                            return Err(Error::Invalid(format!(
                                "artifact source contains symlink {}",
                                child.display()
                            )));
                        }
                        let rel = if prefix.is_empty() {
                            name.to_string()
                        } else {
                            format!("{prefix}/{name}")
                        };
                        if meta.is_dir() {
                            if SKIP_DIRS.contains(&name.as_ref()) {
                                continue;
                            }
                            stack.push((child, rel, depth + 1));
                        } else if meta.is_file() {
                            let rel = validate_relpath(&rel)?;
                            if out.len() >= limits.max_files {
                                return Err(Error::Invalid(format!(
                                    "artifact has more than {} files", limits.max_files
                                )));
                            }
                            let bytes = fs::read(&child)?;
                            if bytes.len() as u64 > limits.max_file_bytes {
                                return Err(Error::Invalid(format!(
                                    "artifact file {rel} exceeds {} bytes", limits.max_file_bytes
                                )));
                            }
                            out.insert(rel, bytes);
                        }
                    }
                }
            } else {
                return Err(Error::Invalid("artifact source_path is not a file or directory".into()));
            }
        }
    }
    if out.is_empty() {
        return Err(Error::Invalid("artifact has no files".into()));
    }
    if out.len() > limits.max_files {
        return Err(Error::Invalid(format!(
            "artifact has more than {} files", limits.max_files
        )));
    }
    let total: u64 = out.values().map(|bytes| bytes.len() as u64).sum();
    if total > limits.max_artifact_bytes {
        return Err(Error::Invalid(format!(
            "artifact exceeds {} bytes", limits.max_artifact_bytes
        )));
    }
    Ok(out)
}

fn extract_title(files: &BTreeMap<String, Vec<u8>>, entry: &str) -> Option<String> {
    let bytes = files.get(entry).or_else(|| files.get("index.html"))?;
    let text = String::from_utf8_lossy(bytes);
    let lower = text.to_ascii_lowercase();
    let start = lower.find("<title>")? + "<title>".len();
    let end = lower[start..].find("</title>")? + start;
    let title = text[start..end].trim();
    if title.is_empty() {
        None
    } else {
        Some(title.chars().take(200).collect())
    }
}

fn manifest_json(files: &[ManifestFile]) -> Result<String> {
    serde_json::to_string(&Manifest {
        files: files.to_vec(),
    })
    .map_err(|err| Error::Invalid(format!("artifact manifest: {err}")))
}

fn parse_manifest(json: &str) -> Result<Vec<ManifestFile>> {
    let manifest: Manifest = serde_json::from_str(json)
        .map_err(|err| Error::Invalid(format!("artifact manifest: {err}")))?;
    Ok(manifest.files)
}

fn links_for(conn: &Connection, artifact_id: &str) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT item_id FROM artifact_links WHERE artifact_id = ?1 ORDER BY item_id",
    )?;
    let rows = stmt
        .query_map(params![artifact_id], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn row_to_artifact(conn: &Connection, row: &rusqlite::Row<'_>) -> rusqlite::Result<Artifact> {
    let id: String = row.get(0)?;
    let manifest: String = row.get(7)?;
    let files = parse_manifest(&manifest).map_err(|_| {
        rusqlite::Error::FromSqlConversionFailure(7, rusqlite::types::Type::Text, Box::new(std::io::Error::other("manifest")))
    })?;
    let item_ids = links_for(conn, &id).unwrap_or_default();
    Ok(Artifact {
        id,
        slug: row.get(1)?,
        title: row.get(2)?,
        sandbox: row.get(3)?,
        current_rev: row.get(4)?,
        created_at: row.get(5)?,
        updated_at: row.get(6)?,
        entry_path: row.get(8)?,
        size_bytes: row.get(9)?,
        sha256: row.get(10)?,
        note: row.get(11)?,
        files,
        item_ids,
    })
}

const ARTIFACT_SELECT: &str = "SELECT a.id, a.slug, a.title, a.sandbox, a.current_rev, a.created_at, a.updated_at,
       r.manifest_json, r.entry_path, r.size_bytes, r.sha256, r.note
FROM artifacts a JOIN artifact_revs r ON r.artifact_id = a.id AND r.rev = a.current_rev";

pub fn list(conn: &Connection, item_id: Option<&str>) -> Result<Vec<Artifact>> {
    let mut out = Vec::new();
    match item_id {
        Some(item) => {
            let mut stmt = conn.prepare(&format!(
                "{ARTIFACT_SELECT} JOIN artifact_links l ON l.artifact_id = a.id WHERE l.item_id = ?1 ORDER BY a.updated_at DESC, a.slug"
            ))?;
            let rows = stmt.query_map(params![item], |row| row_to_artifact(conn, row))?;
            for row in rows {
                out.push(row?);
            }
        }
        None => {
            let mut stmt = conn.prepare(&format!("{ARTIFACT_SELECT} ORDER BY a.updated_at DESC, a.slug"))?;
            let rows = stmt.query_map([], |row| row_to_artifact(conn, row))?;
            for row in rows {
                out.push(row?);
            }
        }
    }
    Ok(out)
}

pub fn get(conn: &Connection, key: &str) -> Result<Artifact> {
    let sql = format!("{ARTIFACT_SELECT} WHERE a.id = ?1 OR a.slug = ?1 ORDER BY (a.id = ?1) DESC LIMIT 1");
    conn.query_row(&sql, params![key], |row| row_to_artifact(conn, row))
        .optional()?
        .ok_or_else(|| Error::NotFound(key.to_string()))
}

pub fn get_rev(conn: &Connection, key: &str, rev: Option<i64>) -> Result<(Artifact, i64)> {
    let art = get(conn, key)?;
    let target = rev.unwrap_or(art.current_rev);
    if target < 1 || target > art.current_rev {
        return Err(Error::NotFound(format!("{key} r{target}")));
    }
    let (entry, manifest, size, sha, note): (String, String, u64, String, String) = conn
        .query_row(
            "SELECT entry_path, manifest_json, size_bytes, sha256, note
             FROM artifact_revs WHERE artifact_id = ?1 AND rev = ?2",
            params![art.id, target],
            |row| {
                Ok((
                    row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?,
                ))
            },
        )
        .optional()?
        .ok_or_else(|| Error::NotFound(format!("{} r{}", art.id, target)))?;
    Ok((
        Artifact {
            entry_path: entry,
            files: parse_manifest(&manifest)?,
            size_bytes: size,
            sha256: sha,
            note,
            current_rev: target,
            ..art
        },
        target,
    ))
}

pub fn revision_exists(conn: &Connection, artifact_id: &str, rev: i64) -> Result<bool> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM artifact_revs WHERE artifact_id = ?1 AND rev = ?2",
        params![artifact_id, rev],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

pub fn put(conn: &mut Connection, config: &Config, input: PutInput) -> Result<Artifact> {
    let slug = input.slug.trim().to_lowercase();
    if !valid_slug(&slug) {
        return Err(Error::Invalid(format!("artifact slug {slug:?} is not valid")));
    }
    let input_entry = input.entry.clone();
    let input_sandbox = input.sandbox.clone();
    let input_title = input.title.clone();
    let input_note = input.note.clone();
    if let Some(sandbox) = &input_sandbox {
        if !valid_sandbox(sandbox) {
            return Err(Error::Invalid("artifact sandbox must be strict or interactive".into()));
        }
    }
    let items = input.items;
    for item in &items {
        if !crate::render::safe_id(item) {
            return Err(Error::NotFound(item.clone()));
        }
    }
    let limits = config.artifacts.clone();
    let files = collect_source(input.source, &limits)?;
    let entry = match input_entry.clone() {
        Some(entry) if !entry.is_empty() => {
            let entry = validate_relpath(&entry)?;
            if !files.contains_key(&entry) {
                return Err(Error::Invalid(format!("artifact entry {entry} is not in the bundle")));
            }
            entry
        }
        _ => {
            if files.contains_key("index.html") {
                "index.html".into()
            } else if files.len() == 1 {
                files.keys().next().cloned().unwrap_or_default()
            } else {
                String::new()
            }
        }
    };
    let root = root(config);
    let staging_parent = root.join(".staging");
    fs::create_dir_all(&staging_parent)?;
    let _ = fs::set_permissions(&staging_parent, fs::Permissions::from_mode(0o700));
    let staging = staging_parent.join(temp_name("stg")?);
    fs::create_dir_all(&staging)?;

    let mut manifest = Vec::with_capacity(files.len());
    let mut total = 0u64;
    for (rel, bytes) in &files {
        let path = staging.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&path, bytes)?;
        total += bytes.len() as u64;
        manifest.push(ManifestFile {
            path: rel.clone(),
            size: bytes.len() as u64,
            sha256: sha256_hex(bytes),
            mime: mime_for(rel).to_string(),
        });
    }
    let manifest_text = manifest_json(&manifest)?;
    let sha = sha256_hex(manifest_text.as_bytes());

    let existing: Option<(String, i64, String, String)> = conn
        .query_row(
            "SELECT id, current_rev, title, sandbox FROM artifacts WHERE slug = ?1",
            params![slug],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;

    if let Some((id, rev, _title, old_sandbox)) = &existing {
        let current_manifest: String = conn.query_row(
            "SELECT manifest_json FROM artifact_revs WHERE artifact_id = ?1 AND rev = ?2",
            params![id, rev],
            |row| row.get(0),
        )?;
        if current_manifest == manifest_text
            && (input_entry.is_none() || entry == get(conn, id)?.entry_path)
            && input_title.is_none()
            && input_sandbox.is_none()
        {
            let _ = fs::remove_dir_all(&staging);
            let mut art = get(conn, id)?;
            if !items.is_empty() {
                link_many(conn, &art.id, &items)?;
                art = get(conn, id)?;
            }
            return Ok(art);
        }
        let _ = old_sandbox;
    }

    let (id, rev) = match &existing {
        Some((id, rev, _, _)) => (id.clone(), *rev + 1),
        None => (crate::state::new_id("a")?, 1),
    };
    let final_dir = root.join(&id).join(format!("r{rev}"));
    if let Some(parent) = final_dir.parent() {
        fs::create_dir_all(parent)?;
    }
    if final_dir.exists() {
        let _ = fs::remove_dir_all(&final_dir);
    }
    fs::rename(&staging, &final_dir)?;

    let sandbox = input_sandbox
        .clone()
        .or_else(|| existing.as_ref().map(|(_, _, _, old)| old.clone()))
        .unwrap_or_else(|| "strict".into());
    let title = input_title
        .map(|t| t.trim().chars().take(200).collect::<String>())
        .filter(|t| !t.is_empty())
        .or_else(|| extract_title(&files, &entry))
        .or_else(|| {
            existing
                .as_ref()
                .map(|(_, _, t, _)| t.clone())
                .filter(|t| !t.is_empty())
        })
        .unwrap_or_else(|| slug.clone());
    let note = input_note.unwrap_or_default().chars().take(2000).collect::<String>();

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let now = sql_now(&tx)?;
    if existing.is_none() {
        tx.execute(
            "INSERT INTO artifacts (id, slug, title, sandbox, current_rev, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
            params![id, slug, title, sandbox, rev, now],
        )?;
    } else {
        let stored_sandbox = input_sandbox.as_deref().unwrap_or(&sandbox);
        tx.execute(
            "UPDATE artifacts SET title = ?1, sandbox = ?2, current_rev = ?3, updated_at = ?4 WHERE id = ?5",
            params![title, stored_sandbox, rev, now, id],
        )?;
    }
    tx.execute(
        "INSERT INTO artifact_revs (artifact_id, rev, entry_path, manifest_json, size_bytes, sha256, note, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![id, rev, entry, manifest_text, total, sha, note, now],
    )?;
    let cleanup_new = || {
        let _ = fs::remove_dir_all(&final_dir);
        if existing.is_none() {
            let _ = fs::remove_dir(root.join(&id));
        }
    };
    for item in &items {
        let exists: i64 = match tx.query_row(
            "SELECT COUNT(*) FROM items WHERE id = ?1",
            params![item],
            |row| row.get(0),
        ) {
            Ok(v) => v,
            Err(err) => {
                cleanup_new();
                return Err(err.into());
            }
        };
        if exists == 0 {
            cleanup_new();
            return Err(Error::NotFound(item.clone()));
        }
        if let Err(err) = tx.execute(
            "INSERT OR IGNORE INTO artifact_links (artifact_id, item_id, created_at) VALUES (?1, ?2, ?3)",
            params![id, item, now],
        ) {
            cleanup_new();
            return Err(err.into());
        }
    }
    if let Err(err) = tx.commit() {
        cleanup_new();
        return Err(err.into());
    }
    get(conn, &id)
}

fn link_many(conn: &mut Connection, artifact_id: &str, items: &[String]) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let now = sql_now(&tx)?;
    for item in items {
        let exists: i64 = tx.query_row(
            "SELECT COUNT(*) FROM items WHERE id = ?1",
            params![item],
            |row| row.get(0),
        )?;
        if exists == 0 {
            return Err(Error::NotFound(item.clone()));
        }
        tx.execute(
            "INSERT OR IGNORE INTO artifact_links (artifact_id, item_id, created_at) VALUES (?1, ?2, ?3)",
            params![artifact_id, item, now],
        )?;
    }
    tx.commit()?;
    Ok(())
}

pub fn link(conn: &mut Connection, key: &str, item_id: &str) -> Result<()> {
    if !crate::render::safe_id(item_id) {
        return Err(Error::NotFound(item_id.to_string()));
    }
    let art = get(conn, key)?;
    link_many(conn, &art.id, &[item_id.to_string()])?;
    let now = sql_now(conn)?;
    conn.execute(
        "UPDATE artifacts SET updated_at = ?1 WHERE id = ?2",
        params![now, art.id],
    )?;
    Ok(())
}

pub fn unlink(conn: &mut Connection, key: &str, item_id: &str) -> Result<()> {
    let art = get(conn, key)?;
    conn.execute(
        "DELETE FROM artifact_links WHERE artifact_id = ?1 AND item_id = ?2",
        params![art.id, item_id],
    )?;
    Ok(())
}

pub fn delete(conn: &mut Connection, config: &Config, key: &str) -> Result<Artifact> {
    let art = get(conn, key)?;
    conn.execute("DELETE FROM artifacts WHERE id = ?1", params![art.id])?;
    let dir = root(config).join(&art.id);
    if dir.exists() {
        let _ = fs::remove_dir_all(&dir);
    }
    Ok(art)
}

pub fn file_path(config: &Config, artifact_id: &str, rev: i64, rel: &str) -> PathBuf {
    root(config).join(artifact_id).join(format!("r{rev}")).join(rel)
}

pub fn public_url(config: &Config, art: &Artifact, rev: Option<i64>) -> String {
    let base = config
        .artifacts
        .public_base
        .clone()
        .unwrap_or_else(|| format!("http://127.0.0.1:{}", config.port));
    let base = base.trim_end_matches('/');
    match rev.filter(|rev| *rev != art.current_rev) {
        Some(rev) => format!("{base}/artifacts/{}/v/{rev}/", art.slug),
        None => format!("{base}/artifacts/{}/", art.slug),
    }
}

pub fn artifact_json(config: &Config, art: &Artifact) -> Value {
    json!({
        "id": art.id,
        "slug": art.slug,
        "title": art.title,
        "entry": art.entry_path,
        "sandbox": art.sandbox,
        "rev": art.current_rev,
        "size_bytes": art.size_bytes,
        "sha256": art.sha256,
        "note": art.note,
        "url": public_url(config, art, None),
        "created_at": art.created_at,
        "updated_at": art.updated_at,
        "item_ids": art.item_ids,
        "files": art.files,
    })
}

pub fn import_dir(
    conn: &mut Connection,
    config: &Config,
    dir: &Path,
    sandbox: &str,
    skip: &BTreeSet<String>,
) -> Result<Vec<(String, Artifact)>> {
    if !dir.is_dir() {
        return Err(Error::Invalid(format!("artifact import dir {} is not a directory", dir.display())));
    }
    let mut entries = fs::read_dir(dir)?
        .collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    let mut out = Vec::new();
    for entry in entries {
        let name = entry.file_name();
        let name = name.to_string_lossy().to_string();
        if skip.contains(&name) || name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        if !path.is_dir() || !valid_slug(&name) {
            continue;
        }
        let art = put(
            conn,
            config,
            PutInput {
                slug: name.clone(),
                title: None,
                entry: None,
                sandbox: Some(sandbox.to_string()),
                note: None,
                items: Vec::new(),
                source: Source::Path(path),
            },
        )?;
        out.push((name, art));
    }
    Ok(out)
}

pub fn check(conn: &Connection, config: &Config) -> Result<Vec<String>> {
    let mut lines = Vec::new();
    let base = root(config);
    let arts = list(conn, None)?;
    let mut total_bytes = 0u64;
    for art in &arts {
        total_bytes += art.size_bytes;
        let mut stmt = conn.prepare(
            "SELECT rev, manifest_json FROM artifact_revs WHERE artifact_id = ?1 ORDER BY rev",
        )?;
        let rows = stmt.query_map(params![art.id], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (rev, manifest) = row?;
            let files = match parse_manifest(&manifest) {
                Ok(files) => files,
                Err(err) => {
                    lines.push(format!("warn artifacts: {} r{rev} manifest: {err}", art.slug));
                    continue;
                }
            };
            for file in &files {
                let path = file_path(config, &art.id, rev, &file.path);
                match sha256_file(&path) {
                    Ok((size, sha)) if size == file.size && sha == file.sha256 => {}
                    Ok((size, sha)) => lines.push(format!(
                        "warn artifacts: {} r{rev} {} size/sha {size}/{} != {}/{}",
                        art.slug, file.path, sha, file.size, file.sha256
                    )),
                    Err(err) => lines.push(format!(
                        "warn artifacts: {} r{rev} {} missing/broken: {err}",
                        art.slug, file.path
                    )),
                }
            }
        }
    }
    if let Ok(entries) = fs::read_dir(&base) {
        let known: BTreeSet<String> = arts.iter().map(|a| a.id.clone()).collect();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name == ".staging" {
                if let Ok(staging) = fs::read_dir(entry.path()) {
                    for item in staging.flatten() {
                        lines.push(format!(
                            "warn artifacts: stale staging {}",
                            item.file_name().to_string_lossy()
                        ));
                    }
                }
            } else if entry.path().is_dir() && !known.contains(&name) {
                lines.push(format!("warn artifacts: orphan dir {name}"));
            }
        }
    }
    if lines.is_empty() {
        lines.push(format!("artifacts: ok ({} artifacts, {} bytes)", arts.len(), total_bytes));
    } else {
        lines.insert(0, format!("artifacts: {} tracked, {} bytes", arts.len(), total_bytes));
    }
    Ok(lines)
}


pub fn path_key(path: &str) -> Option<&str> {
    if path == "/artifacts" || path == "/artifacts/" || path == "/api/artifacts" || path == "/api/artifacts/" {
        return Some("");
    }
    path.strip_prefix("/artifacts/")
}

pub struct HttpRoute {
    pub key: String,
    pub rev: Option<i64>,
    pub explicit_rev: bool,
    pub rel: Option<String>,
    pub redirect: bool,
}

pub fn parse_http_path(path: &str) -> Option<HttpRoute> {
    let rest = path.strip_prefix("/artifacts/")?;
    if rest.is_empty() {
        return Some(HttpRoute { key: String::new(), rev: None, explicit_rev: false, rel: None, redirect: false });
    }
    let (key, after) = match rest.split_once('/') {
        Some((k, a)) => (k.to_string(), Some(a.to_string())),
        None => (rest.to_string(), None),
    };
    if key.is_empty() || key == "api" {
        return None;
    }
    if key == "id" {
        let after = after?;
        let (id, tail) = match after.split_once('/') {
            Some((id, t)) => (id.to_string(), Some(t.to_string())),
            None => (after.clone(), None),
        };
        if id.is_empty() {
            return None;
        }
        let rel = tail.map(|t| crate::http::percent_decode(&t));
        if let Some(rel) = &rel {
            if !rel.is_empty() {
                validate_relpath(rel.trim_end_matches('/')).ok()?;
            }
        }
        return Some(HttpRoute { key: id, rev: None, explicit_rev: false, rel, redirect: false });
    }
    let Some(after) = after else {
        // `/artifacts/<slug>` is a redirect to the trailing-slash directory URL.
        return Some(HttpRoute { key, rev: None, explicit_rev: false, rel: None, redirect: true });
    };
    if let Some(rev_rest) = after.strip_prefix("v/") {
        let (rev_s, tail) = match rev_rest.split_once('/') {
            Some((r, t)) => (r, Some(t.to_string())),
            None => (rev_rest, None),
        };
        let rev: i64 = rev_s.parse().ok().filter(|v| *v >= 1)?;
        let rel = tail.map(|t| crate::http::percent_decode(&t));
        if let Some(rel) = &rel {
            if !rel.is_empty() {
                validate_relpath(rel.trim_end_matches('/')).ok()?;
            }
        }
        return Some(HttpRoute { key, rev: Some(rev), explicit_rev: true, rel, redirect: false });
    }
    let rel = crate::http::percent_decode(&after);
    if !rel.is_empty() {
        validate_relpath(rel.trim_end_matches('/')).ok()?;
    }
    Some(HttpRoute { key, rev: None, explicit_rev: false, rel: Some(rel), redirect: false })
}
