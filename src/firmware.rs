//! Host-side firmware profiles and v8 wire manifest/chunk responses.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::sync::{Mutex, OnceLock};
use std::time::UNIX_EPOCH;

use keel_wire::{
    FirmwareChunk, FirmwareImageInfo, FirmwareManifestSnap, FirmwareParam,
    FirmwareProtectedRange, FIRMWARE_CHUNK_MAX,
};

use crate::config::{Config, FirmwareTarget};
use crate::db::{Error, Result};
use crate::flash::profile::{profile, DeviceProfile, SlotDef, SlotSource};

fn slot_path(target: &FirmwareTarget, source: &SlotSource) -> std::result::Result<std::path::PathBuf, String> {
    match source {
        SlotSource::App => Ok(target.app.clone()),
        SlotSource::Sdk(name) => {
            let Some(dir) = target.sdk_dir.as_ref() else {
                return Err(format!("sdk_dir is not configured for {}", target.app.display()));
            };
            let direct = dir.join(name);
            if direct.is_file() {
                return Ok(direct);
            }
            let nested = dir.join("bin").join(name);
            if nested.is_file() {
                return Ok(nested);
            }
            Ok(direct)
        }
    }
}

pub fn validate_layout(
    prof: &DeviceProfile,
    slots: &[SlotDef],
    images: &[FirmwareImageInfo],
) -> Vec<String> {
    let mut errors = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for image in images {
        if !seen.insert(image.id.clone()) {
            errors.push(format!("duplicate image id {}", image.id));
        }
        if image.size == 0 {
            errors.push(format!("image {} is empty", image.id));
        }
        let Some(end) = image.offset.checked_add(image.size) else {
            errors.push(format!("image {} offset overflows", image.id));
            continue;
        };
        if end > prof.flash_limit {
            errors.push(format!(
                "image {} ends at 0x{end:x}, beyond flash limit 0x{:x}",
                image.id, prof.flash_limit
            ));
        }
        for range in &prof.protected {
            if image.offset < range.end && end > range.start {
                errors.push(format!(
                    "image {} at 0x{:x} overlaps protected {} 0x{:x}..0x{:x}",
                    image.id, image.offset, range.label, range.start, range.end
                ));
            }
        }
    }
    for (i, a) in images.iter().enumerate() {
        for b in images.iter().skip(i + 1) {
            let a_end = a.offset.saturating_add(a.size);
            let b_end = b.offset.saturating_add(b.size);
            if a.offset < b_end && b.offset < a_end {
                errors.push(format!("images {} and {} overlap", a.id, b.id));
            }
        }
    }
    let slot_ids: std::collections::BTreeSet<&str> = slots.iter().map(|s| s.id).collect();
    let image_ids: std::collections::BTreeSet<&str> = images.iter().map(|i| i.id.as_str()).collect();
    if slot_ids != image_ids {
        errors.push("layout slots and image ids disagree".into());
    }
    errors
}

fn sha256_file(path: &std::path::Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(crate::remote::hex(&hasher.finalize()))
}

fn modified_string(meta: &fs::Metadata) -> Option<String> {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs().to_string())
}

fn signature(target_name: &str, target: &FirmwareTarget, layout: &str) -> String {
    let prof = profile(&target.profile);
    let mut sig = format!("{target_name}|{}|{layout}", target.profile);
    if let Some(prof) = prof {
        if let Some(slots) = prof.layouts.get(layout) {
            for slot in slots {
                if let Ok(path) = slot_path(target, &slot.source) {
                    let meta = fs::metadata(&path).ok();
                    sig.push_str(&format!(
                        "|{}:{}:{}:{}",
                        slot.id,
                        path.display(),
                        meta.as_ref().map(|m| m.len()).unwrap_or(0),
                        meta.as_ref()
                            .and_then(|m| m.modified().ok())
                            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                            .map(|d| d.as_nanos())
                            .unwrap_or(0),
                    ));
                }
            }
        }
    }
    sig
}

