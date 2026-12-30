//! esptool adapter and streaming runner for the built-in ESP8266 profile.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::Duration;

use crate::db::{Error, Result};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Esptool {
    pub program: Vec<String>,
    pub major: u32,
}

impl Esptool {
    pub fn discover(explicit: Option<&str>) -> Result<Self> {
        discover(explicit)
    }
}

impl crate::flash::tool::FlashTool for Esptool {
    fn discover(explicit: Option<&str>) -> Result<Self> {
        discover(explicit)
    }

    fn id(&self) -> &'static str {
        "esptool"
    }

    fn program(&self) -> &[String] {
        &self.program
    }

    fn major(&self) -> u32 {
        self.major
    }

    fn build_command(
        &self,
        port: &str,
        baud: u32,
        images: &[(u64, PathBuf)],
        params: &BTreeMap<String, String>,
    ) -> Vec<String> {
        crate::flash::esptool::build_command(self, port, baud, images, params)
    }
}

#[derive(Clone, Debug)]
pub enum FlashEvent {
    Log(String),
    Phase(String),
    Progress { done: u64, total: u64 },
    Done(std::result::Result<(), String>),
}

pub fn discover(explicit: Option<&str>) -> Result<Esptool> {
    let mut candidates: Vec<Vec<String>> = Vec::new();
    if let Some(explicit) = explicit.filter(|value| !value.trim().is_empty()) {
        candidates.push(explicit.split_whitespace().map(str::to_string).collect());
    }
    candidates.extend([
        vec!["esptool".to_string()],
        vec!["esptool.py".to_string()],
        vec!["python3".to_string(), "-m".to_string(), "esptool".to_string()],
        vec![
            "nix".to_string(),
            "shell".to_string(),
            "nixpkgs#esptool".to_string(),
            "-c".to_string(),
            "esptool".to_string(),
        ],
    ]);
    let mut last_error = None;
    for program in candidates {
        if program.is_empty() {
            continue;
        }
        match probe_version(&program) {
            Ok(major) => return Ok(Esptool { program, major }),
            Err(err) => last_error = Some(err),
        }
    }
    Err(Error::Invalid(last_error.unwrap_or_else(|| {
        "esptool not found; enter the Keel devenv or install esptool".into()
    })))
}

fn probe_version(program: &[String]) -> std::result::Result<u32, String> {
    let mut last = String::new();
    for flag in ["version", "--version"] {
        let output = Command::new(&program[0])
            .args(&program[1..])
            .arg(flag)
            .output();
        match output {
            Ok(output) => {
                let text = format!(
                    "{}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                if output.status.success() || text.to_ascii_lowercase().contains("esptool") {
                    return Ok(parse_major(&text).unwrap_or(4));
                }
                last = format!("{} {flag}: {}", program[0], text.trim());
            }
            Err(err) => {
                last = format!("{}: {err}", program[0]);
                break;
            }
        }
    }
    Err(last)
}

pub fn parse_major(text: &str) -> Option<u32> {
    let lower = text.to_ascii_lowercase();
    let idx = lower.find("esptool")?;
    let rest = &lower[idx + "esptool".len()..];
    let rest = rest.trim_start_matches(|c: char| !c.is_ascii_digit());
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

pub fn build_command(
    tool: &Esptool,
    port: &str,
    baud: u32,
    images: &[(u64, PathBuf)],
    params: &BTreeMap<String, String>,
) -> Vec<String> {
    let mut args = tool.program.clone();
    let new_cli = tool.major >= 5;
    args.push(if new_cli { "write-flash".into() } else { "write_flash".into() });
    args.extend(["--chip".into(), params.get("chip").cloned().unwrap_or_else(|| "esp8266".into())]);
    args.extend(["--port".into(), port.to_string()]);
    args.extend(["--baud".into(), baud.to_string()]);
    let flag = |name: &str| {
        if new_cli {
            format!("--{}", name.replace('_', "-"))
        } else {
            format!("--{name}")
        }
    };
    for (key, value) in [
        ("flash_mode", params.get("flash_mode")),
        ("flash_freq", params.get("flash_freq")),
        ("flash_size", params.get("flash_size")),
    ] {
        if let Some(value) = value {
            args.extend([flag(key), value.clone()]);
        }
    }
    for (offset, path) in images {
        args.push(format!("0x{offset:x}"));
        args.push(path.to_string_lossy().to_string());
    }
    args
}

pub fn run_command(
    command: Vec<String>,
    cancel: Arc<AtomicBool>,
    events: Sender<FlashEvent>,
) -> Result<i32> {
    if command.is_empty() {
        return Err(Error::Invalid("empty flash command".into()));
    }
    let mut child = Command::new(&command[0])
        .args(&command[1..])
        .env("PYTHONUNBUFFERED", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| Error::Invalid(format!("start {}: {err}", command[0])))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out_tx = events.clone();
    let out_thread = std::thread::spawn(move || {
        if let Some(pipe) = stdout {
            for line in BufReader::new(pipe).lines().map_while(|line| line.ok()) {
                let _ = out_tx.send(FlashEvent::Log(line));
            }
        }
    });
    let err_tx = events.clone();
    let err_thread = std::thread::spawn(move || {
        if let Some(pipe) = stderr {
            for line in BufReader::new(pipe).lines().map_while(|line| line.ok()) {
                let _ = err_tx.send(FlashEvent::Log(format!("stderr: {line}")));
            }
        }
    });
    loop {
        if cancel.load(Ordering::Relaxed) {
            kill_and_wait(&mut child);
            let _ = out_thread.join();
            let _ = err_thread.join();
            let _ = events.send(FlashEvent::Done(Err("cancelled".into())));
            return Ok(-1);
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                let _ = out_thread.join();
                let _ = err_thread.join();
                let code = status.code().unwrap_or(1);
                let result = if status.success() {
                    Ok(())
                } else {
                    Err(format!("esptool exited {status}"))
                };
                let _ = events.send(FlashEvent::Done(result));
                return Ok(code);
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(40)),
            Err(err) => {
                kill_and_wait(&mut child);
                let _ = out_thread.join();
                let _ = err_thread.join();
                let _ = events.send(FlashEvent::Done(Err(format!("wait failed: {err}"))));
                return Err(err.into());
            }
        }
    }
}

