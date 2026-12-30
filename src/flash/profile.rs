//! Generic device profiles and flash-safety validation.

use std::collections::BTreeMap;

use keel_wire::{FirmwareImageInfo, FirmwareManifestSnap};

use crate::db::{Error, Result};

#[derive(Clone, Debug)]
pub struct ProtectedRange {
    pub start: u64,
    pub end: u64,
    pub label: &'static str,
}

#[derive(Clone, Debug)]
pub enum SlotSource {
    App,
    Sdk(&'static str),
}

#[derive(Clone, Debug)]
pub struct SlotDef {
    pub id: &'static str,
    pub offset: u64,
    pub source: SlotSource,
}

/// Data-driven MCU flash profile shared by the daemon and the built-in flasher.
pub struct DeviceProfile {
    pub id: &'static str,
    pub flash_limit: u64,
    pub protected: Vec<ProtectedRange>,
    pub params: Vec<(&'static str, &'static str)>,
    pub layouts: BTreeMap<&'static str, Vec<SlotDef>>,
    pub tool: &'static str,
    pub port_hints: Vec<&'static str>,
}

pub type FlashProfile = DeviceProfile;

pub fn profile_exists(id: &str) -> bool {
    id == "esp8266"
}

pub fn profile(id: &str) -> Option<DeviceProfile> {
    if id != "esp8266" {
        return None;
    }
    let mut layouts = BTreeMap::new();
    layouts.insert(
        "app",
        vec![SlotDef {
            id: "app",
            offset: 0x1000,
            source: SlotSource::App,
        }],
    );
    layouts.insert(
        "full",
        vec![
            SlotDef { id: "boot", offset: 0x0, source: SlotSource::Sdk("boot_v1.7.bin") },
            SlotDef { id: "app", offset: 0x1000, source: SlotSource::App },
            SlotDef { id: "init-data", offset: 0x3FC000, source: SlotSource::Sdk("esp_init_data_default_v08.bin") },
            SlotDef { id: "blank-3fe000", offset: 0x3FE000, source: SlotSource::Sdk("blank.bin") },
            SlotDef { id: "blank-3ff000", offset: 0x3FF000, source: SlotSource::Sdk("blank.bin") },
        ],
    );
    Some(DeviceProfile {
        id: "esp8266",
        flash_limit: 0x400000,
        protected: vec![
            ProtectedRange { start: 0x3F8000, end: 0x3FA000, label: "config store" },
            ProtectedRange { start: 0x3FB000, end: 0x3FC000, label: "RF calibration" },
        ],
        params: vec![
            ("chip", "esp8266"),
            ("flash_mode", "dio"),
            ("flash_freq", "40m"),
            ("flash_size", "4MB-c1"),
        ],
        layouts,
        tool: "esptool",
        port_hints: vec!["/dev/ttyUSB*", "/dev/ttyACM*", "/dev/serial/by-id/*"],
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImagePlacement {
    pub id: String,
    pub name: String,
    pub offset: u64,
    pub size: u64,
    pub sha256: String,
    pub path: Option<std::path::PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlashPlan {
    pub target: String,
    pub profile: String,
    pub tool: String,
    pub layout: String,
    pub flash_limit: u64,
    pub protected_ranges: Vec<(u64, u64, String)>,
    pub params: Vec<(String, String)>,
    pub images: Vec<ImagePlacement>,
}

impl FlashPlan {
    pub fn from_manifest(manifest: &FirmwareManifestSnap) -> Result<Self> {
        if !manifest.available {
            return Err(Error::Invalid(
                manifest
                    .error
                    .clone()
                    .unwrap_or_else(|| "firmware manifest is unavailable".into()),
            ));
        }
        let mut plan = Self {
            target: manifest.target.clone(),
            profile: manifest.profile.clone(),
            tool: manifest.tool.clone(),
            layout: manifest.layout.clone(),
            flash_limit: manifest.flash_limit,
            protected_ranges: manifest
                .protected_ranges
                .iter()
                .map(|r| (r.start, r.end, r.label.clone()))
                .collect(),
            params: manifest
                .params
                .iter()
                .map(|p| (p.name.clone(), p.value.clone()))
                .collect(),
            images: manifest
                .images
                .iter()
                .map(|image| ImagePlacement {
                    id: image.id.clone(),
                    name: image.name.clone(),
                    offset: image.offset,
                    size: image.size,
                    sha256: image.sha256.clone(),
                    path: None,
                })
                .collect(),
        };
        validate_plan(&plan)?;
        plan.images.sort_by_key(|image| image.offset);
        Ok(plan)
    }
}

pub fn validate_images(images: &[FirmwareImageInfo], flash_limit: u64, protected: &[(u64, u64, String)]) -> Result<()> {
    if images.is_empty() {
        return Err(Error::Invalid("firmware layout has no images".into()));
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut errors = Vec::new();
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
        if end > flash_limit {
            errors.push(format!(
                "image {} ends at 0x{end:x}, beyond flash limit 0x{flash_limit:x}",
                image.id
            ));
        }
        for (start, range_end, label) in protected {
            if image.offset < *range_end && end > *start {
                errors.push(format!(
                    "image {} at 0x{:x} overlaps protected {} 0x{start:x}..0x{range_end:x}",
                    image.id, image.offset, label
                ));
            }
        }
    }
    for (i, left) in images.iter().enumerate() {
        for right in images.iter().skip(i + 1) {
            let left_end = left.offset.saturating_add(left.size);
            let right_end = right.offset.saturating_add(right.size);
            if left.offset < right_end && right.offset < left_end {
                errors.push(format!("images {} and {} overlap", left.id, right.id));
            }
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(Error::Invalid(errors.join("; ")))
    }
}

pub fn validate_plan(plan: &FlashPlan) -> Result<()> {
    let images: Vec<FirmwareImageInfo> = plan
        .images
        .iter()
        .map(|image| FirmwareImageInfo {
            id: image.id.clone(),
            name: image.name.clone(),
            offset: image.offset,
            size: image.size,
            sha256: image.sha256.clone(),
            modified: None,
        })
        .collect();
    validate_images(&images, plan.flash_limit, &plan.protected_ranges)?;
    let safe_name = |name: &str| {
        !name.is_empty()
            && name != "."
            && name != ".."
            && !name.contains('/')
            && !name.contains('\\')
            && !name.contains('\0')
    };
    for image in &plan.images {
        if !safe_name(&image.name) {
            return Err(Error::Invalid(format!("unsafe firmware filename {:?}", image.name)));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(id: &str, offset: u64, size: u64) -> FirmwareImageInfo {
        FirmwareImageInfo {
            id: id.into(),
            name: format!("{id}.bin"),
            offset,
            size,
            sha256: "00".into(),
            modified: None,
        }
    }

    #[test]
    fn validation_rejects_overlaps_protected_limits_and_duplicates() {
        let limits = 0x400000;
        let protected = vec![(0x3F8000, 0x3FA000, "config".into())];
        assert!(validate_images(&[image("a", 0, 4), image("b", 4, 4)], limits, &protected).is_ok());
        for images in [
            vec![image("a", 0, 8), image("b", 4, 8)],
            vec![image("a", 0x3F7FF0, 0x100)],
            vec![image("a", 0x3FFFF0, 0x20)],
            vec![image("a", 0, 0)],
            vec![image("a", 0, 4), image("a", 8, 4)],
        ] {
            assert!(validate_images(&images, limits, &protected).is_err(), "{images:?}");
        }
    }
}
