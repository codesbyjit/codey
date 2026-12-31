use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use ratatui::Frame;
use unicode_width::UnicodeWidthChar;

use crate::tui::{App, Entry, PermissionPrompt};

pub fn draw(frame: &mut Frame, app: &App) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(3),
            Constraint::Length(3),
            Constraint::Length(1),
        ])
        .split(frame.area());

    draw_messages(frame, app, chunks[0]);
    draw_input(frame, app, chunks[1]);
    draw_status(frame, app, chunks[2]);

    if app.show_help {
        draw_help(frame);
    }

    if let Some(prompt) = &app.permission {
        draw_permission(frame, prompt);
    }
}

fn draw_messages(frame: &mut Frame, app: &App, area: Rect) {
    let mut lines: Vec<Line> = Vec::new();

    for entry in &app.entries {
        match entry {
            Entry::User(text) => {
                lines.push(Line::from(Span::styled(
                    "You",
                    Style::default()
                        .add_modifier(Modifier::BOLD)
                        .fg(Color::Green),
                )));
                for line in text.lines() {
                    lines.push(Line::from(format!("  {line}")));
                }
            }
            Entry::Assistant(text) => {
                lines.push(Line::from(Span::styled(
                    "Codey",
                    Style::default()
                        .add_modifier(Modifier::BOLD)
                        .fg(Color::Cyan),
                )));
                for line in text.lines() {
                    lines.push(Line::from(format!("  {line}")));
                }
            }
            Entry::Tool {
                name,
                summary,
                output,
                is_error,
            } => {
                let color = if *is_error { Color::Red } else { Color::Yellow };
                lines.push(Line::from(Span::styled(
                    format!("Tool ▸ {name}"),
                    Style::default().add_modifier(Modifier::BOLD).fg(color),
                )));
                if !summary.is_empty() {
                    for line in summary.lines() {
                        lines.push(Line::from(Span::styled(
                            format!("  ↳ {line}"),
                            Style::default().fg(Color::DarkGray),
                        )));
                    }
                }
                let out_lines: Vec<&str> = output.lines().collect();
                let cap = 80;
                let shown = if out_lines.len() > cap {
                    &out_lines[..cap]
                } else {
                    &out_lines[..]
                };
                for line in shown {
                    lines.push(Line::from(Span::styled(
                        format!("  {line}"),
                        Style::default().fg(if *is_error { Color::Red } else { Color::Gray }),
                    )));
                }
                if out_lines.len() > cap {
                    lines.push(Line::from(Span::styled(
                        format!(
                            "  … {} more lines (output truncated)",
                            out_lines.len() - cap
                        ),
                        Style::default().fg(Color::DarkGray),
                    )));
                }
            }
            Entry::System(text) => {
                for line in text.lines() {
                    lines.push(Line::from(Span::styled(
                        format!("· {line}"),
                        Style::default().fg(Color::DarkGray),
                    )));
                }
            }
            Entry::Error(text) => {
                lines.push(Line::from(Span::styled(
                    format!("Error: {text}"),
                    Style::default().fg(Color::Red),
                )));
            }
        }
        lines.push(Line::from(""));
    }

    let total = lines.len() as u16;
    let visible = area.height.saturating_sub(2);
    let max_scroll = total.saturating_sub(visible);
    let scroll = if app.auto_scroll {
        max_scroll
    } else {
        app.scroll.min(max_scroll)
    };

    let paragraph = Paragraph::new(lines)
        .block(
            Block::default()
                .title(format!(
                    " Codey │ Session {} ",
                    app.sessions.current_index() + 1
                ))
                .borders(Borders::ALL),
        )
        .wrap(Wrap { trim: false })
        .scroll((scroll, 0));

    frame.render_widget(paragraph, area);
}

fn draw_input(frame: &mut Frame, app: &App, area: Rect) {
    let prompt = if app.running {
        "▌ thinking… (Ctrl-C to cancel)"
    } else {
        "> "
    };
    let content = format!("{prompt}{}", app.input);
    let paragraph = Paragraph::new(content)
        .block(Block::default().title(" Prompt ").borders(Borders::ALL))
        .wrap(Wrap { trim: false });
    frame.render_widget(paragraph, area);

    let x = area.x + 1 + prompt.chars().count() as u16 + app.cursor as u16;
    let x = x.min(area.x + area.width.saturating_sub(2));
    frame.set_cursor_position((x, area.y + 1));
}

fn draw_status(frame: &mut Frame, app: &App, area: Rect) {
    let session = app.sessions.current();
    let tokens = session.context().estimated_tokens();
    let budget = session.context().budget();
    let percent = if budget == 0 {
        0.0
    } else {
        (tokens as f64 / budget as f64) * 100.0
    };

    let color = if percent >= 90.0 {
        Color::Red
    } else if percent >= 80.0 {
        Color::Yellow
    } else {
        Color::DarkGray
    };

    let left = format!(
        "Session {} │ {} │ {} msgs │ ~{} / {} tk ({:.1}%)",
        app.sessions.current_index() + 1,
        session.model(),
        session.context().len(),
        tokens,
        budget,
        percent
    );
    let right = format!("{} │ /help │ Ctrl-C", app.status);

    let line = Line::from(vec![
        Span::styled(left, Style::default().fg(color)),
        Span::raw("   "),
        Span::styled(right, Style::default().add_modifier(Modifier::DIM)),
    ]);
    frame.render_widget(Paragraph::new(line), area);
}

