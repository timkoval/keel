//! A small markdown subset for the terminal card.
//! Headings, lists, quotes, fences, emphasis, code, and links. Anything else
//! stays literal text. The board page still renders its own HTML.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

pub(crate) fn render(text: &str) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    let mut fence = false;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            if fence {
                fence = false;
            } else {
                fence = true;
                let lang = trimmed.trim_start_matches('`').trim();
                if !lang.is_empty() {
                    out.push(Line::from(Span::styled(lang.to_string(), dim())));
                }
            }
            continue;
        }
        if fence {
            out.push(Line::from(Span::styled(format!("  {line}"), code())));
            continue;
        }
        if line.trim().is_empty() {
            out.push(Line::from(""));
            continue;
        }
        if is_rule(line) {
            out.push(Line::from(Span::styled("———", dim())));
            continue;
        }
        if let Some((level, body)) = heading(line) {
            out.push(Line::from(Span::styled(body.to_string(), heading_style(level))));
            continue;
        }
        if let Some((indent, body)) = list_item(line) {
            let mut spans = vec![Span::raw(format!("{:indent$}• ", "", indent = indent))];
            spans.extend(inline(body, Style::default()));
            out.push(Line::from(spans));
            continue;
        }
        if let Some(body) = quote(line) {
            let mut spans = vec![Span::styled("│ ", dim())];
            spans.extend(inline(body, dim().add_modifier(Modifier::ITALIC)));
            out.push(Line::from(spans));
            continue;
        }
        out.push(Line::from(inline(line, Style::default())));
    }
    if fence {
        // An unclosed fence still shows the lines already pushed.
    }
    out
}

