//! Dedicated authenticated wire v8 session for firmware manifest/chunk fetches.

use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use keel_wire::{FirmwareChunk, FirmwareImageInfo, FirmwareManifestSnap, Request, Response, FIRMWARE_CHUNK_MAX};

use crate::config::Config;
use crate::db::{Error, Result};
use crate::wire_client::WireClient;

pub struct FirmwareWire {
    config: Config,
    remote: bool,
    wire: Option<String>,
    token: Option<String>,
    client: Option<WireClient>,
}

impl FirmwareWire {
    pub fn new(config: Config, wire: Option<String>, token: Option<String>, local: bool) -> Self {
        let remote = !local && wire.is_some();
        Self {
            config,
            remote,
            wire,
            token,
            client: None,
        }
    }

    fn connect(&mut self) -> Result<()> {
        let client = if self.remote {
            WireClient::connect_remote(
                self.wire.as_deref().unwrap_or(""),
                self.token.as_deref().unwrap_or(""),
                "keel-flash",
            )?
        } else {
            let _ = crate::cli::daemon_json(&self.config, "GET", "/v1/status", None)?;
            WireClient::connect_unix(&self.config.socket_path)?
        };
        self.client = Some(client);
        Ok(())
    }

    fn call_with_retry(&mut self, request: &Request, timeout: Duration) -> Result<Response> {
        let mut last = None;
        for attempt in 0..3 {
            if self.client.is_none() || self.client.as_ref().is_some_and(|c| c.broken) {
                self.connect()?;
            }
            match self.client.as_mut().expect("connected").call(request, timeout) {
                Ok(response) => return Ok(response),
                Err(err) if attempt < 2 => {
                    last = Some(err);
                    self.client = None;
                    std::thread::sleep(Duration::from_millis(150));
                }
                Err(err) => return Err(err),
            }
        }
        Err(last.unwrap_or_else(|| Error::Invalid("firmware wire request failed".into())))
    }

    pub fn manifest(&mut self, target: Option<String>, layout: Option<String>) -> Result<FirmwareManifestSnap> {
        match self.call_with_retry(
            &Request::FirmwareManifest { target, layout },
            Duration::from_secs(15),
        )? {
            Response::FirmwareManifest(snap) => Ok(snap),
            _ => Err(Error::Invalid("unexpected response to firmware manifest".into())),
        }
    }

    pub fn download_image(
        &mut self,
        target: &str,
        image: &FirmwareImageInfo,
        dir: &Path,
        progress: &mut dyn FnMut(u64, u64),
    ) -> Result<PathBuf> {
        let path = dir.join(format!("{}-{}", image.id.replace(['/', '\\'], "_"), image.name));
        let mut file = File::create(&path)?;
        let mut offset = 0u64;
        let mut total_sha = image.sha256.clone();
        let mut total_size = image.size;
        while offset < image.size {
            let max_len = FIRMWARE_CHUNK_MAX.min((image.size - offset).min(u32::MAX as u64) as u32);
            if max_len == 0 {
                break;
            }
            let chunk = match self.call_with_retry(
                &Request::FirmwareImage {
                    target: target.to_string(),
                    id: image.id.clone(),
                    offset,
                    max_len,
                },
                Duration::from_secs(30),
            )? {
                Response::FirmwareChunk(chunk) => chunk,
                _ => return Err(Error::Invalid("unexpected response to firmware image".into())),
            };
            verify_chunk(&chunk, target, &image.id, offset, &mut total_size, &mut total_sha)?;
            if chunk.data.is_empty() {
                return Err(Error::Invalid(format!("empty firmware chunk at offset {offset}")));
            }
            file.write_all(&chunk.data)?;
            offset += chunk.data.len() as u64;
            progress(offset.min(total_size), total_size);
            if chunk.eof && offset != total_size {
                return Err(Error::Invalid("firmware chunk ended early".into()));
            }
        }
        file.flush()?;
        drop(file);
        let (size, sha) = file_sha256(&path)?;
        if size != image.size {
            return Err(Error::Invalid(format!(
                "firmware {} size {size} != expected {}",
                image.id, image.size
            )));
        }
        if sha != image.sha256 {
            return Err(Error::Invalid(format!("firmware {} sha256 mismatch", image.id)));
        }
        Ok(path)
    }
}

fn verify_chunk(
    chunk: &FirmwareChunk,
    target: &str,
    id: &str,
    expected_offset: u64,
    total_size: &mut u64,
    total_sha: &mut String,
) -> Result<()> {
    if chunk.target != target || chunk.id != id {
        return Err(Error::Invalid("firmware chunk id mismatch".into()));
    }
    if chunk.offset != expected_offset {
        return Err(Error::Invalid(format!(
            "firmware chunk offset {} != {expected_offset}",
            chunk.offset
        )));
    }
    if chunk.total_size != *total_size || chunk.sha256 != *total_sha {
        return Err(Error::Invalid("firmware changed during transfer".into()));
    }
    let _ = (total_size, total_sha);
    if chunk.data.len() > expected_offset.saturating_add(chunk.total_size) as usize {
        return Err(Error::Invalid("firmware chunk too large".into()));
    }
    Ok(())
}

pub fn file_sha256(path: &Path) -> Result<(u64, String)> {
    use sha2::{Digest, Sha256};
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = std::io::Read::read(&mut file, &mut buf)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        hasher.update(&buf[..n]);
    }
    Ok((total, crate::remote::hex(&hasher.finalize())))
}
