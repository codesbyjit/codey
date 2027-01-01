use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::agent::ApprovalReply;
use crate::tui::{cancel_run, App, PermissionPrompt};

/// How long typing must have stopped before a permission prompt takes an answer.
pub const TYPING_PAUSE: Duration = Duration::from_secs(1);

/// Keeps keys that were meant for the input line from answering a permission prompt
/// that has just appeared. Until typing pauses, they still go to the input line.
#[derive(Default)]
pub struct TypingGuard {
    /// The last key, or when the prompt was first on screen.
    quiet_since: Option<Instant>,
    open: bool,
}

impl TypingGuard {
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Call after each frame. The pause can't start before the prompt can be seen.
    pub fn drawn(&mut self, now: Instant) {
        self.quiet_since.get_or_insert(now);
    }

    /// Call when all keys have been read. Only this opens the guard: keys typed while
    /// the terminal hung arrive late, and by the clock alone they would be answers.
    pub fn no_key_waiting(&mut self, now: Instant) {
        if let Some(since) = self.quiet_since {
            self.open |= now.duration_since(since) >= TYPING_PAUSE;
        }
    }

    fn typed(&mut self, now: Instant) {
        self.open = false;
        if let Some(since) = self.quiet_since.as_mut() {
            *since = now;
        }
    }
}

/// Returns true if the input line is to be submitted.
pub fn handle_key(app: &mut App, key: KeyEvent, now: Instant) -> bool {
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    if control && key.code == KeyCode::Char('c') {
        if app.running {
            cancel_run(app);
        } else if app.side.take().is_some() {
            app.push_system("The /btw question was dropped.");
        } else {
            app.should_quit = true;
        }
        return false;
    }

    if let Some(prompt) = app.permission.take() {
        handle_permission_key(app, prompt, key, now);
        return false;
    }

    if app.show_help {
        if key.code == KeyCode::Esc {
            app.show_help = false;
        }
        return false;
    }

    match key.code {
        KeyCode::Char('l') if control => {
            app.input.clear();
            app.cursor = 0;
        }
        KeyCode::Esc => {
            app.input.clear();
            app.cursor = 0;
        }
        KeyCode::PageUp => scroll_to(app, app.scroll.get().saturating_sub(5)),
        KeyCode::PageDown => scroll_to(app, app.scroll.get().saturating_add(5)),
        KeyCode::Enter => return true,
        KeyCode::Up => history_prev(app),
        KeyCode::Down => history_next(app),
        _ => edit_input(app, key),
    }
    false
}

/// Scrolls the conversation. At the end it follows new messages again.
fn scroll_to(app: &mut App, line: usize) {
    let end = app.max_scroll.get();
    app.scroll.set(line.min(end));
    app.auto_scroll = line >= end;
}

fn handle_permission_key(app: &mut App, mut prompt: PermissionPrompt, key: KeyEvent, now: Instant) {
    let scroll = prompt.scroll.get();
    match key.code {
        KeyCode::Up => prompt.scroll.set(scroll.saturating_sub(1)),
        KeyCode::Down => prompt.scroll.set(scroll.saturating_add(1)),
        KeyCode::PageUp => prompt.scroll.set(scroll.saturating_sub(5)),
        KeyCode::PageDown => prompt.scroll.set(scroll.saturating_add(5)),
        _ => {
            if prompt.guard.is_open() {
                if let Some(reply) = permission_reply(key) {
                    let _ = prompt.responder.send(reply);
                    app.status = match reply {
                        ApprovalReply::Deny => "ready".into(),
                        _ => "running…".into(),
                    };
                    app.show_next_permission();
                    return;
                }
            }
            // Someone is typing, so what comes next isn't an answer either.
            prompt.guard.typed(now);
            edit_input(app, key);
        }
    }
    app.permission = Some(prompt);
}