pub(crate) fn wrap_line(line: Line<'static>, width: usize) -> Vec<Line<'static>> {
    if width == 0 {
        return vec![line];
    }
    let mut rows: Vec<Vec<Span<'static>>> = vec![Vec::new()];
    let mut col = 0usize;
    let mut first_row = true;
    for span in line.spans {
        let style = span.style;
        let mut word = String::new();
        let flush_word = |word: &mut String,
                          rows: &mut Vec<Vec<Span<'static>>>,
                          col: &mut usize,
                          first_row: &mut bool,
                          style: Style| {
            if word.is_empty() {
                return;
            }
            let len = word.chars().count();
            if *col > 0 && *col + len > width {
                rows.push(Vec::new());
                *col = 0;
                *first_row = false;
            }
            if len > width && *col > 0 {
                rows.push(Vec::new());
                *col = 0;
                *first_row = false;
            }
            let mut rest = std::mem::take(word);
            while rest.chars().count() > width {
                let take = width.saturating_sub(*col).max(1);
                let (head, tail) = split_at_chars(&rest, take);
                rows.last_mut().unwrap().push(Span::styled(head, style));
                rows.push(Vec::new());
                *col = 0;
                *first_row = false;
                rest = tail;
            }
            *col += rest.chars().count();
            rows.last_mut().unwrap().push(Span::styled(rest, style));
        };
        for ch in span.content.chars() {
            if ch == '\n' {
                flush_word(&mut word, &mut rows, &mut col, &mut first_row, style);
                rows.push(Vec::new());
                col = 0;
                first_row = false;
                continue;
            }
            if ch == ' ' {
                flush_word(&mut word, &mut rows, &mut col, &mut first_row, style);
                if col == 0 && !first_row {
                    continue;
                }
                if col + 1 > width && col > 0 {
                    rows.push(Vec::new());
                    col = 0;
                    first_row = false;
                    continue;
                }
                rows.last_mut().unwrap().push(Span::styled(" ", style));
                col += 1;
                continue;
            }
            word.push(ch);
        }
        flush_word(&mut word, &mut rows, &mut col, &mut first_row, style);
    }
    if rows.len() == 1 && rows[0].is_empty() {
        return vec![Line::from("")];
    }
    rows.into_iter()
        .map(|spans| {
            if spans.is_empty() {
                Line::from("")
            } else {
                Line::from(spans)
            }
        })
        .collect()
}

fn split_at_chars(text: &str, n: usize) -> (String, String) {
    let mut head = String::new();
    let mut count = 0;
    for ch in text.chars() {
        if count >= n {
            break;
        }
        head.push(ch);
        count += 1;
    }
    let tail = text.chars().skip(count).collect();
    (head, tail)
}

pub(crate) fn dim() -> Style {
    Style::default().fg(Color::DarkGray)
}

fn code() -> Style {
    Style::default().fg(Color::Cyan)
}

fn heading_style(level: usize) -> Style {
    if level <= 1 {
        Style::default().add_modifier(Modifier::BOLD)
    } else {
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    }
}

fn is_rule(line: &str) -> bool {
    let text = line.trim();
    let chars: Vec<char> = text.chars().filter(|ch| *ch != ' ').collect();
    chars.len() >= 3 && chars.iter().all(|ch| *ch == chars[0] && matches!(ch, '-' | '*' | '_'))
}

fn heading(line: &str) -> Option<(usize, &str)> {
    let hashes = line.chars().take_while(|ch| *ch == '#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let rest = line[hashes..].strip_prefix(' ')?;
    let body = rest.trim();
    if body.is_empty() {
        None
    } else {
        Some((hashes, body))
    }
}

fn list_item(line: &str) -> Option<(usize, &str)> {
    let indent = line.chars().take_while(|ch| *ch == ' ').count();
    if indent > 8 {
        return None;
    }
    let rest = &line[indent..];
    let body = rest
        .strip_prefix("- ")
        .or_else(|| rest.strip_prefix("* "))
        .or_else(|| rest.strip_prefix("+ "))
        .or_else(|| ordered_item(rest))?;
    Some((indent, body))
}

fn ordered_item(rest: &str) -> Option<&str> {
    let digits = rest.chars().take_while(|ch| ch.is_ascii_digit()).count();
    if digits == 0 || digits > 3 {
        return None;
    }
    rest[digits..].strip_prefix(". ")
}

fn quote(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    let body = trimmed.strip_prefix('>')?;
    Some(body.strip_prefix(' ').unwrap_or(body))
}

fn inline(text: &str, base: Style) -> Vec<Span<'static>> {
    let chars: Vec<char> = text.chars().collect();
    let mut spans = Vec::new();
    let mut buf = String::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '`' {
            if let Some((inner, next)) = take_wrapped(&chars[i..], '`', 1) {
                flush(&mut buf, &mut spans, base);
                spans.push(Span::styled(inner, code()));
                i += next;
                continue;
            }
        }
        if chars[i] == '[' {
            if let Some((label, url, next)) = take_link(&chars[i..]) {
                flush(&mut buf, &mut spans, base);
                spans.push(Span::styled(
                    label,
                    base.fg(Color::Blue).add_modifier(Modifier::UNDERLINED),
                ));
                if !url.is_empty() {
                    let shown = clip_chars(&url, 48);
                    spans.push(Span::styled(format!(" {shown}"), dim()));
                }
                i += next;
                continue;
            }
        }
        if let Some((marker, count)) = emphasis_opener(&chars, i) {
            if let Some((inner, next)) = take_wrapped(&chars[i..], marker, count) {
                flush(&mut buf, &mut spans, base);
                let style = if count == 2 {
                    base.add_modifier(Modifier::BOLD)
                } else {
                    base.add_modifier(Modifier::ITALIC)
                };
                spans.extend(inline(&inner, style));
                i += next;
                continue;
            }
        }
        buf.push(chars[i]);
        i += 1;
    }
    flush(&mut buf, &mut spans, base);
    if spans.is_empty() {
        spans.push(Span::styled(String::new(), base));
    }
    spans
}

fn emphasis_opener(chars: &[char], i: usize) -> Option<(char, usize)> {
    let marker = chars[i];
    if marker != '*' && marker != '_' {
        return None;
    }
    if marker == '_' && i > 0 && !chars[i - 1].is_whitespace() {
        return None;
    }
    let count = if chars.get(i + 1) == Some(&marker) { 2 } else { 1 };
    if count == 1 && chars.get(i + 1) == Some(&marker) {
        return None;
    }
    Some((marker, count))
}