fn draw_help(frame: &mut Frame) {
    let area = centered_rect(60, 70, frame.area());
    frame.render_widget(Clear, area);
    let text = "\
CODEY COMMANDS

  /help            toggle this help
  /new             new session
  /sessions        list sessions
  /session <n>     switch session
  /prev /next      switch session
  /model           show model
  /model <name>    change model
  /context         context usage
  /clear           clear session
  /undo [force]    revert the last turn's file changes
  /diff            show the last turn's file changes
  /skills          discovered skills
  /agents          subagents
  /tools           available tools
  /mcp             MCP configuration
  /quit            exit

KEYS
  Enter       submit
  Shift+Enter newline (not in this build)
  Ctrl-C      cancel run / quit
  Ctrl-L      clear input
  PageUp/Dn   scroll
  y / a / n   permission: once / this session / deny

Press /help or Esc to close.";
    let p = Paragraph::new(text)
        .block(Block::default().title(" Codey Help ").borders(Borders::ALL))
        .wrap(Wrap { trim: false });
    frame.render_widget(p, area);
}

const PERMISSION_KEYS: [&str; 3] = ["y = allow once", "a = allow for this session", "n = deny"];

/// Draws the prompt with the answer keys pinned to the bottom. A description too
/// long for the screen scrolls above them.
fn draw_permission(frame: &mut Frame, prompt: &PermissionPrompt) {
    let screen = frame.area();
    let width = (screen.width / 5 * 4).max(60).min(screen.width);
    let inner_width = width.saturating_sub(2) as usize;

    let one_line = PERMISSION_KEYS.join("   ");
    let keys = if one_line.len() <= inner_width {
        vec![one_line]
    } else {
        PERMISSION_KEYS.map(String::from).to_vec()
    };
    let body = wrap_hard(&prompt.description, inner_width);

    // Two borders and a blank line above the keys.
    let height = (body.len() + keys.len() + 3).min(screen.height as usize) as u16;
    let area = Rect {
        x: screen.x + (screen.width - width) / 2,
        y: screen.y + (screen.height - height) / 2,
        width,
        height,
    };
    let body_rows = (height as usize).saturating_sub(keys.len() + 3);
    let scroll = prompt
        .scroll
        .get()
        .min(body.len().saturating_sub(body_rows));
    prompt.scroll.set(scroll);

    let mut block = Block::default().title(" Confirm ").borders(Borders::ALL);
    if body_rows < body.len() {
        block = block.title_bottom(format!(
            " lines {}-{} of {}, Up/Down to scroll ",
            scroll + 1,
            scroll + body_rows,
            body.len()
        ));
    }
    let inner = block.inner(area);
    let [body_area, _, keys_area] = Layout::vertical([
        Constraint::Length(body_rows as u16),
        Constraint::Fill(1),
        Constraint::Length(keys.len() as u16),
    ])
    .areas(inner);

    let visible: Vec<Line> = body
        .into_iter()
        .skip(scroll)
        .take(body_rows)
        .map(Line::from)
        .collect();
    let keys: Vec<Line> = keys.into_iter().map(|k| Line::from(k).bold()).collect();
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);
    frame.render_widget(Paragraph::new(visible), body_area);
    frame.render_widget(Paragraph::new(keys), keys_area);
}

/// Splits text into lines of at most `width` columns without dropping any
/// characters, unlike word wrapping.
fn wrap_hard(text: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    for line in text.split('\n') {
        let mut current = String::new();
        let mut used = 0;
        for c in line.chars() {
            let columns = c.width().unwrap_or(0);
            if used + columns > width && !current.is_empty() {
                lines.push(std::mem::take(&mut current));
                used = 0;
            }
            current.push(c);
            used += columns;
        }
        lines.push(current);
    }
    lines
}

fn centered_rect(percent_x: u16, percent_y: u16, area: Rect) -> Rect {
    let popup_w = area.width * percent_x / 100;
    let popup_h = area.height * percent_y / 100;
    let x = area.x + (area.width.saturating_sub(popup_w)) / 2;
    let y = area.y + (area.height.saturating_sub(popup_h)) / 2;
    Rect {
        x,
        y,
        width: popup_w,
        height: popup_h,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use std::cell::Cell;

    fn draw_prompt(width: u16, height: u16, prompt: &PermissionPrompt) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| draw_permission(frame, prompt))
            .unwrap();
        terminal.backend().to_string()
    }

    fn prompt(description: &str) -> PermissionPrompt {
        PermissionPrompt {
            description: description.into(),
            responder: tokio::sync::oneshot::channel().0,
            scroll: Cell::new(0),
        }
    }

    #[test]
    fn permission_keys_stay_visible_with_a_long_command() {
        let prompt = prompt(&format!("START {} END", "word ".repeat(2000)));
        for (width, height) in [(80, 24), (200, 50), (40, 12), (30, 8)] {
            let screen = draw_prompt(width, height, &prompt);
            for text in ["START", "y = allow once", "a = allow for", "n = deny"] {
                assert!(
                    screen.contains(text),
                    "{text} at {width}x{height}\n{screen}"
                );
            }
        }
    }

    #[test]
    fn a_long_command_can_be_scrolled_to_its_end() {
        let prompt = prompt(&format!("START {} END", "word ".repeat(2000)));
        assert!(!draw_prompt(80, 24, &prompt).contains("END"));
        prompt.scroll.set(usize::MAX);
        let screen = draw_prompt(80, 24, &prompt);
        assert!(screen.contains("END"), "{screen}");
        assert!(screen.contains("n = deny"));
        // Clamped, so scrolling back up responds at once.
        assert!(prompt.scroll.get() < 1000);
    }

    #[test]
    fn a_short_prompt_is_shown_whole() {
        let screen = draw_prompt(80, 24, &prompt("Run it?\nWhy: shell\n\ncargo test"));
        for text in ["Run it?", "Why: shell", "cargo test", "n = deny"] {
            assert!(screen.contains(text), "{text}\n{screen}");
        }
        assert!(!screen.contains("scroll"));
    }
}