fn kill_and_wait(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

pub fn discover_ports_hint() -> Vec<PathBuf> {
    crate::serial::discover_ports().into_iter().map(|port| port.path).collect()
}

#[allow(dead_code)]
fn _keep(_: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;
    use keel_wire::FirmwareParam;

    fn params() -> BTreeMap<String, String> {
        [
            ("chip", "esp8266"),
            ("flash_mode", "dio"),
            ("flash_freq", "40m"),
            ("flash_size", "4MB-c1"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
    }

    #[test]
    fn build_command_uses_v4_and_v5_flag_spellings_and_never_erases() {
        let images = vec![(0x1000u64, PathBuf::from("/tmp/app.bin"))];
        let v4 = Esptool { program: vec!["esptool".into()], major: 4 };
        let cmd4 = build_command(&v4, "/dev/ttyUSB0", 460800, &images, &params());
        assert_eq!(cmd4[0], "esptool");
        assert_eq!(cmd4[1], "write_flash");
        assert!(cmd4.contains(&"--flash_mode".to_string()));
        assert!(cmd4.contains(&"--flash_size".to_string()));
        assert!(cmd4.contains(&"0x1000".to_string()));
        assert!(!cmd4.iter().any(|arg| arg.contains("erase")));
        let v5 = Esptool { program: vec!["esptool".into()], major: 5 };
        let cmd5 = build_command(&v5, "/dev/ttyUSB0", 460800, &images, &params());
        assert_eq!(cmd5[1], "write-flash");
        assert!(cmd5.contains(&"--flash-mode".to_string()));
        assert!(cmd5.contains(&"--flash-size".to_string()));
        let _ = FirmwareParam { name: "x".into(), value: "y".into() };
    }

    #[test]
    fn parse_major_reads_esptool_version_strings() {
        assert_eq!(parse_major("esptool.py v4.7.0"), Some(4));
        assert_eq!(parse_major("esptool v5.0.0"), Some(5));
        assert_eq!(parse_major("nonsense"), None);
    }

    #[test]
    fn run_command_streams_and_reports_exit_status() {
        let dir = std::env::temp_dir().join(format!("keel-esptool-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let script = dir.join("mock-esptool");
        std::fs::write(
            &script,
            "#!/bin/sh\necho 'Erasing flash'\necho 'Writing at 0x00001000'\nexit 0\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let tool = discover(Some(&script.to_string_lossy())).unwrap();
        let cmd = build_command(&tool, "/dev/ttyUSB0", 115200, &[], &params());
        let code = run_command(cmd, cancel, tx).unwrap();
        assert_eq!(code, 0);
        let mut lines = Vec::new();
        let mut done = None;
        while let Ok(event) = rx.try_recv() {
            match event {
                FlashEvent::Log(line) => lines.push(line),
                FlashEvent::Done(result) => done = Some(result),
                _ => {}
            }
        }
        assert!(lines.iter().any(|line| line.contains("Writing at")), "{lines:?}");
        assert!(done.unwrap().is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
