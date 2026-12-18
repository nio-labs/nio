use super::*;
use crossterm::cursor::{Hide, Show};

#[derive(Default)]
pub struct Draft {
    pub input: String,
    pub cursor: usize,
    pub pastes: PastedBlocks,
}
pub static DRAFT: Mutex<Option<Draft>> = Mutex::new(None);

fn snapshot() -> Vec<String> {
    MESSAGE_QUEUE
        .lock()
        .map(|queue| queue.iter().cloned().collect())
        .unwrap_or_default()
}
fn rows(messages: &[String], selected: usize) -> Vec<String> {
    if messages.is_empty() {
        return vec!["    No pending messages. Type a message and Enter to queue it.".into()];
    }
    messages
        .iter()
        .enumerate()
        .map(|(index, message)| {
            format!(
                "{} {}. {}",
                if index == selected { "› ✓" } else { "   " },
                index + 1,
                strip_terminal_ansi(message)
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
            )
        })
        .collect()
}
fn replace(index: usize, text: String) -> Result<(), String> {
    if text.trim().is_empty() || text.len() > 24 * 1024 {
        return Err("message must contain text and fit the 24 KiB limit".into());
    }
    let mut queue = MESSAGE_QUEUE.lock().map_err(|_| "queue unavailable")?;
    let item = queue
        .get_mut(index)
        .ok_or("selected message is no longer queued")?;
    *item = text;
    Ok(())
}
fn remove(index: usize) {
    if let Ok(mut queue) = MESSAGE_QUEUE.lock() {
        queue.remove(index);
    }
}

pub fn manage() -> Result<(), String> {
    if !io::stdin().is_terminal() {
        return queue_command(":queue list-text");
    }
    let mut guard = RawModeGuard::acquire()?;
    let mut stdout = io::stdout();
    let mut frame = InlineMenuFrame::default();
    let mut selected = 0;
    write!(stdout, "\r\n").map_err(|e| e.to_string())?;
    loop {
        let messages = snapshot();
        selected = selected.min(messages.len().saturating_sub(1));
        frame.draw(
            &mut stdout,
            &format!(
                "Queue · {} pending · {}",
                messages.len(),
                if QUEUE_PAUSED.load(Ordering::SeqCst) {
                    "paused"
                } else {
                    "running"
                }
            ),
            &rows(&messages, selected),
            selected,
            "↑/↓ select · Enter/e edit · Delete/d remove · p pause/resume · Esc done",
        )?;
        let Event::Key(key) = event::read().map_err(|e| e.to_string())? else {
            continue;
        };
        if key.kind == KeyEventKind::Release {
            continue;
        }
        match key.code {
            KeyCode::Up => selected = selected.saturating_sub(1),
            KeyCode::Down => selected = (selected + 1).min(messages.len().saturating_sub(1)),
            KeyCode::Delete | KeyCode::Char('d') => remove(selected),
            KeyCode::Char('p') => {
                QUEUE_PAUSED.fetch_xor(true, Ordering::SeqCst);
            }
            KeyCode::Enter | KeyCode::Char('e') if !messages.is_empty() => {
                frame.clear(&mut stdout)?;
                let edited = read_interactive_line_raw(
                    "🤖 edit> ",
                    &[],
                    &[],
                    None,
                    &messages[selected],
                    None,
                );
                if let Ok(PromptInput::Line(text)) = edited
                    && let Err(error) = replace(selected, text)
                {
                    write!(stdout, "{error}\r\n").map_err(|e| e.to_string())?;
                }
            }
            KeyCode::Esc | KeyCode::F(2) => break,
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => break,
            _ => {}
        }
    }
    frame.clear(&mut stdout)?;
    stdout.flush().map_err(|e| e.to_string())?;
    guard.release();
    Ok(())
}

struct Worker {
    cancel: Arc<AtomicBool>,
    approve: mpsc::Sender<bool>,
    answer: mpsc::Sender<Option<String>>,
    thread: Option<JoinHandle<()>>,
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::SeqCst);
        let _ = self.approve.send(false);
        let _ = self.answer.send(None);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
struct ApprovalPrompt {
    action: String,
    details: Option<String>,
    selected_yes: bool,
    details_visible: bool,
}
struct Live {
    draft: Draft,
    saved_draft: Option<Draft>,
    editing: Option<usize>,
    queue_open: bool,
    selected: usize,
    palette_selected: usize,
    status: String,
    status_started: Instant,
    response_started: bool,
    thinking: bool,
    thinking_started: bool,
    thinking_pending: String,
    last_frame: Instant,
    pending: String,
    formatter: Option<MarkdownFormatter>,
    screen: InputRenderState,
    approval: Option<ApprovalPrompt>,
    needs_prefix_newline: bool,
    block_output_started: bool,
    boundary: AnswerBoundary,
}

