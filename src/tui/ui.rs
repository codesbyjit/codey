use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use ratatui::Frame;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::agent::SubagentStatus;
use crate::tui::{AgentView, App, Entry, PermissionPrompt};

pub fn draw(frame: &mut Frame, app: &App) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(3),
            Constraint::Length(agents_height(app, frame.area().height)),
            Constraint::Length(3),
            Constraint::Length(1),
        ])
        .split(frame.area());

    draw_messages(frame, app, chunks[0]);
    draw_agents(frame, app, chunks[1]);
    draw_input(frame, app, chunks[2]);
    draw_status(frame, app, chunks[3]);

    if app.show_help {
        draw_help(frame);
    }

    if let Some(prompt) = &app.permission {
        draw_permission(frame, prompt, app.permission_queue.len());
    }
}

/// The subagents for the pane: first those at work, then the ones that ended last.
fn agents_by_interest(app: &App) -> Vec<&AgentView> {
    let (ended, mut agents): (Vec<_>, Vec<_>) = app
        .agents
        .iter()
        .partition(|view| view.info.status.is_over());
    agents.extend(ended.into_iter().rev());
    agents
}

/// The rows of the pane: none without subagents, only the heading if all of them ended.
fn agents_height(app: &App, screen: u16) -> u16 {
    if !app.running || app.agents.is_empty() {
        return 0;
    }
    if app.agents.iter().all(|view| view.info.status.is_over()) {
        return 1;
    }
    let rows = app.agents.len().min(screen as usize / 3).max(1);
    rows as u16 + 1
}

fn draw_agents(frame: &mut Frame, app: &App, area: Rect) {
    if area.height == 0 {
        return;
    }
    let agents = agents_by_interest(app);
    let rows = agents.len().min(area.height as usize - 1);

    let count = |status, asking| {
        let agents = agents.iter().map(|view| &view.info);
        agents
            .filter(|info| info.status == status && app.is_asking(&info.id) == asking)
            .count()
    };
    let counts = [
        (count(SubagentStatus::Running, true), "asking you"),
        (count(SubagentStatus::Running, false), "running"),
        (count(SubagentStatus::Done, false), "done"),
        (count(SubagentStatus::Failed, false), "failed"),
        (count(SubagentStatus::Cancelled, false), "cancelled"),
    ];
    let counts = counts.iter().filter(|(n, _)| *n > 0);
    let mut title = counts
        .map(|(n, what)| format!("{n} {what}"))
        .collect::<Vec<_>>()
        .join(", ");
    if rows > 0 && rows < agents.len() {
        title.push_str(&format!(" ({} not shown)", agents.len() - rows));
    }

    let mut lines = vec![Line::styled(
        format!("── Subagents: {title} {}", "─".repeat(area.width as usize)),
        Style::default().fg(Color::Blue),
    )];
    // The columns before the task take 40.
    let rest = (area.width as usize).saturating_sub(40);
    let task_width = rest * 2 / 5;
    for view in &agents[..rows] {
        let info = &view.info;
        let (label, color) = match info.status {
            SubagentStatus::Running if app.is_asking(&info.id) => ("permission?", Color::Yellow),
            SubagentStatus::Running => (info.status.label(), Color::Cyan),
            SubagentStatus::Done => (info.status.label(), Color::Green),
            SubagentStatus::Failed => (info.status.label(), Color::Red),
            SubagentStatus::Cancelled => (info.status.label(), Color::DarkGray),
        };
        // An ended one does nothing any more.
        let activity = match info.status.is_over() {
            true => "",
            false => &view.activity,
        };
        let task = one_line(&info.task, task_width);
        let padding = " ".repeat(task_width.saturating_sub(task.width()));
        lines.push(Line::from(vec![
            Span::raw(format!(" {:<16}", info.id)),
            Span::styled(format!("{label:<12}"), Style::default().fg(color)),
            Span::raw(format!("{:>8}  ", short_tokens(view.tokens))),
            Span::raw(format!("{task}{padding}")),
            Span::styled(
                format!(" {}", one_line(activity, rest - task_width)),
                Style::default().fg(Color::DarkGray),
            ),
        ]));
    }
    frame.render_widget(Paragraph::new(lines), area);
}