/// Applies a key that changes the text or moves the cursor. Ignores all others.
fn edit_input(app: &mut App, key: KeyEvent) {
    match key.code {
        KeyCode::Backspace => delete_previous_char(app),
        KeyCode::Delete => delete_next_char(app),
        KeyCode::Left => move_cursor_left(app),
        KeyCode::Right => move_cursor_right(app),
        KeyCode::Home => app.cursor = 0,
        KeyCode::End => app.cursor = app.input.len(),
        KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => insert_char(app, c),
        _ => {}
    }
}

/// The answer a key gives to a permission prompt, if it gives one.
fn permission_reply(key: KeyEvent) -> Option<ApprovalReply> {
    if key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
    {
        return None;
    }
    match key.code {
        KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => Some(ApprovalReply::AllowOnce),
        KeyCode::Char('a') | KeyCode::Char('A') => Some(ApprovalReply::AllowForSession),
        KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => Some(ApprovalReply::Deny),
        _ => None,
    }
}

fn insert_char(app: &mut App, character: char) {
    app.input.insert(app.cursor, character);
    app.cursor += character.len_utf8();
    app.auto_scroll = true;
}

fn delete_previous_char(app: &mut App) {
    if app.cursor == 0 {
        return;
    }
    let previous = app.input[..app.cursor]
        .char_indices()
        .next_back()
        .map(|(index, _)| index);
    if let Some(index) = previous {
        app.input.drain(index..app.cursor);
        app.cursor = index;
    }
}

fn delete_next_char(app: &mut App) {
    if app.cursor >= app.input.len() {
        return;
    }
    if let Some(character) = app.input[app.cursor..].chars().next() {
        let end = app.cursor + character.len_utf8();
        app.input.drain(app.cursor..end);
    }
}

fn move_cursor_left(app: &mut App) {
    if app.cursor == 0 {
        return;
    }
    app.cursor = app.input[..app.cursor]
        .char_indices()
        .next_back()
        .map(|(index, _)| index)
        .unwrap_or(0);
}

fn move_cursor_right(app: &mut App) {
    if app.cursor >= app.input.len() {
        return;
    }
    if let Some(character) = app.input[app.cursor..].chars().next() {
        app.cursor += character.len_utf8();
    }
}

fn history_prev(app: &mut App) {
    if app.history.is_empty() {
        return;
    }
    let next = match app.history_index {
        None => app.history.len() - 1,
        Some(i) => i.saturating_sub(1),
    };
    app.history_index = Some(next);
    app.input = app.history[next].clone();
    app.cursor = app.input.len();
}

