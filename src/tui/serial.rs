//! Interactive serial/UART monitor view.

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph, Wrap};
use ratatui::Frame;

use crate::config::Config;
use crate::serial::{
    discover_ports, LineEnding, SerialBuffer, SerialSession, ViewMode,
};

use super::{clip, Key, TuiOptions};

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SerialAction {
    None,
    Back,
}

pub(crate) struct SerialView {
    config: Option<Config>,
    options: TuiOptions,
    ports: Vec<PathBuf>,
    port_index: usize,
    custom_port: Option<String>,
    baud: u32,
    session: Option<SerialSession>,
    buffer: SerialBuffer,
    mode: ViewMode,
    timestamps: bool,
    autoscroll: bool,
    paused: bool,
    line_tx: bool,
    eol: LineEnding,
    dtr: bool,
    rts: bool,
    search: String,
    search_edit: Option<String>,
    input_edit: Option<String>,
    log_path: PathBuf,
    scroll: u16,
    status: String,
    was_open: bool,
}

impl Default for SerialView {
    fn default() -> Self {
        Self {
            config: None,
            options: TuiOptions::default(),
            ports: Vec::new(),
            port_index: 0,
            custom_port: None,
            baud: 115200,
            session: None,
            buffer: SerialBuffer::new(crate::serial::max_buf_default()),
            mode: ViewMode::Text,
            timestamps: false,
            autoscroll: true,
            paused: false,
            line_tx: true,
            eol: LineEnding::Lf,
            dtr: true,
            rts: true,
            search: String::new(),
            search_edit: None,
            input_edit: None,
            log_path: PathBuf::from("/tmp/keel-serial.log"),
            scroll: 0,
            status: "press o to connect".into(),
            was_open: false,
        }
    }
}

