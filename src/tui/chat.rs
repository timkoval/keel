//! Read-only orchestrator chat view.

mod worker;

use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap};
use ratatui::Frame;

use super::Key;
use worker::{ChatCmd, ChatEvent, ChatWorker};

use crate::db::Result;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChatMode {
    Normal,
    Help,
}

pub(crate) struct ChatState {
    worker: ChatWorker,
    mode: ChatMode,
    input: String,
    typing: bool,
    transcript: Vec<Line<'static>>,
    streaming: String,
    status: String,
    help_scroll: u16,
    scroll: u16,
}

impl ChatState {
    pub(crate) fn new(config: &crate::config::Config) -> Result<Self> {
        let worker = ChatWorker::spawn(config)?;
        Ok(Self {
            worker,
            mode: ChatMode::Normal,
            input: String::new(),
            typing: false,
            transcript: vec![Line::from(Span::styled(
                "Read-only orchestrator. Ask about cards, @k_<id> references, or what is waiting.",
                Style::default().fg(Color::DarkGray),
            ))],
            streaming: String::new(),
            status: "ready".into(),
            help_scroll: 0,
            scroll: 0,
        })
    }

    pub(crate) fn poll(&mut self) {
        for event in self.worker.poll() {
            self.apply_event(event);
        }
    }

    fn flush_stream(&mut self) {
        if self.streaming.is_empty() {
            return;
        }
        for line in self.streaming.lines() {
            self.transcript.push(Line::from(Span::raw(line.to_string())));
        }
        self.streaming.clear();
    }

    fn apply_event(&mut self, event: ChatEvent) {
        match event {
            ChatEvent::Started { session_id } => {
                self.status = format!("session {}", short_id(&session_id));
            }
            ChatEvent::Delta(text) => self.streaming.push_str(&text),
            ChatEvent::ToolUse(name) => {
                self.flush_stream();
                self.transcript.push(Line::from(Span::styled(
                    format!("· {name}"),
                    Style::default().fg(Color::DarkGray),
                )));
            }
            ChatEvent::TurnDone => {
                self.flush_stream();
                self.transcript.push(Line::from(""));
                self.status = "ready".into();
            }
            ChatEvent::Error(text) => {
                self.flush_stream();
                self.transcript.push(Line::from(Span::styled(
                    format!("error: {text}"),
                    Style::default().fg(Color::Red),
                )));
            }
        }
    }

    pub(crate) fn on_key(&mut self, key: Key) -> bool {
        if self.mode == ChatMode::Help {
            match key {
                Key::Esc | Key::Char('q' | '?') => self.mode = ChatMode::Normal,
                Key::Down | Key::Char('j') => {
                    self.help_scroll = self.help_scroll.saturating_add(1)
                }
                Key::Up | Key::Char('k') => {
                    self.help_scroll = self.help_scroll.saturating_sub(1)
                }
                _ => {}
            }
            return false;
        }
        if self.typing {
            match key {
                Key::Esc => {
                    self.typing = false;
                    self.status = "ready".into();
                }
                Key::Submit => self.submit_input(),
                Key::Backspace => {
                    self.input.pop();
                }
                Key::Char(ch) => {
                    if !ch.is_control() {
                        self.input.push(ch);
                    }
                }
                _ => {}
            }
            return false;
        }
        match key {
            Key::Quit | Key::Char('q') => return true,
            Key::Char('?') => {
                self.help_scroll = 0;
                self.mode = ChatMode::Help;
            }
            Key::Char('i') => {
                self.typing = true;
                self.status = "i type  ctrl-s send  esc cancel".into();
            }
            Key::Up | Key::Char('k') => self.scroll = self.scroll.saturating_sub(3),
            Key::Down | Key::Char('j') => self.scroll = self.scroll.saturating_add(3),
            Key::PageUp | Key::HalfUp => self.scroll = self.scroll.saturating_sub(12),
            Key::PageDown | Key::HalfDown => self.scroll = self.scroll.saturating_add(12),
            _ => {}
        }
        false
    }

    fn submit_input(&mut self) {
        let text = self.input.trim().to_string();
        self.typing = false;
        if text.is_empty() {
            self.status = "ready".into();
            return;
        }
        self.flush_stream();
        self.transcript.push(Line::from(Span::styled(
            format!("you> {text}"),
            Style::default().fg(Color::Cyan),
        )));
        self.input.clear();
        self.status = "thinking".into();
        self.worker.send(ChatCmd::Turn(text));
    }

    pub(crate) fn draw(&mut self, frame: &mut Frame, area: Rect) {
        let split = Layout::vertical([
            Constraint::Min(4),
            Constraint::Length(3),
            Constraint::Length(1),
        ])
        .split(area);
        let block = Block::default()
            .title(Span::styled(
                " chat · read-only orchestrator ",
                Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
            ))
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(Color::DarkGray));
        let inner = block.inner(split[0]);
        frame.render_widget(block, split[0]);
        let mut lines = self.transcript.clone();
        if !self.streaming.is_empty() {
            for line in self.streaming.lines() {
                lines.push(Line::from(Span::raw(line.to_string())));
            }
        }
        let max = lines.len().saturating_sub(inner.height as usize) as u16;
        if self.scroll >= max {
            self.scroll = max;
        }
        frame.render_widget(Paragraph::new(lines).scroll((self.scroll, 0)), inner);