pub(crate) fn is_stage_banner(text: &str) -> bool {
    let lower = text.trim().to_lowercase();
    let names = [
        "nioflow",
        "nioecho",
        "niothinker",
        "niosage",
        "nioquill",
        "nioscout",
        "nioatom",
        "nioneon",
        "niohelm",
        "nionova",
        "nionano",
    ];
    lower
        .split_once('·')
        .is_some_and(|(prefix, _)| names.iter().any(|name| prefix.trim_end().ends_with(name)))
        || lower.starts_with("🔀 profile:")
        || lower.starts_with("profile:")
        || lower.starts_with("↪ fallback:")
        || lower.starts_with("fallback:")
        || lower.starts_with("↪ helm skipped")
        || lower.starts_with("helm skipped")
        || lower.starts_with("kilo auto free")
}

pub(crate) fn fix_trailing_colon(text: &str) -> String {
    let plain = strip_terminal_ansi(text);
    let trimmed_plain = plain.trim_end();
    if trimmed_plain.ends_with(':')
        && let Some(colon_pos) = text.rfind(':')
    {
        let after_colon = &text[colon_pos + 1..];
        if strip_terminal_ansi(after_colon).trim().is_empty() {
            let mut fixed = text[..colon_pos].to_string();
            fixed.push('.');
            fixed.push_str(after_colon);
            return fixed;
        }
    }
    text.to_string()
}

// Hold unfinished status lines so chunk boundaries cannot turn banner tails
// into answer text. Once the answer begins, pass its chunks through immediately.
#[derive(Default)]
struct AnswerBoundary {
    pending: String,
    saw_banner: bool,
    answer_started: bool,
}
impl AnswerBoundary {
    fn push(&mut self, text: &str, finish: bool) -> Vec<(String, bool)> {
        if self.answer_started {
            return vec![(text.to_string(), false)];
        }
        self.pending.push_str(text);
        let mut chunks = Vec::new();
        while let Some(end) = self.pending.find('\n') {
            let line: String = self.pending.drain(..=end).collect();
            let plain = strip_terminal_ansi(&line);
            if is_stage_banner(plain.trim()) {
                self.saw_banner = true;
                chunks.push((line, false));
            } else if plain.trim().is_empty() {
                chunks.push((line, false));
            } else {
                self.answer_started = true;
                chunks.push((line, self.saw_banner));
                chunks.push((std::mem::take(&mut self.pending), false));
                return chunks;
            }
        }
        let plain = strip_terminal_ansi(&self.pending);
        let trimmed = plain.trim();
        let partial_banner = [
            "🌊", "↪", "💬", "🧠", "📚", "✍", "🔎", "⚖", "🔧", "🔀", "nio",
        ]
        .iter()
        .any(|prefix| trimmed.to_lowercase().starts_with(prefix));
        if !trimmed.is_empty() && (finish || !partial_banner) {
            if is_stage_banner(trimmed) {
                self.saw_banner = true;
            } else {
                self.answer_started = true;
            }
            chunks.push((
                std::mem::take(&mut self.pending),
                self.answer_started && self.saw_banner,
            ));
        }
        chunks
    }
}

fn render_lines_flicker_free(
    stdout: &mut io::Stdout,
    screen: &mut InputRenderState,
    lines: &[String],
    target_cursor: Option<(u16, u16)>,
) -> Result<(), String> {
    let mut buf = Vec::<u8>::from(*b"\x1b[?2026h");
    queue!(buf, Hide).map_err(|e| e.to_string())?;
    if screen.rows > 0 {
        if screen.cursor_row > 0 {
            queue!(buf, MoveUp(screen.cursor_row))
                .map_err(|e| format!("positioning input for redraw: {e}"))?;
        }
        queue!(buf, MoveToColumn(0)).map_err(|e| format!("positioning input for redraw: {e}"))?;
    }
    for (index, line) in lines.iter().enumerate() {
        if index > 0 {
            write!(buf, "\r\n").map_err(|e| e.to_string())?;
        }
        write!(buf, "{line}").map_err(|e| e.to_string())?;
        queue!(buf, Clear(ClearType::UntilNewLine)).map_err(|e| e.to_string())?;
    }
    if screen.rows as usize > lines.len() {
        write!(buf, "\r\n").map_err(|e| e.to_string())?;
        queue!(buf, Clear(ClearType::FromCursorDown)).map_err(|e| e.to_string())?;
        queue!(buf, MoveUp(1)).map_err(|e| e.to_string())?;
    }
    let end_row = lines.len().saturating_sub(1) as u16;
    let (c_row, c_col) = target_cursor.unwrap_or((end_row, 0));
    let c_row = c_row.min(end_row);
    if end_row > c_row {
        queue!(buf, MoveUp(end_row - c_row)).map_err(|e| e.to_string())?;
    }
    queue!(buf, MoveToColumn(c_col)).map_err(|e| e.to_string())?;
    if target_cursor.is_some() {
        queue!(buf, Show).map_err(|e| e.to_string())?;
    } else {
        queue!(buf, Hide).map_err(|e| e.to_string())?;
    }
    buf.extend_from_slice(b"\x1b[?2026l");
    stdout.write_all(&buf).map_err(|e| e.to_string())?;
    stdout.flush().map_err(|e| e.to_string())?;
    *screen = InputRenderState {
        rows: lines.len() as u16,
        end_row,
        end_column: lines
            .last()
            .map(|row| terminal_text_width(row) as u16)
            .unwrap_or(0),
        cursor_row: c_row,
        cursor_column: c_col,
    };
    Ok(())
}