impl SerialView {
    pub(crate) fn ensure(&mut self, config: &Config, options: &TuiOptions) {
        if self.config.is_none() {
            self.config = Some(config.clone());
            self.options = options.clone();
            self.baud = config
                .client
                .monitor_baud
                .or(config.client.baud)
                .unwrap_or(115200);
            self.ports = discover_ports().into_iter().map(|p| p.path).collect();
            self.custom_port = config.client.serial_port.clone();
            self.log_path = config.data_dir.join("serial.log");
            if self.effective_port().is_some() {
                self.connect();
            }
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

    pub(crate) fn connect(&mut self) {
        if self.session.is_some() {
            return;
        }
        let Some(port) = self.effective_port() else {
            self.status = "no serial port detected; use p or edit with [client] serial_port".into();
            return;
        };
        match SerialSession::open(std::path::Path::new(&port), self.baud) {
            Ok(session) => {
                self.session = Some(session);
                self.was_open = true;
                self.status = format!("connected {port} @ {}", self.baud);
            }
            Err(err) => {
                self.status = err.to_string();
            }
        }
    }

    pub(crate) fn close(&mut self) {
        if self.session.take().is_some() {
            self.status = "disconnected".into();
        }
    }

    pub(crate) fn reopen_after_flash(&mut self) {
        if self.was_open && self.session.is_none() {
            self.connect();
        }
    }

    pub(crate) fn can_open_modes(&self) -> bool {
        self.line_tx && self.search_edit.is_none() && self.input_edit.is_none()
    }

    pub(crate) fn on_key(&mut self, key: Key) -> SerialAction {
        if let Some(mut buf) = self.search_edit.take() {
            match key {
                Key::Esc => self.search_edit = None,
                Key::Enter => {
                    self.search = buf;
                    self.status = format!("filter {:?}", self.search);
                }
                Key::Backspace => {
                    buf.pop();
                    self.search_edit = Some(buf);
                }
                Key::Char(ch) if !ch.is_control() => {
                    buf.push(ch);
                    self.search_edit = Some(buf);
                }
                _ => self.search_edit = Some(buf),
            }
            return SerialAction::None;
        }
        if let Some(mut buf) = self.input_edit.take() {
            match key {
                Key::Esc => self.input_edit = None,
                Key::Enter => {
                    let sent = if let Some(session) = self.session.as_mut() {
                        session
                            .send_line(&buf, self.eol)
                            .map_err(|err| err.to_string())
                    } else {
                        Err("no serial port connected".into())
                    };
                    match sent {
                        Ok(()) => {
                            self.status = format!("sent {} bytes", buf.len() + self.eol.bytes().len());
                            self.input_edit = Some(String::new());
                        }
                        Err(err) => {
                            self.status = err;
                            self.input_edit = Some(buf);
                        }
                    }
                }
                Key::Backspace => {
                    buf.pop();
                    self.input_edit = Some(buf);
                }
                Key::Char(ch) if !ch.is_control() => {
                    buf.push(ch);
                    self.input_edit = Some(buf);
                }
                _ => self.input_edit = Some(buf),
            }
            return SerialAction::None;
        }
        if !self.line_tx {
            return self.on_raw_key(key);
        }
        match key {
            Key::Esc => SerialAction::Back,
            Key::Char('o') => {
                if self.session.is_some() {
                    self.close();
                } else {
                    self.connect();
                }
                SerialAction::None
            }
            Key::Char('p') => {
                if !self.ports.is_empty() {
                    self.close();
                    self.custom_port = None;
                    self.port_index = (self.port_index + 1) % self.ports.len();
                    self.status = format!("port {}", self.ports[self.port_index].display());
                } else {
                    self.status = "no serial ports detected".into();
                }
                SerialAction::None
            }
            Key::Char('b') => {
                self.baud = match self.baud {
                    9600 => 57600,
                    57600 => 115200,
                    115200 => 460800,
                    460800 => 921600,
                    _ => 9600,
                };
                self.close();
                self.status = format!("baud {} (reconnect with o)", self.baud);
                SerialAction::None
            }
            Key::Char('v') => {
                self.mode = self.mode.next();
                SerialAction::None
            }
            Key::Char('t') => {
                self.timestamps = !self.timestamps;
                SerialAction::None
            }
            Key::Char('a') => {
                self.autoscroll = !self.autoscroll;
                SerialAction::None
            }
            Key::Char(' ') => {
                self.paused = !self.paused;
                self.status = if self.paused { "paused".into() } else { "running".into() };
                SerialAction::None
            }
            Key::Char('x') => {
                self.buffer.clear();
                self.scroll = 0;
                SerialAction::None
            }
            Key::Char('w') => {
                let rendered = self.render_output();
                let path = self.timestamped_log_path();
                if let Some(parent) = path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                match std::fs::write(&path, rendered) {
                    Ok(()) => self.status = format!("saved {}", path.display()),
                    Err(err) => self.status = format!("save failed: {err}"),
                }
                SerialAction::None
            }
            Key::Char('/') => {
                self.search_edit = Some(self.search.clone());
                SerialAction::None
            }
            Key::Char('i') => {
                self.input_edit = Some(String::new());
                SerialAction::None
            }
            Key::Char('s') => {
                self.line_tx = false;
                self.status = "send mode RAW; Esc returns to LINE".into();
                SerialAction::None
            }
            Key::Char('e') => {
                self.eol = self.eol.next();
                self.status = format!("eol {}", self.eol.label());
                SerialAction::None
            }
            Key::Char('D') => {
                self.dtr = !self.dtr;
                let result = self
                    .session
                    .as_ref()
                    .map(|s| s.set_dtr(self.dtr))
                    .unwrap_or_else(|| Err(crate::db::Error::Invalid("no serial port connected".into())));
                self.status = match result {
                    Ok(()) => format!("DTR {}", if self.dtr { "on" } else { "off" }),
                    Err(err) => err.to_string(),
                };
                SerialAction::None
            }
            Key::Char('R') => {
                self.rts = !self.rts;
                let result = self
                    .session
                    .as_ref()
                    .map(|s| s.set_rts(self.rts))
                    .unwrap_or_else(|| Err(crate::db::Error::Invalid("no serial port connected".into())));
                self.status = match result {
                    Ok(()) => format!("RTS {}", if self.rts { "on" } else { "off" }),
                    Err(err) => err.to_string(),
                };
                SerialAction::None
            }
            Key::Char('!') => {
                let result = self
                    .session
                    .as_ref()
                    .map(|s| s.pulse_reset())
                    .unwrap_or_else(|| Err(crate::db::Error::Invalid("no serial port connected".into())));
                self.status = match result {
                    Ok(()) => "reset pulse".into(),
                    Err(err) => err.to_string(),
                };
                SerialAction::None
            }
            Key::Char('j') | Key::Down => {
                self.autoscroll = false;
                self.scroll = self.scroll.saturating_add(1);
                SerialAction::None
            }
            Key::Char('k') | Key::Up => {
                self.autoscroll = false;
                self.scroll = self.scroll.saturating_sub(1);
                SerialAction::None
            }
            Key::PageDown | Key::HalfDown => {
                self.autoscroll = false;
                self.scroll = self.scroll.saturating_add(10);
                SerialAction::None
            }
            Key::PageUp | Key::HalfUp => {
                self.autoscroll = false;
                self.scroll = self.scroll.saturating_sub(10);
                SerialAction::None
            }
            _ => SerialAction::None,
        }
    }

    fn timestamped_log_path(&self) -> PathBuf {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs() as libc::time_t)
            .unwrap_or(0);
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        unsafe {
            libc::localtime_r(&secs, &mut tm);
        }
        let name = format!(
            "serial-{:04}{:02}{:02}-{:02}{:02}{:02}.log",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        );
        self.log_path.with_file_name(name)
    }

    fn on_raw_key(&mut self, key: Key) -> SerialAction {
        match key {
            Key::Esc => {
                self.line_tx = true;
                self.status = "send mode LINE".into();
            }
            Key::Char(ch) => {
                let mut bytes = [0u8; 4];
                let encoded = ch.encode_utf8(&mut bytes);
                self.send_raw_bytes(encoded.as_bytes());
            }
            Key::Enter => {
                self.send_raw_bytes(self.eol.bytes());
            }
            Key::Backspace => {
                self.send_raw_bytes(&[0x7f]);
            }
            Key::Tab => {
                self.send_raw_bytes(b"\t");
            }
            _ => {}
        }
        SerialAction::None
    }

    fn send_raw_bytes(&mut self, bytes: &[u8]) {
        let result = if let Some(session) = self.session.as_mut() {
            session.write_raw(bytes).map_err(|err| err.to_string())
        } else {
            Err("no serial port connected".into())
        };
        self.status = match result {
            Ok(()) => format!("sent {} raw bytes", bytes.len()),
            Err(err) => err,
        };
    }

    pub(crate) fn poll(&mut self) {
        if let Some(session) = self.session.as_ref() {
            if self.paused {
                let _ = session.drain();
            } else {
                let data = session.drain();
                if !data.is_empty() {
                    self.buffer.push(&data);
                    if self.autoscroll {
                        self.scroll = u16::MAX;
                    }
                }
            }
        }
    }

    fn render_output(&self) -> String {
        self.buffer
            .filtered_with(&self.search, self.mode, self.timestamps)
    }

    pub(crate) fn draw(&mut self, frame: &mut Frame, area: Rect) {
        let chunks = Layout::vertical([Constraint::Min(4), Constraint::Length(1)]).split(area);
        let block = Block::default()
            .title(Span::styled(
                format!(
                    " SERIAL{} ",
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
        let header = vec![
            Line::from(format!(
                "port: {}  baud: {}  {}",
                self.effective_port().unwrap_or_else(|| "none".into()),
                self.baud,
                if self.session.is_some() { "connected" } else { "disconnected" }
            )),
            Line::from(format!(
                "[{}] {} {} {} {}",
                self.mode.label(),
                if self.timestamps { "TS" } else { "ts-off" },
                if self.autoscroll { "AUTO" } else { "MANUAL" },
                if self.paused { "PAUSED" } else { "LIVE" },
                if self.line_tx { "LINE" } else { "RAW-TX" }
            )),
            Line::from(format!(
                "tx: {}  DTR:{} RTS:{}  filter: {:?}",
                self.eol.label(),
                if self.dtr { "on" } else { "off" },
                if self.rts { "on" } else { "off" },
                self.search
            )),
        ];
        let render = self.render_output();
        let all_lines: Vec<Line> = render
            .lines()
            .map(|line| Line::from(clip(line, inner.width as usize)))
            .collect();
        let max_scroll = all_lines
            .len()
            .saturating_sub(inner.height.saturating_sub(header.len() as u16 + 2) as usize) as u16;
        if self.autoscroll {
            self.scroll = max_scroll;
        } else {
            self.scroll = self.scroll.min(max_scroll);
        }
        let mut lines: Vec<Line> = header;
        lines.push(Line::from(""));
        lines.extend(all_lines.into_iter().skip(self.scroll as usize));
        if let Some(search) = &self.search_edit {
            lines.push(Line::from(format!("filter> {search}")));
        }
        if let Some(input) = &self.input_edit {
            lines.push(Line::from(format!("tx> {input}")));
        }
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
        let hint = if self.search_edit.is_some() {
            "filter: enter keeps · esc clears"
        } else if self.input_edit.is_some() {
            "send: enter sends · esc cancels"
        } else if !self.line_tx {
            "raw send: type to transmit · Enter sends EOL · Esc returns to LINE"
        } else {
            "v mode · t ts · a auto · space pause · x clear · w save · / filter · i send · s raw · e eol · o connect · p port · b baud · D DTR · R RTS · ! reset · M modes · Esc back"
        };
        frame.render_widget(
            Paragraph::new(Span::styled(
                format!(" {}  {hint}", self.status),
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

    #[test]
    fn serial_view_toggles_filter_send_and_actions() {
        let mut view = SerialView::default();
        view.on_key(Key::Char('v'));
        assert_eq!(view.mode, ViewMode::Raw);
        view.on_key(Key::Char('t'));
        assert!(view.timestamps);
        view.on_key(Key::Char('a'));
        assert!(!view.autoscroll);
        view.on_key(Key::Char(' '));
        assert!(view.paused);
        view.on_key(Key::Char('e'));
        assert_eq!(view.eol, LineEnding::Cr);
        view.on_key(Key::Char('D'));
        assert!(view.status.contains("no serial port connected"), "{}", view.status);
        view.on_key(Key::Char('R'));
        assert!(view.status.contains("no serial port connected"));
        view.on_key(Key::Char('!'));
        assert!(view.status.contains("no serial port connected"));
        view.on_key(Key::Char('/'));
        for ch in "boot".chars() {
            view.on_key(Key::Char(ch));
        }
        view.on_key(Key::Enter);
        assert_eq!(view.search, "boot");
        view.on_key(Key::Char('i'));
        for ch in "hi".chars() {
            view.on_key(Key::Char(ch));
        }
        view.on_key(Key::Enter);
        assert!(view.status.contains("no serial port connected"), "{}", view.status);
        assert_eq!(view.on_key(Key::Esc), SerialAction::None);
        view.on_key(Key::Char('s'));
        assert!(!view.line_tx);
        view.on_key(Key::Char('x'));
        assert!(view.status.contains("no serial port connected"), "{}", view.status);
        assert_eq!(view.on_key(Key::Esc), SerialAction::None);
        assert!(view.line_tx);
        let saved = view.timestamped_log_path();
        let name = saved.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with("serial-") && name.ends_with(".log"), "{name}");
        assert_eq!(view.on_key(Key::Char('m')), SerialAction::None);
        assert_eq!(view.on_key(Key::Esc), SerialAction::Back);
        view.buffer.push(b"boot ok\nwifi failed\n");
        assert!(view.render_output().contains("boot ok"));
    }
}