fn manifest_cached(config: &Config, target: Option<&str>, layout: Option<&str>) -> FirmwareManifestSnap {
    let available_targets: Vec<String> = config.firmware.targets.keys().cloned().collect();
    let target_name = target
        .map(str::to_string)
        .or_else(|| config.firmware.default_target.clone())
        .or_else(|| available_targets.first().cloned());
    let Some(target_name) = target_name else {
        return error_manifest(
            "no [firmware.<target>] targets are configured".into(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            available_targets,
            Vec::new(),
            0,
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );
    };
    let Some(target) = config.firmware.targets.get(&target_name) else {
        return error_manifest(
            format!("unknown firmware target {target_name}"),
            target_name,
            String::new(),
            String::new(),
            String::new(),
            available_targets,
            Vec::new(),
            0,
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );
    };
    let Some(prof) = profile(&target.profile) else {
        return error_manifest(
            format!("unknown firmware profile {}", target.profile),
            target_name,
            target.profile.clone(),
            String::new(),
            layout.unwrap_or(&target.default_layout).to_string(),
            available_targets,
            Vec::new(),
            0,
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );
    };
    let layout_name = layout.map(str::to_string).unwrap_or_else(|| target.default_layout.clone());
    let available_layouts: Vec<String> = prof.layouts.keys().map(|name| name.to_string()).collect();
    let protected: Vec<FirmwareProtectedRange> = prof
        .protected
        .iter()
        .map(|range| FirmwareProtectedRange {
            start: range.start,
            end: range.end,
            label: range.label.to_string(),
        })
        .collect();
    let params: Vec<FirmwareParam> = prof
        .params
        .iter()
        .map(|(name, value)| FirmwareParam { name: name.to_string(), value: value.to_string() })
        .collect();
    let Some(slots) = prof.layouts.get(layout_name.as_str()) else {
        return error_manifest(
            format!("unknown layout {layout_name}; available: {}", available_layouts.join(", ")),
            target_name,
            prof.id.to_string(),
            prof.tool.to_string(),
            layout_name,
            available_targets,
            available_layouts,
            prof.flash_limit,
            protected,
            params,
            Vec::new(),
        );
    };
    let sig = signature(&target_name, target, &layout_name);
    let cache_key = format!("{target_name}|{layout_name}");
    static CACHE: OnceLock<Mutex<HashMap<String, (String, FirmwareManifestSnap)>>> = OnceLock::new();
    if let Ok(guard) = CACHE.get_or_init(|| Mutex::new(HashMap::new())).lock() {
        if let Some((cached_sig, snap)) = guard.get(&cache_key) {
            if cached_sig == &sig {
                return snap.clone();
            }
        }
    }
    let mut errors = Vec::new();
    let mut images = Vec::new();
    for slot in slots {
        let path = match slot_path(target, &slot.source) {
            Ok(path) => path,
            Err(err) => {
                errors.push(format!("{}: {err}", slot.id));
                continue;
            }
        };
        let meta = match fs::metadata(&path) {
            Ok(meta) => meta,
            Err(_) => {
                errors.push(format!("missing image {}: {}", slot.id, path.display()));
                continue;
            }
        };
        if !meta.is_file() {
            errors.push(format!("image {} is not a file: {}", slot.id, path.display()));
            continue;
        }
        let size = meta.len();
        if size == 0 {
            errors.push(format!("image {} is empty: {}", slot.id, path.display()));
            continue;
        }
        let sha = match sha256_file(&path) {
            Ok(sha) => sha,
            Err(err) => {
                errors.push(format!("cannot read image {}: {err}", slot.id));
                continue;
            }
        };
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("image.bin")
            .to_string();
        images.push(FirmwareImageInfo {
            id: slot.id.to_string(),
            name,
            offset: slot.offset,
            size,
            sha256: sha,
            modified: modified_string(&meta),
        });
    }
    errors.extend(validate_layout(&prof, slots, &images));
    let available = errors.is_empty();
    let snap = FirmwareManifestSnap {
        available,
        error: if available { None } else { Some(errors.join("; ")) },
        target: target_name,
        profile: prof.id.to_string(),
        tool: prof.tool.to_string(),
        layout: layout_name,
        available_targets,
        available_layouts,
        flash_limit: prof.flash_limit,
        protected_ranges: protected,
        params,
        images,
    };
    if let Ok(mut guard) = CACHE.get_or_init(|| Mutex::new(HashMap::new())).lock() {
        guard.insert(cache_key, (sig, snap.clone()));
    }
    snap
}

#[allow(clippy::too_many_arguments)]
fn error_manifest(
    error: String,
    target: String,
    profile: String,
    tool: String,
    layout: String,
    available_targets: Vec<String>,
    available_layouts: Vec<String>,
    flash_limit: u64,
    protected_ranges: Vec<FirmwareProtectedRange>,
    params: Vec<FirmwareParam>,
    images: Vec<FirmwareImageInfo>,
) -> FirmwareManifestSnap {
    FirmwareManifestSnap {
        available: false,
        error: Some(error),
        target,
        profile,
        tool,
        layout,
        available_targets,
        available_layouts,
        flash_limit,
        protected_ranges,
        params,
        images,
    }
}

pub fn manifest(config: &Config, target: Option<&str>, layout: Option<&str>) -> FirmwareManifestSnap {
    manifest_cached(config, target, layout)
}

fn layout_for_image(config: &Config, target_name: &str, id: &str) -> Option<String> {
    let target = config.firmware.targets.get(target_name)?;
    let prof = profile(&target.profile)?;
    let mut order: Vec<&str> = vec![target.default_layout.as_str()];
    for name in prof.layouts.keys() {
        if *name != target.default_layout.as_str() {
            order.push(name);
        }
    }
    for layout in order {
        if prof
            .layouts
            .get(layout)
            .is_some_and(|slots| slots.iter().any(|slot| slot.id == id))
        {
            return Some(layout.to_string());
        }
    }
    None
}

pub fn chunk(
    config: &Config,
    target_name: &str,
    id: &str,
    offset: u64,
    max_len: u32,
) -> Result<FirmwareChunk> {
    if max_len == 0 {
        return Err(Error::Invalid("max_len must be greater than zero".into()));
    }
    let Some(layout) = layout_for_image(config, target_name, id) else {
        return Err(Error::NotFound(format!("firmware image {target_name}/{id}")));
    };
    let snap = manifest_cached(config, Some(target_name), Some(&layout));
    if !snap.available {
        return Err(Error::Invalid(
            snap.error.unwrap_or_else(|| "firmware manifest unavailable".into()),
        ));
    }
    let image = snap
        .images
        .iter()
        .find(|image| image.id == id)
        .ok_or_else(|| Error::NotFound(format!("firmware image {id}")))?;
    if offset >= image.size {
        return Err(Error::Invalid(format!(
            "offset {offset} is past image size {}",
            image.size
        )));
    }
    let target = config
        .firmware
        .targets
        .get(target_name)
        .ok_or_else(|| Error::NotFound(target_name.to_string()))?;
    let prof = profile(&target.profile).ok_or_else(|| Error::Invalid("unknown profile".into()))?;
    let slots = prof
        .layouts
        .get(layout.as_str())
        .ok_or_else(|| Error::Invalid("unknown layout".into()))?;
    let slot = slots
        .iter()
        .find(|slot| slot.id == id)
        .ok_or_else(|| Error::NotFound(id.to_string()))?;
    let path = slot_path(target, &slot.source).map_err(Error::Invalid)?;
    let meta = fs::metadata(&path)?;
    if meta.len() != image.size {
        return Err(Error::Invalid(format!(
            "image {id} changed size during transfer; refresh the manifest"
        )));
    }
    let len = (max_len.min(FIRMWARE_CHUNK_MAX) as u64).min(image.size - offset);
    let mut file = File::open(&path)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut data = vec![0u8; len as usize];
    file.read_exact(&mut data)?;
    let eof = offset + len == image.size;
    Ok(FirmwareChunk {
        id: image.id.clone(),
        target: target_name.to_string(),
        offset,
        total_size: image.size,
        sha256: image.sha256.clone(),
        data,
        eof,
    })
}
