//! Hosted artifacts: Unix admin routes and GET/HEAD HTTP serving.
//! Interactive artifacts are isolated from the board origin by serving them on
//! the dedicated listener; on the document port they are sandboxed.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use super::*;
use crate::artifacts::{self, Artifact, ManifestFile};

pub(super) fn is_artifact_path(path: &str) -> bool {
    path == "/artifacts"
        || path == "/artifacts/"
        || path.starts_with("/artifacts/")
        || path == "/api/artifacts"
        || path == "/api/artifacts/"
}

fn html_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            ch => out.push(ch),
        }
    }
    out
}

fn url_encode_path(path: &str) -> String {
    let mut out = String::new();
    for byte in path.bytes() {
        let ok = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'/');
        if ok {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn page(title: &str, body: &str) -> String {
    format!(
        "<!doctype html>\n<html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"><title>{title}</title><style>\n\
         :root{{color-scheme:dark}}body{{margin:0;background:#111318;color:#e0e0e0;font:14px/1.45 ui-monospace,SFMono-Regular,Menlo,monospace}}main{{max-width:1100px;margin:0 auto;padding:24px 18px}}h1{{font-size:20px;color:#9ece6a;margin:0 0 4px}}h2{{font-size:16px;color:#7dcfff;margin:24px 0 8px}}.dim{{color:#8a8a8a}}.row{{display:flex;gap:12px;align-items:baseline;padding:9px 0;border-bottom:1px solid #262a33}}.grow{{flex:1;min-width:0}}a{{color:#7dcfff;text-decoration:none}}a:hover{{text-decoration:underline}}.pill{{font-size:11px;border:1px solid #303846;border-radius:4px;padding:1px 5px;color:#8a8a8a}}ul.files{{list-style:none;padding:0}}ul.files li{{padding:5px 0;border-bottom:1px solid #22262f}}code{{color:#e0af68}}\n</style></head><body><main>{body}</main></body></html>\n",
        title = html_escape(title)
    )
}

fn index_html(shared: &Shared, arts: &[Artifact]) -> String {
    let mut body = String::from("<h1>Keel artifacts</h1><p class=\"dim\">hosted by keel serve</p>");
    if arts.is_empty() {
        body.push_str("<p class=\"dim\">No artifacts yet.</p>");
    } else {
        body.push_str("<h2>Artifacts</h2>");
        for art in arts {
            let url = artifacts::public_url(&shared.config, art, None);
            body.push_str(&format!(
                "<div class=\"row\"><span class=\"grow\"><a href=\"{}\">{}</a> <span class=\"dim\">/{}{}/</span></span><span class=\"pill\">r{}</span><span class=\"dim\">{} bytes</span><span class=\"dim\">{}</span></div>",
                html_escape(&url),
                html_escape(&art.title),
                html_escape(&art.slug),
                if art.entry_path.is_empty() { "" } else { "" },
                art.current_rev,
                art.size_bytes,
                html_escape(&art.updated_at)
            ));
        }
    }
    page("Keel artifacts", &body)
}

fn listing_html(
    art: &Artifact,
    rev: i64,
    prefix: &str,
    files: &[ManifestFile],
    base_url: &str,
) -> String {
    let title = if prefix.is_empty() {
        format!("{} · r{}", art.title, rev)
    } else {
        format!("{} / {prefix} · r{}", art.title, rev)
    };
    let mut body = format!(
        "<h1>{}</h1><p class=\"dim\">{} <span class=\"pill\">r{} rev {}</span> <a href=\"/artifacts\">all artifacts</a></p>",
        html_escape(&art.title),
        html_escape(&art.slug),
        rev,
        art.current_rev
    );
    let prefix_slash = if prefix.is_empty() {
        String::new()
    } else {
        format!("{prefix}/")
    };
    let mut children = BTreeMap::<String, bool>::new();
    for file in files {
        if !file.path.starts_with(&prefix_slash) {
            continue;
        }
        let rest = &file.path[prefix_slash.len()..];
        if rest.is_empty() {
            continue;
        }
        match rest.split_once('/') {
            Some((dir, _)) => {
                children.insert(dir.to_string(), true);
            }
            None => {
                children.insert(rest.to_string(), false);
            }
        }
    }
    if !prefix.is_empty() {
        let parent = prefix.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
        let href = format!("{base_url}{}", url_encode_path(parent));
        body.push_str(&format!("<div class=\"row\"><a href=\"{}\">../</a></div>", html_escape(&href)));
    }
    body.push_str("<ul class=\"files\">");
    for (name, is_dir) in &children {
        let rel = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        let href = format!(
            "{base_url}{}{}",
            url_encode_path(&rel),
            if *is_dir { "/" } else { "" }
        );
        let label = if *is_dir {
            format!("{name}/")
        } else {
            let size = files
                .iter()
                .find(|f| f.path == rel)
                .map(|f| f.size)
                .unwrap_or(0);
            format!("{name} <span class=\"dim\">({size} bytes)</span>")
        };
        body.push_str(&format!(
            "<li><a href=\"{}\">{}</a></li>",
            html_escape(&href),
            label
        ));
    }
    body.push_str("</ul>");
    page(&title, &body)
}

fn csp_for(sandbox: &str, dedicated: bool) -> String {
    if sandbox == "interactive" {
        if dedicated {
            "default-src 'self' data: blob: 'unsafe-inline' 'unsafe-eval'; script-src 'self' 'unsafe-inline' 'unsafe-eval'".into()
        } else {
            "sandbox allow-scripts allow-forms allow-downloads allow-modals allow-popups; default-src 'self' data: blob: 'unsafe-inline' 'unsafe-eval'; script-src 'self' 'unsafe-inline' 'unsafe-eval'".into()
        }
    } else {
        "sandbox; default-src 'self' 'unsafe-inline' data: blob:; script-src 'none'".into()
    }
}

fn send_bytes<S: Write>(
    stream: &mut S,
    status: u16,
    content_type: &str,
    headers: &[(String, String)],
    body: &[u8],
    head_only: bool,
) {
    if http::write_head(
        stream,
        status,
        content_type,
        body.len() as u64,
        headers,
    )
    .is_ok()
        && !head_only
    {
        let _ = stream.write_all(body);
        let _ = stream.flush();
    }
}

fn send_file<S: Write>(
    stream: &mut S,
    path: &Path,
    len: u64,
    mime: &str,
    headers: &[(String, String)],
    head_only: bool,
    range: Option<(u64, u64)>,
) {
    let (status, start, count, extra) = match range {
        Some((start, end)) if start <= end && end < len => (
            206,
            start,
            end - start + 1,
            vec![(
                "Content-Range".to_string(),
                format!("bytes {start}-{end}/{len}"),
            )],
        ),
        Some((start, _)) if start >= len => {
            let mut h = headers.to_vec();
            h.push(("Content-Range".to_string(), format!("bytes */{len}")));
            let _ = http::write_head(stream, 416, "text/plain; charset=utf-8", 0, &h);
            return;
        }
        _ => (200, 0, len, Vec::new()),
    };
    let mut all = headers.to_vec();
    all.extend(extra);
    if http::write_head(stream, status, mime, count, &all).is_err() {
        return;
    }
    if head_only || count == 0 {
        return;
    }
    let Ok(mut file) = File::open(path) else {
        return;
    };
    if file.seek(SeekFrom::Start(start)).is_err() {
        return;
    }
    let mut remaining = count;
    let mut buf = [0u8; 32 * 1024];
    while remaining > 0 {
        let want = (remaining as usize).min(buf.len());
        match file.read(&mut buf[..want]) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if stream.write_all(&buf[..n]).is_err() {
                    return;
                }
                remaining -= n as u64;
            }
        }
    }
    let _ = stream.flush();
}

fn parse_range(req: &Request, len: u64) -> std::result::Result<Option<(u64, u64)>, ()> {
    let Some(raw) = http::header(&req.headers, "Range") else {
        return Ok(None);
    };
    let Some(rest) = raw.trim().strip_prefix("bytes=") else {
        return Err(());
    };
    if rest.contains(',') || len == 0 {
        return Err(());
    }
    let Some((start_s, end_s)) = rest.split_once('-') else {
        return Err(());
    };
    if start_s.is_empty() {
        let Ok(suffix) = end_s.parse::<u64>() else {
            return Err(());
        };
        if suffix == 0 {
            return Err(());
        }
        let start = len.saturating_sub(suffix);
        return Ok(Some((start, len - 1)));
    }
    let Ok(start) = start_s.parse::<u64>() else {
        return Err(());
    };
    if start >= len {
        return Ok(Some((start, len.saturating_sub(1))));
    }
    let end = if end_s.is_empty() {
        len - 1
    } else {
        match end_s.parse::<u64>() {
            Ok(end) => end.min(len - 1),
            Err(_) => return Err(()),
        }
    };
    if end < start {
        return Err(());
    }
    Ok(Some((start, end)))
}

/// Handle one artifact HTTP request. `dedicated` is true when this came from
/// the GET/HEAD-only artifact listener.
pub(super) fn serve<S: Write>(
    stream: &mut S,
    req: &Request,
    shared: &Arc<Shared>,
    dedicated: bool,
) {
    let head = req.method.eq_ignore_ascii_case("HEAD");
    if !dedicated && artifacts::path_key(&req.path).is_none() {
        return;
    }
    if !shared.config.artifacts.enabled {
        send_bytes(
            stream,
            404,
            "application/json",
            &[("Cache-Control".into(), "no-store".into())],
            br#"{"error":"artifacts disabled"}"#,
            head,
        );
        return;
    }
    if !head && !req.method.eq_ignore_ascii_case("GET") {
        let mut h = vec![("Allow".to_string(), "GET, HEAD".to_string())];
        h.push(("Cache-Control".into(), "no-store".into()));
        send_bytes(stream, 405, "application/json", &h, br#"{"error":"method not allowed"}"#, false);
        return;
    }
    if req.path == "/health" {
        send_bytes(stream, 200, "application/json", &[("Cache-Control".into(), "no-store".into())], br#"{"ok":true}"#, head);
        return;
    }
    if req.path == "/api/artifacts" || req.path == "/api/artifacts/" {
        let conn = match lock_db(&shared.db) {
            Ok(conn) => conn,
            Err(_) => return,
        };
        let list = match artifacts::list(&conn, None) {
            Ok(list) => list,
            Err(_) => return,
        };
        let items: Vec<Value> = list
            .iter()
            .map(|art| {
                let mut value = artifacts::artifact_json(&shared.config, art);
                if let Some(obj) = value.as_object_mut() {
                    obj.remove("files");
                }
                value
            })
            .collect();
        let body = json!({"artifacts": items, "count": items.len()});
        let bytes = serde_json::to_vec(&body).unwrap_or_else(|_| b"{}".to_vec());
        send_bytes(stream, 200, "application/json", &[("Cache-Control".into(), "no-store".into())], &bytes, head);
        return;
    }
    if req.path == "/artifacts" || req.path == "/artifacts/" {
        let conn = match lock_db(&shared.db) {
            Ok(conn) => conn,
            Err(_) => return,
        };
        let list = match artifacts::list(&conn, None) {
            Ok(list) => list,
            Err(_) => return,
        };
        let body = index_html(shared, &list);
        let mut headers = vec![
            ("Cache-Control".to_string(), "no-store, no-cache, must-revalidate".to_string()),
            ("Content-Security-Policy".to_string(), "default-src 'none'; style-src 'unsafe-inline'".to_string()),
            ("X-Content-Type-Options".to_string(), "nosniff".to_string()),
        ];
        headers.retain(|_| true);
        send_bytes(stream, 200, "text/html; charset=utf-8", &headers, body.as_bytes(), head);
        return;
    }
    let Some(route) = artifacts::parse_http_path(&req.path) else {
        let body = br#"{"error":"not found"}"#;
        send_bytes(stream, 404, "application/json", &[("Cache-Control".into(), "no-store".into())], body, head);
        return;
    };
    let (art, rev, immutable) = {
        let conn = match lock_db(&shared.db) {
            Ok(conn) => conn,
            Err(_) => return,
        };
        match artifacts::get_rev(&conn, &route.key, route.rev) {
            Ok((art, rev)) => {
                let immutable = route.rev.is_some() || route.explicit_rev;
                (art, rev, immutable)
            }
            Err(_) => {
                send_bytes(stream, 404, "application/json", &[("Cache-Control".into(), "no-store".into())], br#"{"error":"not found"}"#, head);
                return;
            }
        }
    };
    if route.redirect {
        let location = format!("/artifacts/{}/", url_encode_path(&route.key));
        let headers = vec![("Location".to_string(), location)];
        let _ = http::write_head(stream, 303, "text/html; charset=utf-8", 0, &headers);
        return;
    }
    let base_url = if route.explicit_rev {
        format!("/artifacts/{}/v/{}/", url_encode_path(&art.slug), rev)
    } else {
        format!("/artifacts/{}/", url_encode_path(&art.slug))
    };
    let rel = route.rel.as_deref().unwrap_or("");
    let exact = if !rel.is_empty() && art.files.iter().any(|f| f.path == rel) {
        Some(rel.to_string())
    } else if rel.is_empty() && !art.entry_path.is_empty() && art.files.iter().any(|f| f.path == art.entry_path) {
        Some(art.entry_path.clone())
    } else {
        None
    };
    let mut headers = vec![
        ("X-Content-Type-Options".to_string(), "nosniff".to_string()),
        ("Accept-Ranges".to_string(), "bytes".to_string()),
        ("Content-Security-Policy".to_string(), csp_for(&art.sandbox, dedicated)),
    ];
    if immutable {
        headers.push((
            "Cache-Control".to_string(),
            "private, max-age=31536000, immutable".to_string(),
        ));
    } else {
        headers.push((
            "Cache-Control".to_string(),
            "no-store, no-cache, must-revalidate".to_string(),
        ));
    }
    if let Some(file_rel) = exact {
        let file = art.files.iter().find(|f| f.path == file_rel).cloned();
        let Some(file) = file else { return; };
        let path = artifacts::file_path(&shared.config, &art.id, rev, &file.path);
        let root = artifacts::file_path(&shared.config, &art.id, rev, "");
        let ok = match (fs::canonicalize(&path), fs::canonicalize(&root)) {
            (Ok(p), Ok(r)) => p.starts_with(r) && p.is_file(),
            _ => false,
        };
        if !ok {
            let _ = http::write_head(stream, 404, "text/plain; charset=utf-8", 0, &[]);
            return;
        }
        let etag = format!("\"{}\"", file.sha256);
        if http::header(&req.headers, "If-None-Match").is_some_and(|v| v.trim() == etag) {
            let mut h = headers.clone();
            h.push(("ETag".to_string(), etag));
            let _ = http::write_head(stream, 304, "text/plain; charset=utf-8", 0, &h);
            return;
        }
        headers.push(("ETag".to_string(), etag));
        match parse_range(req, file.size) {
            Ok(range) => send_file(stream, &path, file.size, &file.mime, &headers, head, range),
            Err(()) => {
                let mut h = headers.clone();
                h.push(("Content-Range".to_string(), format!("bytes */{}", file.size)));
                let _ = http::write_head(stream, 416, "text/plain; charset=utf-8", 0, &h);
            }
        }
        return;
    }
    // Directory listing if `rel` is empty or a directory prefix in the manifest.
    let prefix = rel.trim_end_matches('/');
    let is_dir = prefix.is_empty()
        || art.files.iter().any(|f| f.path.starts_with(&format!("{prefix}/")));
    if !is_dir {
        let _ = http::write_head(stream, 404, "text/plain; charset=utf-8", 0, &[]);
        return;
    }
    let body = listing_html(&art, rev, prefix, &art.files, &base_url);
    let mut h = headers;
    h.push(("Content-Security-Policy".to_string(), "default-src 'none'; style-src 'unsafe-inline'".to_string()));
    send_bytes(stream, 200, "text/html; charset=utf-8", &h, body.as_bytes(), head);
}

pub(super) fn route_unix(req: &Request, shared: &Arc<Shared>) -> Option<Response> {
    let path = req.path.as_str();
    let surface_cli = http::header(&req.headers, "x-keel-surface") == Some("cli");
    match (req.method.as_str(), path) {
        ("POST", "/v1/artifacts") => {
            let obj = match json_object(&req.body) {
                Ok(v) => v,
                Err(err) => return Some(fail(err)),
            };
            let Some(slug) = obj.get("slug").and_then(Value::as_str) else {
                return Some(fail(Error::Invalid("slug is required".into())));
            };
            let source = match (obj.get("source_path").and_then(Value::as_str), obj.get("content")) {
                (Some(path), _) if !path.trim().is_empty() => {
                    artifacts::Source::Path(PathBuf::from(path.trim()))
                }
                (None, Some(Value::String(content))) => artifacts::Source::Inline {
                    filename: obj
                        .get("filename")
                        .and_then(Value::as_str)
                        .unwrap_or("index.html")
                        .to_string(),
                    content: content.clone(),
                },
                _ => {
                    return Some(fail(Error::Invalid(
                        "source_path or content is required".into(),
                    )))
                }
            };
            let mut items = Vec::new();
            if let Some(item) = obj.get("item_id").and_then(Value::as_str) {
                items.push(item.to_string());
            }
            if let Some(arr) = obj.get("items").and_then(Value::as_array) {
                for item in arr {
                    let Some(item) = item.as_str() else {
                        return Some(fail(Error::Invalid("items must be strings".into())));
                    };
                    items.push(item.to_string());
                }
            }
            let mut conn = match lock_db(&shared.db) {
                Ok(conn) => conn,
                Err(err) => return Some(fail(err)),
            };
            let input = artifacts::PutInput {
                slug: slug.to_string(),
                title: obj.get("title").and_then(Value::as_str).filter(|v| !v.is_empty()).map(str::to_string),
                entry: obj.get("entry").and_then(Value::as_str).filter(|v| !v.is_empty()).map(str::to_string),
                sandbox: obj.get("sandbox").and_then(Value::as_str).filter(|v| !v.is_empty()).map(str::to_string),
                note: obj.get("note").and_then(Value::as_str).map(str::to_string),
                items,
                source,
            };
            match artifacts::put(&mut conn, &shared.config, input) {
                Ok(art) => {
                    let mut value = artifacts::artifact_json(&shared.config, &art);
                    if let Some(o) = value.as_object_mut() {
                        o.insert("status".into(), json!("ok"));
                    }
                    Some(Response::json(200, value))
                }
                Err(err) => Some(fail(err)),
            }
        }
        ("GET", "/v1/artifacts") => {
            let conn = match lock_db(&shared.db) {
                Ok(conn) => conn,
                Err(err) => return Some(fail(err)),
            };
            let items = match artifacts::list(&conn, http::query(&req.query, "item_id")) {
                Ok(list) => list
                    .iter()
                    .map(|art| artifacts::artifact_json(&shared.config, art))
                    .collect::<Vec<_>>(),
                Err(err) => return Some(fail(err)),
            };
            Some(Response::json(200, json!({"artifacts": items, "count": items.len()})))
        }
        ("GET", p) if p.starts_with("/v1/artifacts/") => {
            let rest = &p["/v1/artifacts/".len()..];
            if rest.is_empty() || rest.contains('/') {
                return Some(missing(rest));
            }
            let conn = match lock_db(&shared.db) {
                Ok(conn) => conn,
                Err(err) => return Some(fail(err)),
            };
            match artifacts::get(&conn, rest) {
                Ok(art) => Some(Response::json(200, artifacts::artifact_json(&shared.config, &art))),
                Err(err) => Some(fail(err)),
            }
        }
        ("DELETE", p) if p.starts_with("/v1/artifacts/") => {
            if let Err(err) = require_cli(surface_cli) {
                return Some(fail(err));
            }
            let rest = &p["/v1/artifacts/".len()..];
            if rest.is_empty() || rest.contains('/') {
                return Some(missing(rest));
            }
            let mut conn = match lock_db(&shared.db) {
                Ok(conn) => conn,
                Err(err) => return Some(fail(err)),
            };
            match artifacts::delete(&mut conn, &shared.config, rest) {
                Ok(art) => Some(Response::json(200, json!({"deleted": art.id, "slug": art.slug}))),
                Err(err) => Some(fail(err)),
            }
        }
        ("POST", p) if p.starts_with("/v1/artifacts/") => {
            let rest = &p["/v1/artifacts/".len()..];
            let (key, action) = rest.split_once('/').unwrap_or((rest, ""));
            if key.is_empty() || (action != "link" && action != "unlink") {
                return Some(missing(rest));
            }
            let obj = match json_object(&req.body) {
                Ok(v) => v,
                Err(err) => return Some(fail(err)),
            };
            let Some(item_id) = obj.get("item_id").and_then(Value::as_str) else {
                return Some(fail(Error::Invalid("item_id is required".into())));
            };
            let mut conn = match lock_db(&shared.db) {
                Ok(conn) => conn,
                Err(err) => return Some(fail(err)),
            };
            let result = if action == "link" {
                artifacts::link(&mut conn, key, item_id)
            } else {
                artifacts::unlink(&mut conn, key, item_id)
            };
            match result.and_then(|_| artifacts::get(&conn, key)) {
                Ok(art) => Some(Response::json(200, artifacts::artifact_json(&shared.config, &art))),
                Err(err) => Some(fail(err)),
            }
        }
        _ => None,
    }
}
