//! Pairing token, QR payload, and APK metadata for the phone companion.

use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::config::Config;
use crate::db::{Error, Result};

pub const TOKEN_LEN: usize = 32;

pub fn read_token_file(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => {
            let token = text.trim().to_string();
            if token.is_empty() {
                return Err(Error::Invalid(format!("{} is empty", path.display())));
            }
            validate_token(&token)
                .map_err(|err| Error::Invalid(format!("{}: {err}", path.display())))?;
            let mode = fs::metadata(path)?.permissions().mode() & 0o077;
            if mode != 0 {
                return Err(Error::Invalid(format!(
                    "{} is readable by other users; chmod 600 it",
                    path.display()
                )));
            }
            Ok(Some(token))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

pub fn load_or_create_token(config: &Config) -> Result<String> {
    if let Some(token) = config.remote.token.as_deref() {
        let token = validate_token(token)?;
        return Ok(token.to_string());
    }
    let path = token_path(config);
    if let Some(token) = read_token_file(&path)? {
        return Ok(token);
    }
    let token = generate_token()?;
    write_token_file(&path, &token)?;
    Ok(token)
}

pub fn validate_token(raw: &str) -> Result<&str> {
    let token = raw.trim();
    let ok = (16..=256).contains(&token.len())
        && token
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'));
    if !ok {
        return Err(Error::Invalid(
            "remote token must be 16-256 ASCII letters, digits, '-' or '_'".into(),
        ));
    }
    Ok(token)
}

pub fn token_path(config: &Config) -> PathBuf {
    config.data_dir.join("remote.token")
}

pub fn write_token_file(path: &Path, token: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
        let mut perms = fs::metadata(parent)?.permissions();
        perms.set_mode(0o700);
        fs::set_permissions(parent, perms)?;
    }
    let tmp = path.with_extension("token.tmp");
    let _ = fs::remove_file(&tmp);
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        writeln!(file, "{token}")?;
        file.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    if let Some(parent) = path.parent() {
        if let Ok(dir) = fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

pub fn generate_token() -> Result<String> {
    let mut bytes = [0u8; TOKEN_LEN];
    fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(hex(&bytes))
}

pub fn rotate_token(config: &Config) -> Result<String> {
    if config.remote.token.is_some() {
        return Err(Error::Invalid(
            "token comes from config; remove [remote] token or KEEL_REMOTE_TOKEN first".into(),
        ));
    }
    let token = generate_token()?;
    write_token_file(&token_path(config), &token)?;
    Ok(token)
}

pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn pairing_json(config: &Config, token: &str) -> serde_json::Value {
    let host = config
        .remote
        .host_name
        .clone()
        .unwrap_or_else(default_host_name);
    let wire = config.remote.pair_wire.clone().unwrap_or_else(|| {
        let port = config
            .remote
            .wire_bind
            .as_deref()
            .and_then(|bind| bind.rsplit(':').next())
            .unwrap_or("7432");
        format!("tls://{host}:{port}")
    });
    let ota = config
        .remote
        .pair_ota
        .clone()
        .unwrap_or_else(|| format!("http://127.0.0.1:{}/", config.port));
    serde_json::json!({
        "keel": 1,
        "name": host,
        "wire": wire,
        "ota": ota,
        "token": token,
    })
}

pub fn pairing_qr(payload: &serde_json::Value) -> Result<String> {
    let text = serde_json::to_string(payload).map_err(|err| Error::Invalid(err.to_string()))?;
    let code = qrcode::QrCode::with_error_correction_level(text.as_bytes(), qrcode::EcLevel::M)
        .map_err(|err| Error::Invalid(format!("qr: {err}")))?;
    // Dark modules on a light quiet zone; terminal backgrounds are usually dark.
    let width = code.width();
    let margin = 2usize;
    let grid: Vec<Vec<bool>> = code
        .to_colors()
        .chunks(width)
        .map(|row| row.iter().map(|c| matches!(c, qrcode::Color::Dark)).collect())
        .collect();
    let n = width + margin * 2;
    let dark = |x: usize, y: usize| -> bool {
        x >= margin && y >= margin && x < width + margin && y < width + margin
            && grid[y - margin][x - margin]
    };
    let mut out = String::new();
    let mut y = 0usize;
    while y < n {
        for x in 0..n {
            let top = dark(x, y);
            let bottom = if y + 1 < n { dark(x, y + 1) } else { false };
            // On a dark terminal the quiet zone is white (`█`) and dark modules are spaces.
            match (top, bottom) {
                (true, true) => out.push(' '),
                (true, false) => out.push('▄'),
                (false, true) => out.push('▀'),
                (false, false) => out.push('█'),
            }
        }
        out.push('\n');
        y += 2;
    }
    Ok(out)
}

pub fn default_host_name() -> String {
    fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|name| name.trim().to_string())
        .ok()
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "keel".into())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApkInfo {
    pub version_code: i64,
    pub version_name: String,
    pub sha256: String,
    pub size: u64,
    pub path: PathBuf,
    pub modified: Option<SystemTime>,
}

pub fn resolve_apk_path(raw: &Path) -> Option<PathBuf> {
    if raw.is_file() {
        return Some(raw.to_path_buf());
    }
    if !raw.is_dir() {
        return None;
    }
    for name in ["app-release.apk", "app-debug.apk"] {
        let candidate = raw.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    let mut apks = fs::read_dir(raw)
        .ok()?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.extension().and_then(|x| x.to_str()) == Some("apk"))
        .collect::<Vec<_>>();
    apks.sort();
    apks.into_iter().next()
}

pub fn inspect_apk_cached(cache: &std::sync::Mutex<Option<ApkInfo>>, config: &Config) -> Option<ApkInfo> {
    let raw = config.remote.apk.as_ref()?;
    let path = resolve_apk_path(raw)?;
    let meta = fs::metadata(&path).ok()?;
    let modified = meta.modified().ok();
    let size = meta.len();
    let mut guard = cache.lock().ok()?;
    if let Some(cached) = guard.as_ref() {
        if cached.path == path && cached.modified == modified && cached.size == size {
            return Some(cached.clone());
        }
    }
    let info = inspect_apk(config)?;
    *guard = Some(info.clone());
    Some(info)
}

pub fn inspect_apk(config: &Config) -> Option<ApkInfo> {
    let raw = config.remote.apk.as_ref()?;
    let path = resolve_apk_path(raw)?;
    let meta = fs::metadata(&path).ok()?;
    let modified = meta.modified().ok();
    let size = meta.len();
    let (metadata_code, metadata_name) = read_gradle_metadata(&path);
    let version_code = config
        .remote
        .apk_version_code
        .or(metadata_code)
        .unwrap_or(0);
    let version_name = config
        .remote
        .apk_version_name
        .clone()
        .or(metadata_name)
        .unwrap_or_default();
    let sha256 = sha256_file(&path).ok()?;
    Some(ApkInfo {
        version_code,
        version_name,
        sha256,
        size,
        path,
        modified,
    })
}

fn read_gradle_metadata(apk: &Path) -> (Option<i64>, Option<String>) {
    let Some(dir) = apk.parent() else {
        return (None, None);
    };
    let Ok(text) = fs::read_to_string(dir.join("output-metadata.json")) else {
        return (None, None);
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return (None, None);
    };
    let element = value
        .get("elements")
        .and_then(|elements| elements.as_array())
        .and_then(|elements| elements.first());
    let code = element
        .and_then(|element| element.get("versionCode"))
        .and_then(|value| value.as_i64())
        .or_else(|| value.get("versionCode").and_then(|value| value.as_i64()));
    let name = element
        .and_then(|element| element.get("versionName"))
        .and_then(|value| value.as_str())
        .or_else(|| value.get("versionName").and_then(|value| value.as_str()))
        .map(str::to_string);
    (code, name)
}

pub fn sha256_file(path: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 32 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex(&hasher.finalize()))
}

pub fn hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0xf) as usize] as char);
    }
    out
}
