//! Interactive multi-target Flasher view.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;

use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph, Wrap};
use ratatui::Frame;

use crate::config::Config;
use crate::flash::{
    discover_tool, run_command, FlashEvent, FlashPlan, FirmwareWire,
};
use crate::serial;

use super::{clip, Key, TuiOptions};

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum FlashAction {
    None,
    Back,
    StartRun,
}

pub(crate) struct FlashView {
    config: Option<Config>,
    options: TuiOptions,
    manifest: Option<keel_wire::FirmwareManifestSnap>,
    target: Option<String>,
    layout: Option<String>,
    ports: Vec<PathBuf>,
    port_index: usize,
    custom_port: Option<String>,
    baud: u32,
    dry_run: bool,
    reopen_monitor: bool,
    log: Vec<String>,
    scroll: u16,
    busy: bool,
    confirm: bool,
    manifest_rx: Option<Receiver<std::result::Result<keel_wire::FirmwareManifestSnap, String>>>,
    run_rx: Option<Receiver<FlashEvent>>,
    cancel: Arc<AtomicBool>,
    finished: Option<bool>,
    status: String,
    editing_port: Option<String>,
}

impl Default for FlashView {
    fn default() -> Self {
        Self {
            config: None,
            options: TuiOptions::default(),
            manifest: None,
            target: None,
            layout: None,
            ports: Vec::new(),
            port_index: 0,
            custom_port: None,
            baud: 460800,
            dry_run: false,
            reopen_monitor: true,
            log: Vec::new(),
            scroll: 0,
            busy: false,
            confirm: false,
            manifest_rx: None,
            run_rx: None,
            cancel: Arc::new(AtomicBool::new(false)),
            finished: None,
            status: "press r to load firmware manifest".into(),
            editing_port: None,
        }
    }
}

impl FlashView {
    pub(crate) fn ensure(&mut self, config: &Config, options: &TuiOptions) {
        if self.config.is_none() {
            self.config = Some(config.clone());
            self.options = options.clone();
            self.baud = config.client.baud.unwrap_or(460800);
            self.reopen_monitor = config.client.reopen_monitor;
            self.custom_port = config.client.serial_port.clone();
            self.ports = serial::discover_ports().into_iter().map(|p| p.path).collect();
            self.target = config.client.target.clone();
            self.refresh_manifest();
        }
    }

    fn target_args(&self) -> (Option<String>, Option<String>) {
        (self.target.clone(), self.layout.clone())
    }

    pub(crate) fn refresh_manifest(&mut self) {
        let Some(config) = self.config.clone() else {
            return;
        };
        if self.busy {
            return;
        }
        let (target, layout) = self.target_args();
        let (tx, rx) = mpsc::channel();
        let options = self.options.clone();
        let main = std::thread::Builder::new()
            .name("keel-flash-manifest".into())
            .spawn(move || {
                let mut wire = FirmwareWire::new(
                    config,
                    options.wire.clone(),
                    options.token.clone(),
                    !options.remote(),
                );
                let result = wire
                    .manifest(target, layout)
                    .map_err(|err| err.to_string());
                let _ = tx.send(result);
            });
        if main.is_ok() {
            self.manifest_rx = Some(rx);
            self.status = "loading firmware manifest...".into();
        } else {
            self.status = "failed to start manifest refresh thread".into();
        }
    }

    fn effective_port(&self) -> Option<String> {
        if let Some(custom) = &self.custom_port {
            if !custom.trim().is_empty() {
                return Some(custom.clone());
            }
        }
        self.ports.get(self.port_index).map(|p| p.to_string_lossy().to_string())
    }

    fn cycle<T: Clone>(items: &[T], current: Option<&T>) -> Option<T>
    where
        T: PartialEq,
    {
        if items.is_empty() {
            return None;
        }
        let next = current
            .and_then(|cur| items.iter().position(|item| item == cur))
            .map(|idx| (idx + 1) % items.len())
            .unwrap_or(0);
        items.get(next).cloned()
    }

    pub(crate) fn can_open_modes(&self) -> bool {
        !self.busy && !self.confirm && self.editing_port.is_none()
    }