impl Live {
    fn commit(&mut self, text: &str) -> Result<(), String> {
        let mut stdout = io::stdout();
        clear_input_region(&mut stdout, &mut self.screen)?;
        write!(
            stdout,
            "{}",
            text.replace("\r\n", "\n").replace('\n', "\r\n")
        )
        .map_err(|e| e.to_string())?;
        stdout.flush().map_err(|e| e.to_string())
    }
    fn append_formatted(&mut self, text: &str, finish: bool) -> Result<(), String> {
        for (text, new_answer) in self.boundary.push(text, finish) {
            if text.is_empty() {
                continue;
            }
            if new_answer && self.block_output_started {
                let pending = std::mem::take(&mut self.pending);
                let trimmed = pending.trim_end();
                if trimmed.is_empty() {
                    self.commit("\r\n")?;
                } else {
                    self.commit(&format!("{trimmed}\r\n\r\n"))?;
                }
                self.block_output_started = false;
                self.needs_prefix_newline = false;
            }
            if !self.block_output_started {
                if self.needs_prefix_newline {
                    self.pending.push_str("\r\n");
                    self.needs_prefix_newline = false;
                }
                self.pending.push_str(ASSISTANT_PREFIX);
                self.block_output_started = true;
            }
            let plain = strip_terminal_ansi(&text);
            if self.boundary.answer_started {
                self.response_started = true;
                self.thinking = false;
            } else if plain.lines().any(is_stage_banner) {
                self.thinking = true;
                self.status = "Thinking".into();
                self.status_started = Instant::now();
            }
            self.pending.push_str(
                &String::from_utf8(indent_response_lines(&text, "\r\n")).unwrap_or_default(),
            );
            if let Some(end) = self.pending.rfind('\n') {
                let complete: String = self.pending.drain(..=end).collect();
                self.commit(&complete)?;
            }
        }
        Ok(())
    }
    fn flush_partial(&mut self, blank_line_after: bool) -> Result<(), String> {
        let tail = self
            .formatter
            .take()
            .map(|mut formatter| formatter.finish())
            .unwrap_or_default();
        self.append_formatted(&tail, true)?;
        if !self.pending.is_empty() {
            let pending = std::mem::take(&mut self.pending);
            let trimmed = pending.trim_end_matches(['\r', '\n', ' ']);
            if !trimmed.is_empty() {
                let fixed = fix_trailing_colon(trimmed);
                let suffix = if blank_line_after { "\r\n\r\n" } else { "\r\n" };
                self.commit(&format!("{fixed}{suffix}"))?;
            }
        }
        self.needs_prefix_newline = true;
        self.block_output_started = false;
        self.boundary = AnswerBoundary::default();
        Ok(())
    }
    fn stream(&mut self, text: &str) -> Result<(), String> {
        let formatted = self
            .formatter
            .get_or_insert_with(|| {
                let mut fmt = MarkdownFormatter::new(true);
                let width = terminal::size().map(|(w, _)| w as usize).unwrap_or(80);
                fmt.wrap_width = width.saturating_sub(RESPONSE_INDENT_WIDTH + 2).max(20);
                fmt
            })
            .push(text);
        self.append_formatted(&formatted, false)
    }
    fn finish_thinking(&mut self) -> Result<(), String> {
        if self.thinking_started {
            self.thinking_started = false;
            if !self.thinking_pending.is_empty() {
                let tail = std::mem::take(&mut self.thinking_pending);
                let trimmed = tail.trim_end();
                if !trimmed.is_empty() {
                    let formatted = format!(
                        "\x1b[2m{}\x1b[0m\r\n",
                        trimmed.replace("\r\n", "\n").replace('\n', "\r\n")
                    );
                    self.commit(&formatted)?;
                }
            }
            self.commit("\x1b[2m✔ Thought completed\x1b[0m\r\n\r\n")?;
        }
        Ok(())
    }
    fn stream_thinking(&mut self, text: &str) -> Result<(), String> {
        if text.is_empty() {
            return Ok(());
        }
        if self.formatter.is_some() {
            self.flush_partial(true)?;
        }
        if !self.thinking_started {
            self.thinking_started = true;
            self.commit("\x1b[2m💭 Thinking:\x1b[0m\r\n")?;
        }
        self.thinking_pending.push_str(text);

        while let Some(pos) = self.thinking_pending.find('\n') {
            let complete: String = self.thinking_pending.drain(..=pos).collect();
            let formatted = format!(
                "\x1b[2m{}\x1b[0m",
                complete.replace("\r\n", "\n").replace('\n', "\r\n")
            );
            self.commit(&formatted)?;
        }

        let width = terminal::size()
            .map(|(w, _)| w as usize)
            .unwrap_or(80)
            .saturating_sub(4)
            .max(20);
        while self.thinking_pending.len() > width {
            if let Some(space_pos) = self.thinking_pending[..width].rfind(' ') {
                let line: String = self.thinking_pending.drain(..space_pos).collect();
                if !self.thinking_pending.is_empty() && self.thinking_pending.starts_with(' ') {
                    self.thinking_pending.remove(0);
                }
                let formatted = format!("\x1b[2m{}\x1b[0m\r\n", line.trim_end());
                self.commit(&formatted)?;
            } else {
                break;
            }
        }

        let clean = text.trim();
        if !clean.is_empty() {
            let last = clean.lines().last().unwrap_or(clean).trim();
            if !last.is_empty() {
                let snippet: String = last.chars().take(45).collect();
                self.status = format!("Thinking: {snippet}");
            }
        }
        self.thinking = true;
        Ok(())
    }
    fn draw(&mut self) -> Result<(), String> {
        let (width, height) = terminal::size().unwrap_or((80, 24));
        let width = width as usize;
        let messages = snapshot();
        self.selected = self.selected.min(messages.len().saturating_sub(1));
        let mut lines = Vec::new();
        if self.thinking_started && !self.thinking_pending.trim().is_empty() {
            lines.push(clip_terminal_text(
                &format!("\x1b[2m{}\x1b[0m", self.thinking_pending.trim_end()),
                width.saturating_sub(1),
            ));
        }
        if !self.response_started || self.thinking {
            lines.push(String::new());
            let frames = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
            let frame =
                frames[(self.status_started.elapsed().as_millis() / 80) as usize % frames.len()];
            lines.push(clip_terminal_text(
                &format!(
                    "\x1b[36m{frame}\x1b[0m {} \x1b[2m({}s)\x1b[0m",
                    self.status,
                    self.status_started.elapsed().as_secs()
                ),
                width.saturating_sub(1),
            ));
        }
        self.last_frame = Instant::now();
        if let Some(approval) = &self.approval {
            lines.clear();
            if approval.details_visible
                && let Some(details) = &approval.details
            {
                lines.extend(
                    wrap_saved_message(details, width.saturating_sub(2))
                        .into_iter()
                        .take(4)
                        .map(|line| clip_terminal_text(&line, width.saturating_sub(1))),
                );
                lines.push(String::new());
            }
            let choices = [
                format!(
                    " {}  Yes · Approve this action",
                    if approval.selected_yes {
                        "\x1b[1;36m›\x1b[0m"
                    } else {
                        " "
                    }
                ),
                format!(
                    " {}  No · Decline",
                    if approval.selected_yes {
                        " "
                    } else {
                        "\x1b[1;36m›\x1b[0m"
                    }
                ),
            ];
            let selected = if approval.selected_yes { 0 } else { 1 };
            let rendered = render_inline_menu(
                &format!("Approve · {}", approval.action),
                &choices,
                selected,
                if approval.details.is_some() {
                    if approval.details_visible {
                        "↑/↓ choose · Enter confirm · y/n shortcut · d hide details · Esc cancel"
                    } else {
                        "↑/↓ choose · Enter confirm · y/n shortcut · d show details · Esc cancel"
                    }
                } else {
                    "↑/↓ choose · Enter confirm · y/n shortcut · Esc cancel"
                },
                width,
                height as usize,
                78,
            );
            lines.extend(rendered.split("\r\n").map(str::to_string));
            let excess = lines.len().saturating_sub(height.max(1) as usize);
            lines.drain(..excess);
            let mut stdout = io::stdout();
            return render_lines_flicker_free(&mut stdout, &mut self.screen, &lines, None);
        }
        if self.queue_open {
            let rendered = render_inline_menu(
                &format!(
                    "Queue · {}",
                    if QUEUE_PAUSED.load(Ordering::SeqCst) {
                        "paused"
                    } else {
                        "running"
                    }
                ),
                &rows(&messages, self.selected),
                self.selected,
                "↑/↓ select · Enter/e edit · Delete/d remove · p pause/resume · Esc close",
                width,
                (height as usize / 2).max(4),
                78,
            );
            lines.extend(rendered.split("\r\n").map(str::to_string));
        } else {
            let suggestions = command_suggestions(&self.draft.input);
            if !suggestions.is_empty() {
                self.palette_selected = self.palette_selected.min(suggestions.len() - 1);
                let items = suggestions
                    .iter()
                    .enumerate()
                    .map(|(index, command)| {
                        format!(
                            "{} {command}",
                            if index == self.palette_selected {
                                "› ✓"
                            } else {
                                "   "
                            }
                        )
                    })
                    .collect::<Vec<_>>();
                lines.extend(
                    render_inline_menu(
                        "Commands",
                        &items,
                        self.palette_selected,
                        "↑/↓ select · Tab complete · Enter run",
                        width,
                        (height as usize / 3).max(4),
                        78,
                    )
                    .split("\r\n")
                    .map(str::to_string),
                );
            }
        }
        lines.push(String::new());
        lines.push(clip_terminal_text(
            &format!(
                "\x1b[2mQueued {} · Enter queues · F2 / :queue list\x1b[0m",
                messages.len()
            ),
            width.saturating_sub(1),
        ));
        let prompt = if self.editing.is_some() {
            "🤖 edit> "
        } else {
            "🤖 queue> "
        };
        let colored_prompt = if self.editing.is_some() {
            "\x1b[1;35m🤖 edit>\x1b[0m "
        } else {
            "\x1b[1;36m🤖 queue>\x1b[0m "
        };
        let (mut input, _, positions) = render_input_text(prompt, &self.draft.input, width);
        input = input.replacen(prompt, colored_prompt, 1);
        let position = positions.get(self.draft.cursor).copied().unwrap_or((0, 0));
        let input_rows = input.split("\r\n").collect::<Vec<_>>();
        let first = usize::from(position.0).saturating_sub(2);
        let cursor_row = lines.len() + usize::from(position.0).saturating_sub(first);
        lines.extend(
            input_rows
                .iter()
                .skip(first)
                .take(3)
                .map(|row| row.to_string()),
        );
        // Keep the editable region inside the viewport so rewinding never
        // removes committed scrollback on small terminals.
        let excess = lines.len().saturating_sub(height.max(1) as usize);
        lines.drain(..excess);
        let cursor_row = cursor_row.saturating_sub(excess);
        let mut stdout = io::stdout();
        let end_row = lines.len().saturating_sub(1) as u16;
        let c_row = (cursor_row as u16).min(end_row);
        render_lines_flicker_free(
            &mut stdout,
            &mut self.screen,
            &lines,
            Some((c_row, position.1)),
        )
    }
    fn close_queue(&mut self) {
        self.queue_open = false;
        if let Some(draft) = self.saved_draft.take() {
            self.draft = draft;
        }
        self.editing = None;
    }
    fn open_queue(&mut self) {
        self.queue_open = true;
        self.selected = 0;
    }
    fn key(&mut self, key: event::KeyEvent, worker: &Worker) -> Result<(), String> {
        if key.kind == KeyEventKind::Release {
            return Ok(());
        }
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            worker.cancel.store(true, Ordering::SeqCst);
            let _ = worker.approve.send(false);
            self.approval = None;
            QUEUE_PAUSED.store(true, Ordering::SeqCst);
            self.status = "Stopping; queue preserved".into();
            return Ok(());
        }
        if let Some(approval) = &mut self.approval {
            let answer = match key.code {
                KeyCode::Up | KeyCode::Down | KeyCode::Left | KeyCode::Right | KeyCode::Tab => {
                    approval.selected_yes = !approval.selected_yes;
                    None
                }
                KeyCode::Enter => Some(approval.selected_yes),
                KeyCode::Char('y' | 'Y') => Some(true),
                KeyCode::Char('n' | 'N') | KeyCode::Esc => Some(false),
                KeyCode::Char('d' | 'D') => {
                    approval.details_visible = !approval.details_visible;
                    None
                }
                _ => None,
            };
            if let Some(approved) = answer {
                let _ = worker.approve.send(approved);
                self.approval = None;
            }
            return Ok(());
        }
        if self.queue_open && self.editing.is_none() {
            let messages = snapshot();
            match key.code {
                KeyCode::Up => self.selected = self.selected.saturating_sub(1),
                KeyCode::Down => {
                    self.selected = (self.selected + 1).min(messages.len().saturating_sub(1))
                }
                KeyCode::Delete | KeyCode::Char('d') => remove(self.selected),
                KeyCode::Char('p') => {
                    QUEUE_PAUSED.fetch_xor(true, Ordering::SeqCst);
                }
                KeyCode::Enter | KeyCode::Char('e') if !messages.is_empty() => {
                    self.saved_draft = Some(std::mem::take(&mut self.draft));
                    self.draft.input = messages[self.selected].clone();
                    self.draft.cursor = self.draft.input.chars().count();
                    self.editing = Some(self.selected);
                }
                KeyCode::Esc | KeyCode::F(2) => self.close_queue(),
                _ => {}
            }
            return Ok(());
        }
        match key.code {
            KeyCode::F(2) => {
                if self.queue_open {
                    self.close_queue();
                } else {
                    self.open_queue();
                }
            }
            KeyCode::Esc => {
                if self.editing.is_some() {
                    self.close_queue();
                } else {
                    self.draft = Draft::default();
                }
            }
            KeyCode::Left => {
                self.draft.cursor = self.draft.pastes.snap_cursor(
                    &self.draft.input,
                    self.draft.cursor.saturating_sub(1),
                    false,
                )
            }
            KeyCode::Right => {
                self.draft.cursor = self.draft.pastes.snap_cursor(
                    &self.draft.input,
                    (self.draft.cursor + 1).min(self.draft.input.chars().count()),
                    true,
                )
            }
            KeyCode::Home => self.draft.cursor = 0,
            KeyCode::End => self.draft.cursor = self.draft.input.chars().count(),
            KeyCode::Backspace => {
                self.draft
                    .pastes
                    .delete(&mut self.draft.input, &mut self.draft.cursor, true)
            }
            KeyCode::Delete => {
                self.draft
                    .pastes
                    .delete(&mut self.draft.input, &mut self.draft.cursor, false)
            }
            KeyCode::Up if !command_suggestions(&self.draft.input).is_empty() => {
                self.palette_selected = self.palette_selected.saturating_sub(1)
            }
            KeyCode::Down if !command_suggestions(&self.draft.input).is_empty() => {
                self.palette_selected = (self.palette_selected + 1)
                    .min(command_suggestions(&self.draft.input).len() - 1)
            }
            KeyCode::Tab => {
                if let Some(command) =
                    command_suggestions(&self.draft.input).get(self.palette_selected)
                {
                    self.draft.input = command.to_string();
                    self.draft.cursor = self.draft.input.chars().count();
                }
            }
            KeyCode::Enter
                if key
                    .modifiers
                    .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) =>
            {
                insert_text_at_cursor(&mut self.draft.input, &mut self.draft.cursor, "\n")
            }
            KeyCode::Enter => {
                let mut text = self.draft.pastes.expand(&self.draft.input);
                let suggestions = command_suggestions(&text);
                if self.editing.is_none()
                    && !suggestions.is_empty()
                    && !COMMANDS.iter().any(|(command, _)| *command == text)
                {
                    text =
                        suggestions[self.palette_selected.min(suggestions.len() - 1)].to_string();
                }
                let normalized = text
                    .trim()
                    .strip_prefix('/')
                    .map(|text| format!(":{text}"))
                    .unwrap_or_else(|| text.trim().to_string());
                if let Some(index) = self.editing {
                    replace(index, text)?;
                    self.close_queue();
                    self.status = "Queued message updated".into();
                } else if normalized == ":queue" || normalized == ":queue list" {
                    self.draft = Draft::default();
                    self.open_queue();
                } else if normalized == ":stop" {
                    worker.cancel.store(true, Ordering::SeqCst);
                    let _ = worker.approve.send(false);
                    QUEUE_PAUSED.store(true, Ordering::SeqCst);
                    self.draft = Draft::default();
                } else if normalized.starts_with(":queue ") {
                    self.clear()?;
                    queue_command(&normalized)?;
                    self.draft = Draft::default();
                } else if !text.trim().is_empty() {
                    self.clear()?;
                    enqueue_message(text)?;
                    self.draft = Draft::default();
                    self.status = "Working · message queued".into();
                }
                self.palette_selected = 0;
            }
            KeyCode::Char(character) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                insert_text_at_cursor(
                    &mut self.draft.input,
                    &mut self.draft.cursor,
                    &character.to_string(),
                );
                self.palette_selected = 0;
            }
            _ => {}
        }
        Ok(())
    }
    fn clear(&mut self) -> Result<(), String> {
        clear_input_region(&mut io::stdout(), &mut self.screen)
    }
}