        let input_block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(if self.typing {
                Color::Cyan
            } else {
                Color::DarkGray
            }));
        let inner_input = input_block.inner(split[1]);
        frame.render_widget(input_block, split[1]);
        let prompt = if self.typing {
            format!("> {}", self.input)
        } else {
            "i to type a prompt".to_string()
        };
        frame.render_widget(
            Paragraph::new(Span::styled(
                prompt,
                Style::default().fg(if self.typing {
                    Color::White
                } else {
                    Color::DarkGray
                }),
            )),
            inner_input,
        );

        let bar = Style::default().bg(Color::DarkGray).fg(Color::White);
        let hint = Style::default().bg(Color::DarkGray).fg(Color::Gray);
        let spans = vec![
            Span::styled(
                " CHAT ",
                Style::default().fg(Color::Cyan).add_modifier(Modifier::REVERSED),
            ),
            Span::styled(format!(" {}", self.status), bar),
            Span::styled("  i type  ctrl-s send  j/k scroll  V board  ? help  q quit", hint),
        ];
        frame.render_widget(Paragraph::new(Line::from(spans)), split[2]);

        if self.mode == ChatMode::Help {
            self.draw_help(frame, area);
        }
    }

    fn draw_help(&self, frame: &mut Frame, area: Rect) {
        let lines = vec![
            Line::from("chat (read-only)"),
            Line::from("  i       type a prompt"),
            Line::from("  ctrl-s  send"),
            Line::from("  esc     cancel typing"),
            Line::from("  j k     scroll"),
            Line::from("  V       back to board"),
            Line::from("  ?       this help"),
            Line::from("  q       quit"),
            Line::from(""),
            Line::from("@k_<id> mentions a card. Tools: keel_board, keel_card, keel_find, keel_review."),
        ];
        let width = area.width.min(68);
        let height = (lines.len() as u16 + 2).min(area.height.saturating_sub(4).max(6));
        let x = area.x + area.width.saturating_sub(width) / 2;
        let y = area.y + area.height.saturating_sub(height) / 2;
        let popup = Rect { x, y, width, height };
        frame.render_widget(Clear, popup);
        let block = Block::default()
            .title(" chat keys ")
            .borders(Borders::ALL)
            .border_type(BorderType::Double)
            .border_style(Style::default().fg(Color::Cyan));
        frame.render_widget(
            Paragraph::new(lines)
                .block(block)
                .wrap(Wrap { trim: false })
                .scroll((self.help_scroll, 0)),
            popup,
        );
    }
}

impl Drop for ChatState {
    fn drop(&mut self) {
        self.worker.send(ChatCmd::Shutdown);
    }
}

fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn offscreen_worker() -> ChatWorker {
        let (commands, _cmd_rx) = mpsc::channel();
        let (_event_tx, events) = mpsc::channel();
        ChatWorker { commands, events }
    }

    fn state() -> ChatState {
        ChatState {
            worker: offscreen_worker(),
            mode: ChatMode::Normal,
            input: String::new(),
            typing: false,
            transcript: Vec::new(),
            streaming: String::new(),
            status: "ready".into(),
            help_scroll: 0,
            scroll: 0,
        }
    }

    #[test]
    fn typing_collects_a_prompt_and_ctrl_s_submits_it() {
        let mut app = state();
        assert!(!app.on_key(Key::Char('i')));
        assert!(app.typing);
        for ch in "hello".chars() {
            app.on_key(Key::Char(ch));
        }
        assert_eq!(app.input, "hello");
        app.on_key(Key::Submit);
        assert!(!app.typing);
        assert!(app.transcript.iter().any(|line| {
            line.spans
                .iter()
                .any(|span| span.content.contains("you> hello"))
        }));
    }

    #[test]
    fn streamed_text_flushes_on_turn_done_and_errors_are_visible() {
        let mut app = state();
        app.apply_event(ChatEvent::Started {
            session_id: "abcdef0123".into(),
        });
        assert_eq!(app.status, "session abcdef01");
        app.apply_event(ChatEvent::Delta("first ".into()));
        app.apply_event(ChatEvent::Delta("second".into()));
        assert_eq!(app.streaming, "first second");
        app.apply_event(ChatEvent::TurnDone);
        assert!(app.streaming.is_empty());
        assert!(app.transcript.iter().any(|line| {
            line.spans
                .iter()
                .any(|span| span.content.contains("first second"))
        }));
        app.apply_event(ChatEvent::Error("Not logged in".into()));
        assert!(app.transcript.iter().any(|line| {
            line.spans
                .iter()
                .any(|span| span.content.contains("error: Not logged in"))
        }));
    }

    #[test]
    fn help_and_v_switch_are_deterministic() {
        let mut app = state();
        app.on_key(Key::Char('?'));
        assert_eq!(app.mode, ChatMode::Help);
        app.on_key(Key::Esc);
        assert_eq!(app.mode, ChatMode::Normal);
        assert!(app.on_key(Key::Char('q')));
        assert!(app.on_key(Key::Quit));
    }
}