    pub(crate) fn on_key(&mut self, key: Key) -> FlashAction {
        if let Some(mut buf) = self.editing_port.take() {
            match key {
                Key::Esc => {
                    self.status = "custom port cancelled".into();
                }
                Key::Enter => {
                    self.custom_port = Some(buf.trim().to_string());
                    self.status = format!("custom port {}", buf.trim());
                }
                Key::Backspace => {
                    buf.pop();
                    self.editing_port = Some(buf);
                }
                Key::Char(ch) if !ch.is_control() => {
                    buf.push(ch);
                    self.editing_port = Some(buf);
                }
                _ => self.editing_port = Some(buf),
            }
            return FlashAction::None;
        }
        if self.busy {
            return match key {
                Key::Char('c') => {
                    self.cancel.store(true, Ordering::Relaxed);
                    self.status = "cancelling flash...".into();
                    FlashAction::None
                }
                Key::Esc => {
                    self.status = "flash is running; press c to cancel".into();
                    FlashAction::None
                }
                _ => FlashAction::None,
            };
        }
        if self.confirm {
            return match key {
                Key::Char('y') | Key::Enter => {
                    self.confirm = false;
                    FlashAction::StartRun
                }
                Key::Char('n') | Key::Esc => {
                    self.confirm = false;
                    self.status = "flash cancelled".into();
                    FlashAction::None
                }
                _ => FlashAction::None,
            };
        }
        match key {
            Key::Esc | Key::Char('F') => FlashAction::Back,
            Key::Char('r') => {
                self.refresh_manifest();
                FlashAction::None
            }
            Key::Char('t') => {
                let items = self
                    .manifest
                    .as_ref()
                    .map(|m| m.available_targets.clone())
                    .unwrap_or_default();
                self.target = Self::cycle(&items, self.target.as_ref());
                self.layout = None;
                self.refresh_manifest();
                FlashAction::None
            }
            Key::Char('l') => {
                let items = self
                    .manifest
                    .as_ref()
                    .map(|m| m.available_layouts.clone())
                    .unwrap_or_default();
                self.layout = Self::cycle(&items, self.layout.as_ref());
                self.refresh_manifest();
                FlashAction::None
            }
            Key::Char('p') => {
                if !self.ports.is_empty() {
                    self.custom_port = None;
                    self.port_index = (self.port_index + 1) % self.ports.len();
                    self.status = format!("port {}", self.ports[self.port_index].display());
                } else {
                    self.status = "no serial ports detected".into();
                }
                FlashAction::None
            }
            Key::Char('P') => {
                self.editing_port = Some(self.effective_port().unwrap_or_default());
                self.status = "edit serial port".into();
                FlashAction::None
            }
            Key::Char('b') => {
                self.baud = match self.baud {
                    115200 => 460800,
                    460800 => 921600,
                    _ => 115200,
                };
                self.status = format!("baud {}", self.baud);
                FlashAction::None
            }
            Key::Char('d') => {
                self.dry_run = !self.dry_run;
                self.status = if self.dry_run { "dry-run on".into() } else { "dry-run off".into() };
                FlashAction::None
            }
            Key::Char('o') => {
                self.reopen_monitor = !self.reopen_monitor;
                self.status = format!("reopen monitor {}", if self.reopen_monitor { "on" } else { "off" });
                FlashAction::None
            }
            Key::Char('j') | Key::Down => {
                self.scroll = self.scroll.saturating_add(1);
                FlashAction::None
            }
            Key::Char('k') | Key::Up => {
                self.scroll = self.scroll.saturating_sub(1);
                FlashAction::None
            }
            Key::PageDown | Key::HalfDown => {
                self.scroll = self.scroll.saturating_add(10);
                FlashAction::None
            }
            Key::PageUp | Key::HalfUp => {
                self.scroll = self.scroll.saturating_sub(10);
                FlashAction::None
            }
            Key::Enter | Key::Char('s') => {
                if self.manifest.as_ref().is_some_and(|m| !m.available) {
                    self.status = "manifest has errors; fix and refresh".into();
                    return FlashAction::None;
                }
                if self.manifest.is_none() {
                    self.status = "manifest not loaded yet".into();
                    return FlashAction::None;
                }
                if self.effective_port().is_none() {
                    self.status = "select a serial port with p or P".into();
                    return FlashAction::None;
                }
                if self.dry_run {
                    FlashAction::StartRun
                } else {
                    self.confirm = true;
                    self.status = "confirm flash: y starts, n or esc cancels".into();
                    FlashAction::None
                }
            }
            _ => FlashAction::None,
        }
    }