pub async fn run(
    options: &Options,
    model: &str,
    prompt: &str,
    history: &mut Vec<Value>,
    resume: bool,
) -> Result<Vec<String>, String> {
    let started = Instant::now();
    let mut options = options.clone();
    options.command = "inline-worker".into();
    options.json_output = true;
    options.auto_approve |= load_user_config()?.auto_approve_actions.unwrap_or(false);
    let followups = load_user_config()?.follow_up_suggestions.unwrap_or(false);
    let model = model.to_string();
    let prompt = prompt.to_string();
    let mut saved_history = history.clone();
    let (sender, receiver) = mpsc::channel();
    let (approve, approvals) = mpsc::channel();
    let (answer, answers) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let cancelled = cancel.clone();
    let thread = thread::spawn(move || {
        tui::configure_worker(sender.clone(), approvals, answers, cancelled);
        let result = match tokio::runtime::Runtime::new() {
            Ok(runtime) => runtime.block_on(async {
                run_agent_turn_with_resume(&options, &model, &prompt, &mut saved_history, resume)
                    .await?;
                if followups {
                    Ok(generate_followup_suggestions(&options, &model, &saved_history).await)
                } else {
                    Ok(Vec::new())
                }
            }),
            Err(error) => Err(error.to_string()),
        };
        let (suggestions, error) = match result {
            Ok(suggestions) => (suggestions, None),
            Err(error) => (Vec::new(), Some(error)),
        };
        let _=sender.send(json!({"type":"inline_complete","history":saved_history,"suggestions":suggestions,"error":error}));
    });
    let worker = Worker {
        cancel,
        approve,
        answer,
        thread: Some(thread),
    };
    let mut guard = RawModeGuard::acquire()?;
    let _ = execute!(io::stdout(), EnableBracketedPaste);
    let mut live = Live {
        draft: DRAFT
            .lock()
            .ok()
            .and_then(|mut draft| draft.take())
            .unwrap_or_default(),
        saved_draft: None,
        editing: None,
        queue_open: false,
        selected: 0,
        palette_selected: 0,
        status: "Thinking".into(),
        status_started: Instant::now(),
        response_started: false,
        thinking: true,
        thinking_started: false,
        thinking_pending: String::new(),
        last_frame: Instant::now(),
        pending: String::new(),
        formatter: None,
        screen: InputRenderState::default(),
        approval: None,
        needs_prefix_newline: false,
        block_output_started: false,
        boundary: AnswerBoundary::default(),
    };
    write!(io::stdout(), "\r\n").map_err(|e| e.to_string())?;
    live.draw()?;
    let mut complete = None;
    let mut elapsed = Duration::ZERO;
    loop {
        let mut dirty = false;
        for event in receiver.try_iter() {
            dirty = true;
            match event["type"].as_str() {
                Some("text") => {
                    live.finish_thinking()?;
                    live.stream(event["part"]["text"].as_str().unwrap_or_default())?;
                }
                Some("thinking") => {
                    live.stream_thinking(event["part"]["text"].as_str().unwrap_or_default())?;
                }
                Some("reasoning") => {
                    let text = event["part"]["text"].as_str().unwrap_or("Working");
                    let (kind, message) = text.split_once(": ").unwrap_or(("working", text));
                    if kind == "thinking" && message != "Thinking" && message != "Thinking…" {
                        live.stream_thinking(message)?;
                    } else {
                        let status = if matches!(kind, "thinking" | "exploring" | "working") {
                            message.to_string()
                        } else {
                            format!("[{kind}] {message}")
                        };
                        if live.status != status {
                            live.status = status;
                            live.status_started = Instant::now();
                        }
                        live.thinking = true;
                    }
                }
                Some("status") => {
                    let message = event["message"].as_str().unwrap_or("Working").to_string();
                    if message.to_ascii_lowercase().contains("thinking") {
                        live.thinking = true;
                    }
                    live.status = message;
                }
                Some("tool_use") => {
                    live.finish_thinking()?;
                    let part = &event["part"];
                    let state = part["state"]["status"].as_str().unwrap_or_default();
                    if matches!(state, "completed" | "error") {
                        live.flush_partial(true)?;
                        let title = part["state"]["title"].as_str().unwrap_or("tool");
                        if title.trim() == "ask_user" || title.trim() == "request_build_mode" {
                            continue;
                        }
                        let output = part["state"]["output"].as_str().unwrap_or_default();
                        if output.starts_with("Edited ") && output.contains("diff --git") {
                            if let Ok(mut cache) = LAST_EDIT_DETAILS.lock() {
                                *cache = Some(output.into());
                            }
                            live.commit(&compact_edit_view(
                                output,
                                terminal::size()
                                    .map(|(width, _)| width as usize)
                                    .unwrap_or(80),
                            ))?;
                            live.needs_prefix_newline = true;
                        } else {
                            live.commit(&format!(
                                "{} {title} \x1b[2m({:.1}s)\x1b[0m{}\r\n",
                                if state == "error" {
                                    "\x1b[31m✖\x1b[0m"
                                } else {
                                    "\x1b[32m✔\x1b[0m"
                                },
                                part["state"]["duration"].as_f64().unwrap_or(0.0),
                                if state == "error"
                                    || output.starts_with("No changes")
                                    || output.starts_with("Updated ")
                                {
                                    format!(
                                        " — {}",
                                        truncate(output.lines().next().unwrap_or_default(), 200)
                                    )
                                } else {
                                    String::new()
                                }
                            ))?;
                            live.needs_prefix_newline = true;
                        }
                    }
                }
                Some("approval") => {
                    live.flush_partial(true)?;
                    let details = event["preview"].as_str().map(str::to_string);
                    live.approval = Some(ApprovalPrompt {
                        action: event["action"].as_str().unwrap_or("action").into(),
                        details_visible: details.is_some(),
                        details,
                        selected_yes: false,
                    });
                }
                Some("question") => {
                    live.flush_partial(true)?;
                    live.clear()?;
                    guard.release();
                    let answer_result = interactive_question(&event["arguments"]);
                    let _ = worker
                        .answer
                        .send(answer_result.as_ref().ok().cloned().flatten());
                    guard = RawModeGuard::acquire()?;
                    answer_result?;
                    live.draw()?;
                }
                Some("inline_complete") => {
                    live.finish_thinking()?;
                    elapsed = started.elapsed();
                    *history = event["history"].as_array().cloned().unwrap_or_default();
                    live.flush_partial(false)?;
                    let error = event["error"].as_str().map(str::to_string);
                    let suggestions = event["suggestions"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|value| value.as_str().map(str::to_string))
                        .collect();
                    complete = Some(if let Some(error) = error {
                        Err(error)
                    } else {
                        Ok(suggestions)
                    });
                    live.status = "Finished · close Queue to continue".into();
                    live.response_started = false;
                }
                _ => {}
            }
        }
        if complete.is_some() && !live.queue_open {
            break;
        }
        if dirty || (complete.is_none() && live.last_frame.elapsed() >= Duration::from_millis(80)) {
            live.draw()?;
        }
        if !event::poll(Duration::from_millis(40)).map_err(|e| e.to_string())? {
            continue;
        }
        match event::read().map_err(|e| e.to_string())? {
            Event::Key(key) => {
                if let Err(error) = live.key(key, &worker) {
                    live.status = error;
                }
            }
            Event::Paste(text) => {
                if !live.queue_open || live.editing.is_some() {
                    live.draft
                        .pastes
                        .insert(&mut live.draft.input, &mut live.draft.cursor, &text);
                }
            }
            Event::Resize(_, _) => {}
            _ => continue,
        }
        live.draw()?;
    }
    live.clear()?;
    if !live.draft.input.is_empty()
        && let Ok(mut draft) = DRAFT.lock()
    {
        *draft = Some(std::mem::take(&mut live.draft));
    }
    let _ = execute!(io::stdout(), DisableBracketedPaste);
    guard.release();
    drop(worker);
    if complete.as_ref().is_some_and(Result::is_ok) {
        println!("\n✓ Finished ({:.1}s)", elapsed.as_secs_f32());
    }
    complete.unwrap()
}