fn history_next(app: &mut App) {
    if app.history.is_empty() {
        return;
    }
    match app.history_index {
        None => {}
        Some(i) if i + 1 >= app.history.len() => {
            app.history_index = None;
            app.input.clear();
            app.cursor = 0;
        }
        Some(i) => {
            app.history_index = Some(i + 1);
            app.input = app.history[i + 1].clone();
            app.cursor = app.input.len();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::testing;
    use tokio::sync::oneshot::{channel, Receiver};

    #[test]
    fn permission_keys() {
        let reply = |code| permission_reply(KeyEvent::new(code, KeyModifiers::NONE));
        assert_eq!(reply(KeyCode::Char('y')), Some(ApprovalReply::AllowOnce));
        assert_eq!(reply(KeyCode::Enter), Some(ApprovalReply::AllowOnce));
        assert_eq!(
            reply(KeyCode::Char('a')),
            Some(ApprovalReply::AllowForSession)
        );
        assert_eq!(reply(KeyCode::Char('n')), Some(ApprovalReply::Deny));
        assert_eq!(reply(KeyCode::Esc), Some(ApprovalReply::Deny));
        assert_eq!(reply(KeyCode::Char('x')), None);
        let ctrl_a = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL);
        assert_eq!(permission_reply(ctrl_a), None);
    }

    /// A run with a prompt that was drawn at `now`, and the receiver of its answer.
    fn prompted(now: Instant) -> (App, Receiver<ApprovalReply>) {
        let mut app = testing::app();
        app.running = true;
        let (responder, reply) = channel();
        app.permission = Some(PermissionPrompt {
            description: "run it?".into(),
            responder,
            agent: None,
            scroll: Default::default(),
            guard: TypingGuard::default(),
        });
        guard(&mut app).drawn(now);
        (app, reply)
    }

    fn guard(app: &mut App) -> &mut TypingGuard {
        &mut app.permission.as_mut().expect("the prompt is open").guard
    }

    fn press(app: &mut App, code: KeyCode, now: Instant) {
        assert!(!handle_key(app, code.into(), now), "it must not submit");
    }

    const TICK: Duration = Duration::from_millis(50);

    #[tokio::test]
    async fn ctrl_c_cancels_the_run_while_a_prompt_is_open() {
        let now = Instant::now();
        let (mut app, mut reply) = prompted(now);
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        handle_key(&mut app, ctrl_c, now);
        assert!(!app.running && !app.should_quit);
        assert!(app.permission.is_none());
        assert!(reply.try_recv().is_err(), "it must not be approved");
    }

    #[test]
    fn typing_does_not_answer_a_prompt_and_is_kept() {
        let mut now = Instant::now();
        let (mut app, mut reply) = prompted(now);
        app.input = "/btw wh".into();
        app.cursor = app.input.len();
        // Longer than the pause in total, with an idle moment after each key.
        for c in "y are any nasty names in a day".chars() {
            press(&mut app, KeyCode::Char(c), now);
            now += TICK;
            guard(&mut app).no_key_waiting(now);
        }
        press(&mut app, KeyCode::Enter, now);
        press(&mut app, KeyCode::Esc, now);
        assert_eq!(app.input, "/btw why are any nasty names in a day");
        assert!(reply.try_recv().is_err());

        guard(&mut app).no_key_waiting(now + TYPING_PAUSE - TICK);
        assert!(!guard(&mut app).is_open());
        now += TYPING_PAUSE;
        guard(&mut app).no_key_waiting(now);
        press(&mut app, KeyCode::Char('y'), now);
        assert_eq!(reply.try_recv(), Ok(ApprovalReply::AllowOnce));
        assert!(app.permission.is_none());
        assert_eq!(app.input, "/btw why are any nasty names in a day");
    }

    #[test]
    fn keys_that_arrive_late_are_not_answers() {
        // The terminal hung after the prompt was drawn. No idle moment came between.
        let now = Instant::now();
        let (mut app, mut reply) = prompted(now);
        press(&mut app, KeyCode::Char('a'), now + TYPING_PAUSE * 5);
        assert!(reply.try_recv().is_err());
        assert_eq!(app.input, "a");

        // Nor does time count in which the prompt wasn't on screen yet.
        app.permission.as_mut().unwrap().guard = TypingGuard::default();
        guard(&mut app).no_key_waiting(now + TYPING_PAUSE * 5);
        assert!(!guard(&mut app).is_open());
    }

    #[test]
    fn typing_again_closes_an_open_prompt() {
        let now = Instant::now() + TYPING_PAUSE;
        let (mut app, mut reply) = prompted(now - TYPING_PAUSE);
        guard(&mut app).no_key_waiting(now);
        for c in "say".chars() {
            press(&mut app, KeyCode::Char(c), now);
        }
        assert_eq!(app.input, "say");
        assert!(reply.try_recv().is_err());
    }

    #[test]
    fn a_long_prompt_can_be_read_without_restarting_the_pause() {
        let now = Instant::now();
        let (mut app, _reply) = prompted(now);
        press(&mut app, KeyCode::Down, now + TICK);
        guard(&mut app).no_key_waiting(now + TYPING_PAUSE);
        assert!(guard(&mut app).is_open());
        assert_eq!(app.permission.as_ref().unwrap().scroll.get(), 1);
    }
}