    pub(crate) fn dry_run(&self) -> bool {
        self.dry_run
    }

    pub(crate) fn reopen_monitor(&self) -> bool {
        self.reopen_monitor
    }

    pub(crate) fn begin_run(&mut self) {
        if self.busy {
            return;
        }
        let Some(manifest) = self.manifest.clone() else { return; };
        let plan = match FlashPlan::from_manifest(&manifest) {
            Ok(plan) => plan,
            Err(err) => {
                self.log.push(format!("validation error: {err}"));
                self.status = "validation failed".into();
                return;
            }
        };
        let Some(config) = self.config.clone() else { return; };
        let Some(port) = self.effective_port() else {
            self.status = "no serial port".into();
            return;
        };
        let dry_run = self.dry_run;
        let baud = self.baud;
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = cancel.clone();
        self.run_rx = Some(rx);
        self.busy = true;
        self.finished = None;
        self.log.clear();
        self.scroll = 0;
        self.status = if dry_run { "preparing dry-run...".into() } else { "starting flash...".into() };
        let options = self.options.clone();
        let explicit_tool = config.client.esptool.clone().or_else(|| std::env::var("KEEL_ESPTOOL").ok());
        let spawn = std::thread::Builder::new()
            .name("keel-flash-run".into())
            .spawn(move || {
                struct TempDir(PathBuf);
                impl Drop for TempDir {
                    fn drop(&mut self) {
                        let _ = std::fs::remove_dir_all(&self.0);
                    }
                }
                let run = (|| -> std::result::Result<(), String> {
                    let _ = tx.send(FlashEvent::Phase("discovering flash tool".into()));
                    let tool = discover_tool(&plan.tool, explicit_tool.as_deref())
                        .map_err(|e| e.to_string())?;
                    let version = tool.probe_version().unwrap_or_default();
                    let _ = tx.send(FlashEvent::Log(format!(
                        "using {} {}",
                        tool.id(),
                        version
                    )));
                    let dir = std::env::temp_dir().join(format!(
                        "keel-flash-{}-{}",
                        std::process::id(),
                        std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_nanos())
                            .unwrap_or(0)
                    ));
                    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
                    }
                    let _temp = TempDir(dir.clone());
                    let mut downloaded = Vec::new();
                    if !dry_run {
                        let mut wire = FirmwareWire::new(
                            config.clone(),
                            options.wire.clone(),
                            options.token.clone(),
                            !options.remote(),
                        );
                        for image in &plan.images {
                            let info = manifest
                                .images
                                .iter()
                                .find(|i| i.id == image.id)
                                .ok_or_else(|| format!("missing image metadata {}", image.id))?;
                            let _ = tx.send(FlashEvent::Phase(format!("downloading {}", image.id)));
                            let path = wire
                                .download_image(&plan.target, info, &dir, &mut |done, total| {
                                    let _ = tx.send(FlashEvent::Progress { done, total });
                                })
                                .map_err(|e| e.to_string())?;
                            downloaded.push((image.offset, path));
                        }
                    } else {
                        for image in &plan.images {
                            let p = dir.join(format!("{}-{}", image.id, image.name));
                            let _ = std::fs::write(&p, b"");
                            downloaded.push((image.offset, p));
                        }
                    }
                    let params: std::collections::BTreeMap<String, String> =
                        plan.params.iter().cloned().collect();
                    let cmd = tool.build_command(&port, baud, &downloaded, &params);
                    let _ = tx.send(FlashEvent::Log(format!("command: {}", cmd.join(" "))));
                    if dry_run {
                        let _ = tx.send(FlashEvent::Phase("dry-run complete".into()));
                        return Ok(());
                    }
                    let _lock = serial::acquire_port(Path::new(&port)).map_err(|e| e.to_string())?;
                    let events = tx.clone();
                    run_command(cmd, cancel, events).map_err(|e| e.to_string())?;
                    Ok(())
                })();
                if let Err(err) = run {
                    let _ = tx.send(FlashEvent::Done(Err(err)));
                }
            });
        if spawn.is_err() {
            self.busy = false;
            self.status = "failed to start flash thread".into();
        }
    }

    pub(crate) fn poll(&mut self) -> Option<bool> {
        if let Some(rx) = self.manifest_rx.take() {
            match rx.try_recv() {
                Ok(Ok(manifest)) => {
                    self.target = Some(manifest.target.clone());
                    self.layout = Some(manifest.layout.clone());
                    self.manifest = Some(manifest);
                    self.status = format!("manifest {}", if self.manifest.as_ref().is_some_and(|m| m.available) { "ready" } else { "error" });
                }
                Ok(Err(err)) => {
                    self.status = format!("manifest error: {err}");
                    self.log.push(format!("manifest error: {err}"));
                }
                Err(mpsc::TryRecvError::Empty) => {
                    // keep receiver for next poll
                    self.manifest_rx = Some(rx);
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.status = "manifest request ended".into();
                }
            }
        }
        if let Some(rx) = self.run_rx.take() {
            let mut keep = true;
            loop {
                match rx.try_recv() {
                    Ok(FlashEvent::Log(line)) => self.log.push(line),
                    Ok(FlashEvent::Phase(phase)) => self.status = phase,
                    Ok(FlashEvent::Progress { done, total }) => {
                        self.status = format!("downloading {done}/{total}");
                    }
                    Ok(FlashEvent::Done(result)) => {
                        keep = false;
                        self.busy = false;
                        match result {
                            Ok(()) => {
                                let ok = self.status.contains("dry-run") || self.status == "dry-run complete";
                                let _ = ok;
                                self.status = if self.dry_run { "dry-run ok".into() } else { "flash ok".into() };
                                self.log.push("done".into());
                                self.finished = Some(true);
                                self.status = "done".into();
                            }
                            Err(err) => {
                                self.status = format!("failed: {err}");
                                self.log.push(format!("error: {err}"));
                                self.finished = Some(false);
                            }
                        }
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        keep = false;
                        self.busy = false;
                        if self.finished.is_none() {
                            self.status = "flash thread ended".into();
                        }
                        break;
                    }
                }
            }
            if keep {
                self.run_rx = Some(rx);
            }
        }
        self.finished.take()
    }

    pub(crate) fn draw(&mut self, frame: &mut Frame, area: Rect) {
        let chunks = Layout::vertical([Constraint::Min(4), Constraint::Length(1)]).split(area);
        let block = Block::default()
            .title(Span::styled(
                format!(
                    " FLASH{} ",
                    self.options
                        .host_label()
                        .map(|h| format!(" · remote:{h}"))
                        .unwrap_or_default()
                ),
                Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
            ))
            .borders(Borders::ALL)
            .border_type(BorderType::Double)
            .border_style(Style::default().fg(Color::Cyan));
        let inner = block.inner(chunks[0]);
        frame.render_widget(block, chunks[0]);
        if inner.height == 0 || inner.width == 0 {
            return;
        }
        let mut lines = Vec::new();
        lines.push(Line::from(format!(
            "target: {}   layout: {}   dry-run: {}   reopen-monitor: {}",
            self.target.as_deref().unwrap_or("-"),
            self.layout.as_deref().unwrap_or("-"),
            if self.dry_run { "on" } else { "off" },
            if self.reopen_monitor { "on" } else { "off" },
        )));
        lines.push(Line::from(vec![
            Span::raw("port: "),
            Span::raw(self.effective_port().unwrap_or_else(|| "none".into())),
            Span::raw(format!("   baud: {}", self.baud)),
        ]));
        if let Some(editing) = &self.editing_port {
            lines.push(Line::from(format!("port> {editing}")));
        }
        if let Some(manifest) = &self.manifest {
            if let Some(err) = &manifest.error {
                lines.push(Line::from(Span::styled(
                    format!("error: {err}"),
                    Style::default().fg(Color::Red),
                )));
            }
            lines.push(Line::from(Span::styled(
                "images",
                Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
            )));
            for image in &manifest.images {
                lines.push(Line::from(format!(
                    "  {:<14} {:<22} 0x{:x}  {:>8}  {}",
                    image.id,
                    image.name,
                    image.offset,
                    image.size,
                    &image.sha256[..image.sha256.len().min(12)]
                )));
            }
        } else {
            lines.push(Line::from("no manifest loaded"));
        }
        let log_start = lines.len() + 1;
        let log_height = inner.height.saturating_sub(log_start as u16 + 1) as usize;
        let max_scroll = self.log.len().saturating_sub(log_height) as u16;
        if self.scroll > max_scroll {
            self.scroll = max_scroll;
        }
        let visible: Vec<Line> = self
            .log
            .iter()
            .skip(self.scroll as usize)
            .take(log_height)
            .map(|line| Line::from(clip(line, inner.width as usize)))
            .collect();
        for line in &lines {
            if let Some(last) = line.spans.last() {
                let _ = last;
            }
        }
        let mut all: Vec<Line> = lines
            .into_iter()
            .map(|l| Line::from(clip(&l.to_string(), inner.width as usize)))
            .collect();
        all.push(Line::from(""));
        all.extend(visible);
        frame.render_widget(Paragraph::new(all).wrap(Wrap { trim: false }), inner);
        let hint = if self.confirm {
            "flash confirm: y runs · n/Esc cancels"
        } else if self.busy {
            "flash running · c cancels · j/k scroll"
        } else {
            "t target · l layout · p/P port · b baud · d dry-run · o reopen · r refresh · enter/s flash · M modes · Esc back"
        };
        frame.render_widget(
            Paragraph::new(Span::styled(
                format!(" {}{}", self.status, if self.busy { String::new() } else { format!("  {hint}") }),
                Style::default().fg(Color::White).bg(Color::DarkGray),
            )),
            chunks[1],
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::Key;

    fn manifest() -> keel_wire::FirmwareManifestSnap {
        keel_wire::FirmwareManifestSnap {
            available: true,
            error: None,
            target: "esp".into(),
            profile: "esp8266".into(),
            tool: "esptool".into(),
            layout: "app".into(),
            available_targets: vec!["esp".into(), "other".into()],
            available_layouts: vec!["app".into(), "full".into()],
            flash_limit: 0x400000,
            protected_ranges: vec![],
            params: vec![],
            images: vec![keel_wire::FirmwareImageInfo {
                id: "app".into(),
                name: "app.bin".into(),
                offset: 0x1000,
                size: 10,
                sha256: "abcdef0123456789".into(),
                modified: None,
            }],
        }
    }

    #[test]
    fn flash_view_toggles_and_confirmation_gating() {
        let mut view = FlashView::default();
        view.manifest = Some(manifest());
        view.ports = vec![PathBuf::from("/dev/ttyUSB0"), PathBuf::from("/dev/ttyUSB1")];
        assert_eq!(view.on_key(Key::Char('d')), FlashAction::None);
        assert!(view.dry_run);
        view.on_key(Key::Char('d'));
        assert!(!view.dry_run);
        view.on_key(Key::Char('o'));
        assert!(!view.reopen_monitor);
        view.on_key(Key::Char('b'));
        assert_eq!(view.baud, 921600);
        view.on_key(Key::Char('p'));
        assert_eq!(view.effective_port().as_deref(), Some("/dev/ttyUSB1"));
        // Non-dry run asks for confirmation first.
        assert_eq!(view.on_key(Key::Enter), FlashAction::None);
        assert!(view.confirm);
        assert_eq!(view.on_key(Key::Char('n')), FlashAction::None);
        assert!(!view.confirm);
        assert_eq!(view.on_key(Key::Enter), FlashAction::None);
        assert_eq!(view.on_key(Key::Char('y')), FlashAction::StartRun);
        // Dry-run skips confirmation.
        view.dry_run = true;
        assert_eq!(view.on_key(Key::Char('s')), FlashAction::StartRun);
        assert_eq!(view.on_key(Key::Char('m')), FlashAction::None);
        assert_eq!(view.on_key(Key::Esc), FlashAction::Back);
        assert_eq!(view.on_key(Key::Char('t')), FlashAction::None);
        // custom port editing
        view.on_key(Key::Char('P'));
        assert!(view.editing_port.is_some());
        view.on_key(Key::Char('x'));
        view.on_key(Key::Enter);
        assert_eq!(view.effective_port().as_deref(), Some("/dev/ttyUSB1x"));
    }
}