fn short_tokens(tokens: usize) -> String {
    match tokens {
        0..=999 => format!("~{tokens} tk"),
        1_000..=99_999 => format!("~{:.1}k tk", tokens as f64 / 1000.0),
        _ => format!("~{}k tk", tokens / 1000),
    }
}

/// Text from a model on one line of at most `width` columns. Escapes what a terminal
/// would hide or reorder.
pub fn one_line(text: &str, width: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    let words = text.split_whitespace().enumerate();
    let chars = words.flat_map(|(i, word)| {
        let space = (i > 0).then_some(' ');
        space.into_iter().chain(word.chars())
    });
    for c in chars {
        let shown = match c {
            '\'' | '"' | '\\' => c.to_string(),
            _ => c.escape_debug().to_string(),
        };
        used += shown.width();
        if used > width {
            while !out.is_empty() && out.width() + 1 > width {
                out.pop();
            }
            if width > 0 {
                out.push('…');
            }
            break;
        }
        out.push_str(&shown);
    }
    out
}

/// The lines of the message pane, wrapped to its width so that they can be counted.
struct Rows {
    width: usize,
    rows: Vec<Line<'static>>,
}

impl Rows {
    fn heading(&mut self, text: &str, color: Color) {
        let style = Style::default().add_modifier(Modifier::BOLD).fg(color);
        self.text("", text, style);
    }

    /// Puts `prefix` before every line of the text.
    fn text(&mut self, prefix: &str, text: &str, style: impl Into<Style>) {
        let style = style.into();
        for line in text.lines() {
            for row in wrap_words(&format!("{prefix}{line}"), self.width) {
                self.rows.push(Line::styled(row.to_string(), style));
            }
        }
    }
}

/// The main conversation only keeps a short record of a subagent.
const MAX_OUTCOME_LINES: usize = 8;

fn draw_messages(frame: &mut Frame, app: &App, area: Rect) {
    let mut out = Rows {
        width: area.width.saturating_sub(2) as usize,
        rows: Vec::new(),
    };
    let last_question = app
        .entries
        .iter()
        .rposition(|entry| matches!(entry, Entry::SideQuestion(_)));

    for (index, entry) in app.entries.iter().enumerate() {
        match entry {
            Entry::User(text) => {
                out.heading("You", Color::Green);
                out.text("  ", text, Style::default());
            }
            Entry::Assistant(text) => {
                out.heading("Codey", Color::Cyan);
                out.text("  ", text, Style::default());
            }
            Entry::Tool {
                name,
                summary,
                output,
                is_error,
            } => {
                let color = if *is_error { Color::Red } else { Color::Yellow };
                out.heading(&format!("Tool ▸ {name}"), color);
                // The output takes the place of the arguments.
                if output.is_empty() {
                    out.text("  ↳ ", summary, Color::DarkGray);
                }
                let out_lines: Vec<&str> = output.lines().collect();
                let cap = 80;
                let shown = &out_lines[..out_lines.len().min(cap)];
                let color = if *is_error { Color::Red } else { Color::Gray };
                out.text("  ", &shown.join("\n"), color);
                if out_lines.len() > cap {
                    let more = out_lines.len() - cap;
                    let note = format!("… {more} more lines (output truncated)");
                    out.text("  ", &note, Color::DarkGray);
                }
            }
            Entry::Subagent {
                id,
                task,
                status,
                outcome,
            } => {
                let color = match status {
                    SubagentStatus::Failed => Color::Red,
                    _ => Color::Yellow,
                };
                out.heading(&format!("Subagent ▸ {id}: {}", status.label()), color);
                out.text("  ", &one_line(task, 200), Color::DarkGray);
                let lines: Vec<&str> = outcome.lines().collect();
                let shown = &lines[..lines.len().min(MAX_OUTCOME_LINES)];
                out.text("  ", &shown.join("\n"), Color::Gray);
                if lines.len() > shown.len() {
                    let more = lines.len() - shown.len();
                    let note = format!("… {more} more lines. /agents says where to find them.");
                    out.text("  ", &note, Color::DarkGray);
                }
            }
            Entry::System(text) => out.text("· ", text, Color::DarkGray),
            Entry::Error(text) => out.text("", &format!("Error: {text}"), Color::Red),
            Entry::SideQuestion(question) => {
                out.heading("You, on the side (/btw)", Color::Magenta);
                out.text("  ", question, Style::default());
                if app.side.is_some() && last_question == Some(index) {
                    out.text("  ", "waiting for the answer…", Color::DarkGray);
                }
            }
            Entry::SideAnswer { question, answer } => {
                out.heading("Side answer (/btw)", Color::Magenta);
                out.text("  ", &format!("to: {question}"), Color::DarkGray);
                match answer {
                    Ok(text) => out.text("  ", text, Style::default()),
                    Err(text) => out.text("  ", text, Color::Red),
                }
            }
        }
        out.rows.push(Line::default());
    }

    let visible = area.height.saturating_sub(2) as usize;
    let end = out.rows.len().saturating_sub(visible);
    app.max_scroll.set(end);
    if app.auto_scroll || app.scroll.get() > end {
        app.scroll.set(end);
    }

    let rows = out.rows.into_iter().skip(app.scroll.get()).take(visible);
    let paragraph = Paragraph::new(rows.collect::<Vec<_>>()).block(
        Block::default()
            .title(format!(
                " Codey │ Session {} ",
                app.sessions.current_index() + 1
            ))
            .borders(Borders::ALL),
    );
    frame.render_widget(paragraph, area);
}