fn take_wrapped(chars: &[char], marker: char, count: usize) -> Option<(String, usize)> {
    if chars.len() < count || chars[..count].iter().any(|ch| *ch != marker) {
        return None;
    }
    let rest = &chars[count..];
    let mut i = 0;
    while i + count <= rest.len() {
        if rest[i..i + count].iter().all(|ch| *ch == marker) {
            if i == 0 {
                return None;
            }
            if count == 1 && rest.get(i + 1) == Some(&marker) {
                i += 1;
                continue;
            }
            let inner: String = rest[..i].iter().collect();
            return Some((inner, count + i + count));
        }
        i += 1;
    }
    None
}

fn take_link(chars: &[char]) -> Option<(String, String, usize)> {
    if chars.first() != Some(&'[') {
        return None;
    }
    let close = chars.iter().position(|ch| *ch == ']')?;
    if close == 1 || chars.get(close + 1) != Some(&'(') {
        return None;
    }
    let end = chars[close + 2..].iter().position(|ch| *ch == ')')?;
    let label: String = chars[1..close].iter().collect();
    let url: String = chars[close + 2..close + 2 + end].iter().collect();
    if label.is_empty() || url.is_empty() {
        return None;
    }
    Some((label, url, close + 2 + end + 1))
}

fn flush(buf: &mut String, spans: &mut Vec<Span<'static>>, style: Style) {
    if !buf.is_empty() {
        spans.push(Span::styled(std::mem::take(buf), style));
    }
}

fn clip_chars(text: &str, cap: usize) -> String {
    if text.chars().count() <= cap {
        return text.to_string();
    }
    let mut shown: String = text.chars().take(cap.saturating_sub(1)).collect();
    shown.push('…');
    shown
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_of(line: &Line<'_>) -> String {
        line.spans.iter().map(|span| span.content.as_ref()).collect()
    }

    #[test]
    fn headings_lists_quotes_and_fences_keep_their_shape() {
        let lines = render("# Title\n\n- one\n\n> note\n\n```rust\nlet x = 1;\n```\n");
        assert_eq!(text_of(&lines[0]), "Title");
        assert!(lines[0].spans[0].style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(text_of(&lines[2]), "• one");
        assert!(text_of(&lines[4]).starts_with('│'));
        assert_eq!(text_of(&lines[6]), "rust");
        assert_eq!(text_of(&lines[7]), "  let x = 1;");
        assert!(lines[7].spans[0].style.fg == Some(Color::Cyan));
    }

    #[test]
    fn emphasis_code_and_links_are_spans() {
        let lines = render("see `code` and **bold** and [board](https://example.test/a)");
        let line = &lines[0];
        assert!(line.spans.iter().any(|span| span.content == "code" && span.style.fg == Some(Color::Cyan)));
        assert!(line
            .spans
            .iter()
            .any(|span| span.content == "bold" && span.style.add_modifier.contains(Modifier::BOLD)));
        assert!(line.spans.iter().any(|span| span.content == "board"));
        assert!(line
            .spans
            .iter()
            .any(|span| span.content.contains("example.test") && span.style.fg == Some(Color::DarkGray)));
        let ident = render("leave snake_case alone");
        assert_eq!(text_of(&ident[0]), "leave snake_case alone");
    }

    #[test]
    fn a_fence_does_not_render_the_code_as_markdown() {
        let lines = render("```\n# not a heading\n- not a list\n```");
        assert_eq!(text_of(&lines[0]), "  # not a heading");
        assert_eq!(text_of(&lines[1]), "  - not a list");
    }

    #[test]
    fn wrap_breaks_on_spaces_and_keeps_style() {
        let line = Line::from(Span::styled("one two three", Style::default().add_modifier(Modifier::BOLD)));
        let rows = wrap_line(line, 7);
        assert_eq!(rows.len(), 2);
        assert_eq!(text_of(&rows[0]), "one two");
        assert_eq!(text_of(&rows[1]), "three");
        assert!(rows[1].spans[0].style.add_modifier.contains(Modifier::BOLD));
    }
}