#[cfg(test)]
mod response_boundary_tests {
    use super::*;
    #[test]
    fn progress_and_answer_split_even_in_one_chunk() {
        let mut boundary = AnswerBoundary::default();
        let chunks = boundary.push("🌊 NioFlow · Planning\n↪ Helm skipped (--no-helm)\n↪ 💬 NioEcho · Answering\nHey there!", false);
        assert_eq!(chunks.iter().filter(|(_, new)| *new).count(), 1);
        assert!(
            chunks
                .iter()
                .any(|(text, new)| *new && text == "Hey there!")
        );
        assert!(boundary.answer_started);
    }
    #[test]
    fn split_banner_chunks_do_not_start_the_answer() {
        let mut boundary = AnswerBoundary::default();
        for part in [
            "🌊 Nio",
            "Flow · Plan",
            "ning\n",
            "↪ Helm skip",
            "ped (--no-helm)\n",
        ] {
            assert!(boundary.push(part, false).iter().all(|(_, new)| !new));
            assert!(!boundary.answer_started);
        }
        assert!(boundary.push("Hello", false).iter().any(|(_, new)| *new));
        assert_eq!(
            boundary.push(" again", false),
            vec![(" again".into(), false)]
        );
    }
    #[test]
    fn answers_mentioning_profiles_are_not_progress_banners() {
        assert!(!is_stage_banner("NioFlow plans your task."));
        assert!(!is_stage_banner("The fallback: retries another model."));
        let mut boundary = AnswerBoundary::default();
        boundary.push("🌊 NioFlow · Planning\n", false);
        assert!(
            boundary
                .push("NioFlow plans your task.\n", false)
                .iter()
                .any(|(_, new)| *new)
        );
    }
    #[test]
    fn ordinary_answers_do_not_get_a_second_label() {
        let mut boundary = AnswerBoundary::default();
        assert_eq!(boundary.push("Hello", false), vec![("Hello".into(), false)]);
        let mut boundary = AnswerBoundary::default();
        boundary.push("🌊 NioFlow · Planning", false);
        assert!(!boundary.answer_started);
        assert!(boundary.push("", true).iter().all(|(_, new)| !new));
    }
}