/// Splits a line at spaces into rows of at most `width` columns. A word that is
/// longer than a row is split too.
fn wrap_words(line: &str, width: usize) -> Vec<&str> {
    // No character takes more columns than bytes.
    if line.len() <= width {
        return vec![line];
    }
    let mut rows = Vec::new();
    let (mut start, mut used) = (0, 0);
    // Where the last word of the row starts, if another one is before it.
    let mut word = 0;
    for (i, c) in line.char_indices() {
        let columns = c.width().unwrap_or(0);
        if used + columns > width && i > start {
            if c == ' ' {
                // The end of the row takes its place.
                rows.push(&line[start..i]);
                (start, word, used) = (i + 1, 0, 0);
                continue;
            }
            let cut = if word > start { word } else { i };
            rows.push(&line[start..cut]);
            start = cut;
            used = line[start..i].chars().filter_map(|c| c.width()).sum();
        }
        if c == ' ' && line[start..i].ends_with(|before| before != ' ') {
            word = i + 1;
        }
        used += columns;
    }
    rows.push(&line[start..]);
    rows
}

fn draw_input(frame: &mut Frame, app: &App, area: Rect) {
    let title = if app.running {
        " Prompt (Codey is working: /btw <question> asks on the side, Ctrl-C cancels) "
    } else if app.compaction.is_some() {
        " Prompt (compacting the session, Ctrl-C cancels) "
    } else {
        " Prompt "
    };
    let prompt = "> ";
    let cursor = (prompt.width() + app.input[..app.cursor].width()) as u16;
    // A long line moves left to keep the cursor in view.
    let hidden = (cursor + 1).saturating_sub(area.width.saturating_sub(2));
    let paragraph = Paragraph::new(format!("{prompt}{}", app.input))
        .block(Block::default().title(title).borders(Borders::ALL))
        .scroll((0, hidden));
    frame.render_widget(paragraph, area);
    let x = area.x + 1 + cursor.saturating_sub(hidden);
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
    let text = "\
CODEY COMMANDS

  /help            toggle this help
  /btw <question>  ask on the side of a run
  /cancel          cancel the run or /compact
  /new             new session
  /sessions        list sessions
  /session <n>     switch session
  /prev /next      switch session
  /model [name]    show or change model
  /context         context usage
  /compact         shorten the context
  /clear           clear session
  /undo [force]    undo the last turn's edits
  /diff            show the last turn's diff
  /skills          list; /<name> runs a skill
  /review /test-fix  the built-in skills
  /agents          subagents and their sessions
  /tools           available tools
  /mcp             MCP configuration
  /quit            exit

KEYS
  Enter       submit
  Shift+Enter newline (not in this build)
  Ctrl-C      cancel run, /compact or /btw / quit
  Ctrl-L      clear input
  PageUp/Dn   scroll
  y / a / n   permission: once / this session / deny

Press /help or Esc to close.";
    let mut area = centered_rect(60, 100, frame.area());
    let height = area.height.min(text.lines().count() as u16 + 2);
    area.y += (area.height - height) / 2;
    area.height = height;
    frame.render_widget(Clear, area);
    let p = Paragraph::new(text)
        .block(Block::default().title(" Codey Help ").borders(Borders::ALL))
        .wrap(Wrap { trim: false });
    frame.render_widget(p, area);
}

const PERMISSION_KEYS: [&str; 3] = ["y = allow once", "a = allow for this session", "n = deny"];

/// Shown instead of the keys until typing pauses.
const PERMISSION_WAIT: &str = "You may still be typing. Pause for a second, then answer here.";

/// Draws the prompt with the answer keys pinned to the bottom. A description too
/// long for the screen scrolls above them. `waiting` more prompts come after this one.
fn draw_permission(frame: &mut Frame, prompt: &PermissionPrompt, waiting: usize) {
    let screen = frame.area();
    let width = (screen.width / 5 * 4).max(60).min(screen.width);
    let inner_width = width.saturating_sub(2) as usize;

    let one_line = PERMISSION_KEYS.join("   ");
    let keys = if !prompt.guard.is_open() {
        wrap_words(PERMISSION_WAIT, inner_width)
            .into_iter()
            .map(String::from)
            .collect()
    } else if one_line.len() <= inner_width {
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

    let title = match waiting {
        0 => " Confirm ".to_string(),
        n => format!(" Confirm ({n} more after this) "),
    };
    let mut block = Block::default().title(title).borders(Borders::ALL);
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
    let style = if prompt.guard.is_open() {
        Style::default().bold()
    } else {
        Style::default().fg(Color::Yellow)
    };
    let keys: Vec<Line> = keys.into_iter().map(|k| Line::styled(k, style)).collect();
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
    use std::time::Instant;

    use crate::tui::input::{TypingGuard, TYPING_PAUSE};

    fn draw_prompt(width: u16, height: u16, prompt: &PermissionPrompt) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| draw_permission(frame, prompt, 0))
            .unwrap();
        terminal.backend().to_string()
    }

    fn prompt(description: &str) -> PermissionPrompt {
        PermissionPrompt {
            description: description.into(),
            agent: None,
            responder: tokio::sync::oneshot::channel().0,
            scroll: Cell::new(0),
            guard: open_guard(),
        }
    }

    fn open_guard() -> TypingGuard {
        let start = Instant::now();
        let mut guard = TypingGuard::default();
        guard.drawn(start);
        guard.no_key_waiting(start + TYPING_PAUSE);
        guard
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

    fn draw_app(app: &App) -> String {
        let mut terminal = Terminal::new(TestBackend::new(40, 13)).unwrap();
        terminal.draw(|frame| draw(frame, app)).unwrap();
        terminal.backend().to_string()
    }

    fn press(app: &mut App, code: crossterm::event::KeyCode) {
        crate::tui::input::handle_key(app, code.into(), Instant::now());
    }

    #[test]
    fn page_up_starts_from_what_is_on_screen() {
        use crossterm::event::KeyCode::{PageDown, PageUp};
        let mut app = crate::tui::testing::app();
        let lines: Vec<String> = (0..50).map(|i| format!("line{i}.")).collect();
        app.push_system(lines.join("\n"));
        assert!(draw_app(&app).contains("line49."));

        press(&mut app, PageUp);
        let screen = draw_app(&app);
        assert!(
            !screen.contains("line49.") && screen.contains("line44."),
            "{screen}"
        );

        press(&mut app, PageDown);
        draw_app(&app);
        app.entries.push(Entry::System("newest".into()));
        assert!(
            draw_app(&app).contains("newest"),
            "follows again at the end"
        );
    }

    #[test]
    fn the_end_of_a_long_paragraph_is_on_screen() {
        let mut app = crate::tui::testing::app();
        app.entries
            .push(Entry::Assistant(format!("{}THE END", "word ".repeat(200))));
        let screen = draw_app(&app);
        assert!(screen.contains("THE END"), "{screen}");
    }

    #[test]
    fn new_messages_do_not_move_someone_who_scrolled_up() {
        use crossterm::event::KeyCode::PageUp;
        let mut app = crate::tui::testing::app();
        app.push_system("line\n".repeat(50));
        draw_app(&app);
        press(&mut app, PageUp);
        let before = app.scroll.get();
        crate::tui::handle_event(&mut app, crate::tui::testing::text("streamed"));
        assert!(!draw_app(&app).contains("streamed"));
        assert_eq!(app.scroll.get(), before);
    }

    #[test]
    fn a_prompt_shows_that_it_waits_for_a_pause() {
        let mut prompt = prompt("Run it?");
        prompt.guard = TypingGuard::default();
        for width in [80, 30] {
            let screen = draw_prompt(width, 24, &prompt);
            assert!(screen.contains("Pause for a"), "{screen}");
            assert!(!screen.contains("y = allow once"), "{screen}");
        }
        prompt.guard = open_guard();
        assert!(!draw_prompt(80, 24, &prompt).contains("Pause for a"));
    }

    #[test]
    fn the_input_line_stays_readable_during_a_run() {
        let mut app = crate::tui::testing::app();
        app.running = true;
        app.input = format!("{}THE END", "é".repeat(100));
        app.cursor = app.input.len();
        assert!(draw_app(&app).contains("THE END"));
        app.cursor = 0;
        assert!(draw_app(&app).contains("> éé"));
    }

    #[test]
    fn the_help_shows_all_commands_on_a_small_terminal() {
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(draw_help).unwrap();
        let screen = terminal.backend().to_string();
        assert!(
            screen.contains("/btw") && screen.contains("/quit"),
            "{screen}"
        );
    }

    fn draw_at(app: &App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| draw(frame, app)).unwrap();
        terminal.backend().to_string()
    }

    #[test]
    fn eight_subagents_fit_on_a_small_terminal() {
        use crate::agent::AgentEvent;
        use crate::tui::testing::{ended, started, sub, sub_run};
        use crate::tui::{handle_event, testing};
        let mut app = testing::app();
        app.running = true;
        app.input = "/btw why".into();
        app.cursor = app.input.len();
        assert!(!draw_at(&app, 80, 24).contains("Subagents"));

        let ids: Vec<String> = (0..8).map(|i| format!("reviewer-abcde{i}")).collect();
        for id in &ids {
            handle_event(&mut app, started(id, id));
            handle_event(
                &mut app,
                sub(id, crate::agent::SubagentEvent::Tokens(123_456)),
            );
        }
        handle_event(&mut app, ended(&ids[0], SubagentStatus::Failed));
        handle_event(&mut app, ended(&ids[1], SubagentStatus::Done));
        let (responder, _reply) = tokio::sync::oneshot::channel();
        let description = "run it?".into();
        let ask = AgentEvent::PermissionRequest {
            description,
            responder,
        };
        handle_event(&mut app, sub_run(&ids[2], ask));
        let summary = r#"{"path": "src/main.rs"}"#.to_string();
        let call = AgentEvent::ToolCall {
            id: "1".into(),
            name: "read_file".into(),
            summary,
        };
        handle_event(&mut app, sub_run(&ids[3], call));
        app.push_system("the newest line");
        // The prompt would cover the middle of the screen.
        let prompt = app.permission.take().unwrap();
        app.permission_queue.push_back(prompt);

        let screen = draw_at(&app, 80, 24);
        for text in [
            "1 asking you, 5 running, 1 done, 1 failed",
            "permission?",
            "read_file src/main.rs",
            "the task of",
            "~123k tk",
            "the newest line",
            "> /btw why",
        ] {
            assert!(screen.contains(text), "{text}\n{screen}");
        }
        for id in &ids {
            assert!(screen.contains(&format!(" {id} ")), "{id}\n{screen}");
        }

        // With less room, those at work come first.
        let screen = draw_at(&app, 80, 15);
        assert!(screen.contains("(3 not shown)"), "{screen}");
        assert!(screen.contains("permission?") && screen.contains("the newest line"));
        for (width, height) in [(20, 8), (1, 1), (45, 10)] {
            draw_at(&app, width, height);
        }

        app.permission_queue.clear();
        for id in &ids[2..] {
            handle_event(&mut app, ended(id, SubagentStatus::Done));
        }
        assert_eq!(agents_height(&app, 24), 1);
        assert!(draw_at(&app, 80, 24).contains("Subagents: 7 done, 1 failed"));
        app.running = false;
        assert!(!draw_at(&app, 80, 24).contains("Subagents:"));
    }

    #[test]
    fn a_delegation_leaves_a_short_record() {
        use crate::tui::{handle_event, testing};
        let mut app = testing::app();
        handle_event(&mut app, testing::started("coder-1", "x"));
        handle_event(&mut app, testing::ended("coder-1", SubagentStatus::Done));
        if let Some(Entry::Subagent { outcome, .. }) = app.entries.last_mut() {
            *outcome = (0..50).map(|i| format!("line{i}.\n")).collect();
        }
        let screen = draw_at(&app, 80, 24);
        for text in ["coder-1: done", "the task of coder-1", "line7.", "42 more"] {
            assert!(screen.contains(text), "{text}\n{screen}");
        }
        assert!(!screen.contains("line8."));
    }

    #[test]
    fn text_from_a_model_stays_on_its_line() {
        assert_eq!(one_line("a\n\tb  c", 9), "a b c");
        assert_eq!(one_line("é\u{202e}x\u{1b}[", 99), "é\\u{202e}x\\u{1b}[");
        assert_eq!(one_line("日本語", 6), "日本語");
        assert_eq!(one_line("日本語", 5), "日本…");
        assert_eq!(one_line("abc", 0), "");
        for width in 0..12 {
            assert!(one_line("a bb 日本語 \u{7}\u{7} dddd", width).width() <= width);
        }
    }

    #[test]
    fn side_answers_are_marked() {
        let mut app = crate::tui::testing::app();
        app.entries.push(Entry::SideAnswer {
            question: "why?".into(),
            answer: Ok("because".into()),
        });
        let screen = draw_app(&app);
        for text in ["Side answer (/btw)", "to: why?", "  because"] {
            assert!(screen.contains(text), "{screen}");
        }
    }

    #[test]
    fn wraps_at_words() {
        assert_eq!(wrap_words("one two three", 8), ["one two ", "three"]);
        assert_eq!(wrap_words("one two three", 7), ["one two", "three"]);
        assert_eq!(wrap_words("abcdefgh", 3), ["abc", "def", "gh"]);
        // An indent isn't a word, so the long word doesn't leave a blank row.
        assert_eq!(wrap_words("  abcdefgh", 4), ["  ab", "cdef", "gh"]);
        assert_eq!(wrap_words("日本語 日本", 6), ["日本語", "日本"]);
        assert_eq!(wrap_words("", 3), [""]);
        assert_eq!(wrap_words("ab", 0), ["a", "b"]);
        for width in 1..12 {
            for row in wrap_words("a bb  ccc dddd é 日本語 eeeeeeeeeeeee", width) {
                assert!(row.width() <= width.max(2), "{width}: {row:?}");
            }
        }
    }
}
