//! Interactive terminal client for a session tree: renders the crew stream
//! over SSE in a TUI (the root's chat, the crew, tasks, files, and each
//! member's thread, with an input box pinned under them), reads a session's
//! events while its Log or the console shows, and sends the user's input to
//! the root over the session API.

use std::borrow::Cow;
use std::io;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Context;
use bosun_agent::sse::SseError;
use bosun_agent::sse::SseEvent;
use bosun_agent::sse::sse_stream;
use bosun_common::crew::CrewFrame;
use bosun_common::crew::CrewView;
use bosun_common::crew::Member;
use bosun_common::crew::MemberState;
use bosun_common::crew::USER_REJECTED_TEXT;
use bosun_common::session::ActivityPhase;
use bosun_common::session::Block;
use bosun_common::session::ChildEventKind;
use bosun_common::session::Event;
use bosun_common::session::EventFrame;
use bosun_common::session::LiveDelta;
use bosun_common::session::Permission;
use bosun_common::session::Role;
use bosun_common::session::SessionEventsFrame;
use bosun_common::types::error_message;
use bosun_control::api::PersonaSummary;
use chrono::FixedOffset;
use chrono::Local;
use chrono::Offset;
use chrono::TimeZone;
use chrono::Utc;
use crossterm::event;
use crossterm::event::DisableBracketedPaste;
use crossterm::event::EnableBracketedPaste;
use crossterm::event::Event as TermEvent;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyEventKind;
use crossterm::event::KeyModifiers;
use crossterm::execute;
use crossterm::terminal;
use crossterm::terminal::EnterAlternateScreen;
use crossterm::terminal::LeaveAlternateScreen;
use futures_util::FutureExt;
use futures_util::StreamExt;
use futures_util::future::BoxFuture;
use futures_util::stream::BoxStream;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::Constraint;
use ratatui::layout::Direction;
use ratatui::layout::Layout;
use ratatui::style::Color;
use ratatui::style::Modifier;
use ratatui::style::Style;
use ratatui::text::Line as TuiLine;
use ratatui::text::Span;
use ratatui::widgets::Block as TuiBlock;
use ratatui::widgets::Borders;
use ratatui::widgets::Clear;
use ratatui::widgets::List;
use ratatui::widgets::ListState;
use ratatui::widgets::Paragraph;
use ratatui::widgets::Wrap;
use serde_json::Value;
use tokio::sync::mpsc;

use crate::crew;
use crate::crew_state::CrewState;
use crate::markdown::DiagramCache;
use crate::markdown::markdown_rows;

/// How long to wait before reconnecting after the event stream ends.
const RECONNECT_DELAY: Duration = Duration::from_secs(1);
/// How often the status line redraws so the lead's elapsed counter advances
/// without a stream or input event, and how soon a Log whose events stream
/// failed tries again.
const TICK_INTERVAL: Duration = Duration::from_secs(1);
/// How long a tool call's inline args or result may render before it is cut.
/// The TUI row is final — there is no click to expand — so the cap is generous.
/// The web pane clips its result preview at `TOOL_RESULT_PREVIEW` (400) instead,
/// because the full text is one click away there.
const MAX_INLINE_CHARS: usize = 1000;
/// The width of a transcript row's time gutter: `HH:MM:SS` and the space
/// that separates it from the row's own prefix.
const TIME_GUTTER_WIDTH: usize = 9;
/// The clock a gutter renders: 24-hour, zero-padded.
const CLOCK_FORMAT: &str = "%H:%M:%S";
/// The gutter a row leads with when it has no time to show: blanks as wide as
/// a time, so the rows wrapped under an entry keep one text column. It is
/// written out because a const cannot repeat `TIME_GUTTER_WIDTH` spaces.
const BLANK_GUTTER: &str = "         ";
/// Transcript rows kept in memory; the oldest rows scroll away.
const MAX_LINES: usize = 5000;
/// Activity rows kept in client state; the oldest drop when the cap is hit.
/// The durable store holds the full record.
const MAX_ACTIVITIES: usize = 5000;
/// How long one client POST may take before the terminal gives up on it.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum characters the input line may hold.
const MAX_INPUT_CHARS: usize = 10_000;
/// Submitted messages kept for arrow-key recall.
const MAX_HISTORY: usize = 200;
/// From this many columns the Tasks and Files views sit in a column beside
/// the main view, and the view keys switch only Chat, Crew and Log.
const WIDE_COLUMNS: u16 = 140;

/// The views of an open tree. Chat to Files and the picked member's Log are
/// on the keys 1 to 5; a member's Thread opens from Crew.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Chat,
    Crew,
    Tasks,
    Files,
    /// The picked member's thread.
    Thread,
    /// The picked member's transcript.
    Log,
}

impl View {
    /// The views on the keys 1 to 5, in key order.
    const KEYED: [View; 5] = [View::Chat, View::Crew, View::Tasks, View::Files, View::Log];

    fn name(self) -> &'static str {
        match self {
            View::Chat => "Chat",
            View::Crew => "Crew",
            View::Tasks => "Tasks",
            View::Files => "Files",
            View::Thread => "Thread",
            View::Log => "Log",
        }
    }

    /// Tasks and Files move into the side column when the terminal is wide.
    fn in_side_column(self) -> bool {
        matches!(self, View::Tasks | View::Files)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineKind {
    User,
    Assistant,
    ToolCall,
    ToolResult,
    Ask,
    /// The durable note a rejected question leaves: a user action, not a
    /// typed message.
    Rejected,
    /// The model's thinking. Dim, because it is working-out rather than
    /// something the session said.
    Reasoning,
    Summary,
    /// The record of a context clear: a divider like a summary, because it
    /// marks a break in the transcript rather than something anyone said.
    ContextCleared,
    /// How full the context was when a completion finished. Centred and dim:
    /// the session's own accounting, not something it said.
    ContextSize,
    ChildEvent,
    ModelCall,
    Status,
}

/// One row of the transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub kind: LineKind,
    pub text: String,
    /// The append time of the durable event this line came from, in unix
    /// milliseconds UTC. None for a line no event carries — a local note, or
    /// an event the store wrote before it stamped events.
    pub at_ms: Option<u64>,
}

/// One loop-activity phase of a session's events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityRecord {
    pub at_ms: u64,
    pub phase: ActivityPhase,
}

/// The Log of one session: its transcript and its loop's activity, read from
/// the session's events while the Log or the console shows them.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionLog {
    pub id: String,
    pub lines: Vec<Line>,
    /// The seq of the newest event applied, so a reconnect resumes after it.
    pub last_seq: i64,
    pub pending_delta: Option<String>,
    /// The loop-activity phases, for the debug console. Activity never enters
    /// the transcript.
    pub activities: Vec<ActivityRecord>,
}

impl SessionLog {
    pub fn new(id: &str) -> Self {
        Self {
            id: id.to_string(),
            lines: Vec::new(),
            last_seq: 0,
            pending_delta: None,
            activities: Vec::new(),
        }
    }

    /// Applies one durable event from the stream. Events at or below the last
    /// applied seq are a replay and are skipped. Returns true when the event
    /// was applied.
    pub fn apply_event(&mut self, seq: i64, event: &Event) -> bool {
        if seq <= self.last_seq {
            return false;
        }
        self.last_seq = seq;
        if let Event::Activity { at_ms, phase } = event {
            self.push_activity(ActivityRecord {
                at_ms: *at_ms,
                phase: phase.clone(),
            });
        }
        if matches!(
            event,
            Event::Message { message, .. } if matches!(message.block, Block::Text { .. })
        ) {
            // The durable text is the turn's final text; it supersedes the
            // streaming delta that led up to it.
            self.pending_delta = None;
        }
        if matches!(event, Event::State { .. }) {
            // A state change marks the end of one turn and the start of the
            // next, so any streaming text from the prior turn is stale.
            self.pending_delta = None;
        }
        for line in event_lines(event) {
            self.push_line(line);
        }
        true
    }

    /// Appends a live text delta to the pending line.
    pub fn apply_delta(&mut self, text: &str) {
        match &mut self.pending_delta {
            Some(pending) => pending.push_str(text),
            None => self.pending_delta = Some(text.to_string()),
        }
    }

    fn push_line(&mut self, line: Line) {
        // A routed answer replays the resolved ask right after the ask line
        // the user was shown; that line is already on screen, so an ask line
        // that repeats the last one is skipped rather than duplicated. The
        // replay is a later append, so the repeat is matched on its kind and
        // text, not on its time.
        if line.kind == LineKind::Ask
            && let Some(last) = self.lines.last()
            && last.kind == LineKind::Ask
            && last.text == line.text
        {
            return;
        }
        if self.lines.len() >= MAX_LINES {
            self.lines.remove(0);
        }
        self.lines.push(line);
    }

    fn push_activity(&mut self, activity: ActivityRecord) {
        if self.activities.len() >= MAX_ACTIVITIES {
            self.activities.remove(0);
        }
        self.activities.push(activity);
    }
}

/// The client's view of a tree: the crew the crew stream gives, the Log of
/// the session it follows, and the input line.
#[derive(Debug, Clone, PartialEq)]
pub struct ClientState {
    pub input: String,
    pub crew: CrewState,
    /// The Log of the session whose events are open, while one is.
    pub log: Option<SessionLog>,
    /// The client's own notes, such as a failed request, each stamped when it
    /// was made. The root's Log draws them among its rows.
    notes: Vec<Line>,
    /// Rendered diagrams, held between redraws because a draw renders every
    /// line again and one diagram costs milliseconds.
    diagram_cache: DiagramCache,
}

impl ClientState {
    pub fn new(crew: CrewState) -> Self {
        Self {
            input: String::new(),
            crew,
            log: None,
            notes: Vec::new(),
            diagram_cache: DiagramCache::new(),
        }
    }

    fn note(&mut self, text: impl Into<String>) {
        if self.notes.len() >= MAX_LINES {
            self.notes.remove(0);
        }
        self.notes.push(Line {
            kind: LineKind::Status,
            text: text.into(),
            at_ms: Some(now_ms()),
        });
    }
}

/// A child event's kind as a transcript verb.
fn child_event_verb(kind: ChildEventKind) -> &'static str {
    match kind {
        ChildEventKind::Report => "reported",
        ChildEventKind::Ask => "asked",
        ChildEventKind::Failure => "failed",
    }
}

/// Maps a durable event to the transcript lines it contributes. Every line
/// carries the event's own append time, so one event's rows show one time.
fn event_lines(event: &Event) -> Vec<Line> {
    let at_ms = event.at_ms();
    match event {
        Event::Message { message, .. }
            if message.role == Role::User
                && matches!(&message.block, Block::Text { text } if text == USER_REJECTED_TEXT) =>
        {
            vec![Line {
                kind: LineKind::Rejected,
                text: USER_REJECTED_TEXT.to_string(),
                at_ms,
            }]
        }
        Event::Message { message, .. } => {
            let kind = match message.role {
                Role::User => LineKind::User,
                Role::Assistant => LineKind::Assistant,
            };
            match &message.block {
                Block::Text { text } => vec![Line {
                    kind,
                    text: text.clone(),
                    at_ms,
                }],
                Block::ToolCall { name, args, .. } => vec![Line {
                    kind: LineKind::ToolCall,
                    text: format!("{name} {}", inline_value(args)),
                    at_ms,
                }],
                Block::ToolResult {
                    name,
                    content,
                    is_error,
                    ..
                } => {
                    let prefix = if *is_error { "error: " } else { "" };
                    vec![Line {
                        kind: LineKind::ToolResult,
                        text: format!("{prefix}{name} {}", output_text(content)),
                        at_ms,
                    }]
                }
                Block::Ask {
                    message,
                    options,
                    child_id,
                    ..
                } => {
                    let origin = child_id
                        .as_deref()
                        .map(|child_id| format!("child {child_id}: "))
                        .unwrap_or_default();
                    vec![Line {
                        kind: LineKind::Ask,
                        text: format!("{origin}{message} [{}]", options.join(", ")),
                        at_ms,
                    }]
                }
                Block::Reasoning { text } => vec![Line {
                    kind: LineKind::Reasoning,
                    text: text.clone(),
                    at_ms,
                }],
                Block::Summary { text } => vec![Line {
                    kind: LineKind::Summary,
                    text: text.clone(),
                    at_ms,
                }],
                // The marker names the reason and the fresh start. The
                // instructions stand below it as their own row, so repeating
                // them here would print the same thing twice.
                Block::ContextSize {
                    tokens,
                    window,
                    compact_at,
                } => vec![Line {
                    kind: LineKind::ContextSize,
                    text: format!(
                        "context: {tokens} / {window} tokens ({}%), compaction at {compact_at}",
                        tokens * 100 / window
                    ),
                    at_ms,
                }],
                Block::ContextCleared { reason, .. } => vec![Line {
                    kind: LineKind::ContextCleared,
                    text: format!("context cleared: {reason} · continuing from a fresh prompt"),
                    at_ms,
                }],
                Block::ChildEvent {
                    child_id,
                    kind,
                    text,
                    ..
                } => vec![Line {
                    kind: LineKind::ChildEvent,
                    text: format!("child {child_id} {}: {text}", child_event_verb(*kind)),
                    at_ms,
                }],
            }
        }
        Event::State { state, .. } => vec![Line {
            kind: LineKind::Status,
            text: format!("state: {}", state.as_str()),
            at_ms,
        }],
        Event::Permission { permission, .. } => vec![Line {
            kind: LineKind::Status,
            text: format!("permission: {}", permission_name(*permission)),
            at_ms,
        }],
        Event::Persona { persona, .. } => vec![Line {
            kind: LineKind::Status,
            text: format!("persona: {persona}"),
            at_ms,
        }],
        // The task list's own view draws it; the transcript already shows
        // the `todowrite` call that replaced it.
        Event::Todos { .. } => Vec::new(),
        Event::Warning { text } => vec![Line {
            kind: LineKind::Status,
            text: format!("warning: {text}"),
            at_ms,
        }],
        Event::ModelCall {
            model,
            kind,
            input_tokens,
            cached_input_tokens,
            output_tokens,
            cost,
            ..
        } => {
            let mut detail = Vec::new();
            if let Some(input) = input_tokens {
                detail.push(format!("{input} in"));
            }
            if let Some(cached) = cached_input_tokens {
                detail.push(format!("{cached} cached"));
            }
            if let Some(output) = output_tokens {
                detail.push(format!("{output} out"));
            }
            if let Some(cost) = cost {
                detail.push(format!("${cost:.4}"));
            }
            let detail = if detail.is_empty() {
                String::new()
            } else {
                format!(" ({})", detail.join(", "))
            };
            vec![Line {
                kind: LineKind::ModelCall,
                text: format!("{model} {kind}{detail}"),
                at_ms,
            }]
        }
        // Activity is loop machinery, not conversation: the console and the
        // status indicator read it, and it never becomes a transcript line.
        Event::Activity { .. } => Vec::new(),
    }
}

fn permission_name(permission: Permission) -> &'static str {
    match permission {
        Permission::ReadOnly => "read_only",
        Permission::ReadWrite => "read_write",
    }
}

/// Renders a tool-call arg value on one line, cutting long text.
fn inline_value(value: &Value) -> String {
    let text = match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    clip(&text, MAX_INLINE_CHARS)
}

/// Renders a tool result, cutting long text. A result is the JSON the tool
/// returned; strings stay raw and structure flattens to `key: value` and
/// `- item` lines, so the content reads directly rather than as escaped JSON.
fn output_text(value: &Value) -> String {
    clip(&readable(value), MAX_INLINE_CHARS)
}

fn readable(value: &Value) -> String {
    match value {
        Value::Null => "null".into(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .map(|item| format!("- {}", readable(item)))
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Object(fields) => fields
            .iter()
            .map(|(key, item)| format!("{key}: {}", readable(item)))
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

fn clip(text: &str, max: usize) -> String {
    let mut clipped: String = text.chars().take(max).collect();
    if text.chars().count() > max {
        clipped.push('…');
    }
    clipped
}

// Mirrors the web pane's `clip` in `crates/bosun-control/src/ui/transcript.js`;
// keep the two in step.

/// Word-wraps text to `width` columns, splitting on newlines first. A word
/// longer than the width is hard-wrapped at character width.
pub(crate) fn wrap_text(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut rows = Vec::new();
    for paragraph in text.split('\n') {
        let mut row = String::new();
        for word in paragraph.split_whitespace() {
            if word.chars().count() > width {
                if !row.is_empty() {
                    rows.push(row);
                    row = String::new();
                }
                let chars: Vec<char> = word.chars().collect();
                for chunk in chars.chunks(width) {
                    if chunk.len() == width {
                        rows.push(chunk.iter().collect());
                    } else {
                        row = chunk.iter().collect();
                    }
                }
                continue;
            }
            if row.is_empty() {
                row.push_str(word);
            } else if row.chars().count() + 1 + word.chars().count() <= width {
                row.push(' ');
                row.push_str(word);
            } else {
                rows.push(row);
                row = word.to_string();
            }
        }
        if !row.is_empty() {
            rows.push(row);
        } else if text.contains('\n') {
            rows.push(String::new());
        }
    }
    if rows.is_empty() {
        rows.push(String::new());
    }
    rows
}

/// The `HH:MM:SS` time a stamp renders as at `offset`, followed by the space
/// that separates it from the rest of the row. Blanks when the stamp names a
/// time no clock can show.
fn time_gutter(at_ms: u64, offset: FixedOffset) -> String {
    match offset.timestamp_millis_opt(at_ms as i64).single() {
        Some(time) => format!("{} ", time.format(CLOCK_FORMAT)),
        None => BLANK_GUTTER.to_string(),
    }
}

/// The offset from UTC the reader's clock had at `at_ms`, so an entry either
/// side of a daylight-saving change renders the wall clock the reader saw. UTC
/// when the stamp names an instant `Local` cannot resolve.
fn local_offset(at_ms: u64) -> FixedOffset {
    Local
        .timestamp_millis_opt(at_ms as i64)
        .earliest()
        .map_or(Utc.fix(), |local| {
            Local.offset_from_utc_datetime(&local.naive_utc())
        })
}

/// The dim span that leads a row: the gutter the caller computed on the
/// entry's first row, blanks under the rows that wrap below it.
fn gutter_span(gutter: &str, first: bool) -> Span<'static> {
    let style = Style::default().fg(Color::DarkGray);
    if first {
        Span::styled(gutter.to_string(), style)
    } else {
        Span::styled(BLANK_GUTTER, style)
    }
}

/// The wrapped rows one line contributes at `width`, with `gutter` leading the
/// first row. Assistant text is rendered as markdown; everything else keeps
/// the per-kind prefix and color. The rows that wrap under the first lead with
/// blanks, so the text stays in one column.
fn line_rows(
    kind: LineKind,
    text: &str,
    gutter: &str,
    width: usize,
    cache: &mut DiagramCache,
) -> Vec<(LineKind, Vec<Span<'static>>)> {
    let inner = width.saturating_sub(TIME_GUTTER_WIDTH).max(1);
    let mut rows = Vec::new();
    if kind == LineKind::Assistant {
        for (i, spans) in markdown_rows(text, inner, cache).into_iter().enumerate() {
            let mut row = Vec::with_capacity(spans.len() + 1);
            row.push(gutter_span(gutter, i == 0));
            row.extend(spans);
            rows.push((LineKind::Assistant, row));
        }
        return rows;
    }
    let mut style = Style::default().fg(row_color(kind, text));
    if kind == LineKind::Status {
        style = style.add_modifier(Modifier::BOLD);
    }
    let prefix = prefix_for(kind, text);
    let prefix_width = prefix.chars().count();
    let inner = inner.saturating_sub(prefix_width).max(1);
    let wrapped = wrap_text(text, inner);
    for (i, row) in wrapped.iter().enumerate() {
        let indent = if i == 0 {
            prefix.to_string()
        } else {
            " ".repeat(prefix_width)
        };
        rows.push((
            kind,
            vec![
                gutter_span(gutter, i == 0),
                Span::styled(indent, style),
                Span::styled(row.clone(), style),
            ],
        ));
    }
    rows
}

/// The wrapped, prefixed transcript rows of session `id` as styled spans:
/// its Log's lines and live delta when the client follows its events, and
/// for the root the client's own notes among them, wrapped to the width left
/// after the time gutter. Its diagram cache is borrowed alongside the lines so
/// a redraw can draw a diagram it has already rendered.
fn transcript_rows(
    state: &mut ClientState,
    id: &str,
    width: usize,
) -> Vec<(LineKind, Vec<Span<'static>>)> {
    let width = width.max(1);
    let mut rows = Vec::new();
    let ClientState {
        crew,
        log,
        notes,
        diagram_cache,
        ..
    } = state;
    let log = log.as_ref().filter(|log| log.id == id);
    let lines = log.map_or(&[][..], |log| &log.lines);
    let notes = if id == crew.root_id { &notes[..] } else { &[] };
    for line in by_time(lines, notes) {
        let gutter = match line.at_ms {
            Some(at_ms) => Cow::Owned(time_gutter(at_ms, local_offset(at_ms))),
            None => Cow::Borrowed(BLANK_GUTTER),
        };
        rows.extend(line_rows(
            line.kind,
            &line.text,
            &gutter,
            width,
            diagram_cache,
        ));
    }
    if let Some(pending) = log.and_then(|log| log.pending_delta.as_deref()) {
        // A live delta is not durable yet, so it carries no time; the blank
        // gutter keeps it aligned with the durable assistant rows around it.
        rows.extend(line_rows(
            LineKind::Assistant,
            pending,
            BLANK_GUTTER,
            width,
            diagram_cache,
        ));
    }
    rows
}

/// The Log's lines with the notes placed among them by time. A line with no
/// time keeps its place after the line before it.
fn by_time<'a>(lines: &'a [Line], notes: &'a [Line]) -> Vec<&'a Line> {
    let mut merged = Vec::with_capacity(lines.len() + notes.len());
    let mut notes = notes.iter().peekable();
    for line in lines {
        if let Some(at_ms) = line.at_ms {
            while let Some(note) = notes.next_if(|note| note.at_ms.is_none_or(|at| at < at_ms)) {
                merged.push(note);
            }
        }
        merged.push(line);
    }
    merged.extend(notes);
    merged
}

/// The color an error tool result renders with, distinct from the kind color.
fn row_color(kind: LineKind, text: &str) -> Color {
    if kind == LineKind::ToolResult && text.starts_with("error: ") {
        Color::Red
    } else {
        kind_color(kind)
    }
}

/// The per-kind prefix that aligns the transcript, after the time gutter:
/// messages are least indented, tool activity and meta rows are indented,
/// section rows are separated. Tool calls carry the tool's own glyph; the
/// result nests under it, so a call and its outcome read as one unit like
/// opencode's inline tool rows. Summary and Status both use the divider so a
/// compaction reads as a section boundary rather than a message.
fn prefix_for(kind: LineKind, text: &str) -> Cow<'static, str> {
    match kind {
        LineKind::User => Cow::Borrowed("you: "),
        LineKind::Assistant => Cow::Borrowed(""),
        LineKind::ToolCall => Cow::Owned(format!("  {} ", tool_glyph(text))),
        LineKind::ToolResult => Cow::Borrowed("    ↳ "),
        LineKind::Ask => Cow::Borrowed("  ? "),
        LineKind::Rejected => Cow::Borrowed("  ~ "),
        LineKind::Reasoning => Cow::Borrowed("  ⋮ "),
        LineKind::Summary | LineKind::ContextCleared | LineKind::ContextSize => {
            Cow::Borrowed("── ")
        }
        LineKind::ChildEvent => Cow::Borrowed("  ⤷ "),
        LineKind::ModelCall => Cow::Borrowed("  ◆ "),
        LineKind::Status => Cow::Borrowed("── "),
    }
}

/// The single-glyph marker that identifies the tool kind in the row's prefix,
/// so a reader sees what ran before reading its name and args. Unknown tools
/// fall back to a generic gear.
///
/// Mirrors the web pane's `toolGlyph` in `crates/bosun-control/src/ui/transcript.js`;
/// keep both in step with the canonical tool list in `bosun_common::tool::canonical_tools`.
/// Every glyph measures one column in `unicode-width` (which ratatui uses to
/// lay out rows), because the prefix width is counted in chars; a glyph that
/// rendered two columns would misalign wrapped rows.
fn tool_glyph(text: &str) -> &'static str {
    match text.split_whitespace().next().unwrap_or_default() {
        "shell" => "$",
        "file_read" => "→",
        "file_write" | "edit" => "✎",
        "grep" => "⌕",
        "glob" => "✱",
        "ask" => "?",
        "todowrite" => "✓",
        "history_read" => "⎇",
        "webfetch" => "↗",
        "skill" => "⚒",
        "spawn" => "⊕",
        "message_child" => "⇄",
        "session_status" => "◉",
        _ => "⚙",
    }
}

/// The color each transcript kind renders with.
fn kind_color(kind: LineKind) -> Color {
    match kind {
        LineKind::User => Color::Green,
        LineKind::Assistant => Color::White,
        LineKind::ToolCall => Color::Magenta,
        LineKind::ToolResult => Color::Blue,
        LineKind::Ask => Color::Yellow,
        LineKind::Rejected => Color::DarkGray,
        LineKind::Reasoning => Color::DarkGray,
        LineKind::Summary
        | LineKind::ContextCleared
        | LineKind::ContextSize
        | LineKind::ChildEvent
        | LineKind::ModelCall => Color::DarkGray,
        LineKind::Status => Color::Cyan,
    }
}

/// The `(kind, spans)` rows become styled TUI lines for the output pane; the
/// spans already carry the markdown and kind styling.
fn span_rows_to_lines(rows: &[(LineKind, Vec<Span<'static>>)]) -> Vec<TuiLine<'static>> {
    rows.iter()
        .map(|(_, spans)| TuiLine::from(spans.clone()))
        .collect()
}

/// The full client UI state, including the scroll position.
#[derive(Debug)]
pub struct App {
    pub state: ClientState,
    /// The view the main pane shows.
    pub view: View,
    /// The terminal was at least `WIDE_COLUMNS` wide at the last draw, so
    /// Tasks and Files sit in the side column.
    wide: bool,
    /// The crew member Crew marks, whose Thread and Log open.
    picked: String,
    /// The highlighted row of the Files view.
    file_selected: usize,
    /// The Files view shows the highlighted file's diff lines.
    file_detail: bool,
    /// Rows of the output pane that are hidden above the viewport.
    pub scroll: usize,
    /// Follow the newest rows instead of holding a manual scroll position.
    pub follow: bool,
    /// The output pane's inner height from the last draw, for paging.
    viewport: u16,
    /// The bottom scroll position from the last draw; scrolling to it
    /// resumes auto-follow.
    max_scroll: usize,
    connected: bool,
    /// Submitted message inputs, oldest first, for arrow-key recall.
    history: Vec<String>,
    /// Position in `history` the input currently shows; equal to
    /// `history.len()` while editing a fresh message.
    history_pos: usize,
    /// The draft being edited before arrow-key recall replaced it.
    draft: String,
    /// The persona catalog for the persona picker, fetched at attach.
    personas: Vec<PersonaSummary>,
    /// Why the persona list is missing, rendered when the picker is asked
    /// for, so an empty list is never mistaken for an empty catalog.
    persona_error: Option<String>,
    /// The persona picker is open and renders over the transcript.
    pick_persona: bool,
    /// The highlighted option in the open picker.
    pick_index: usize,
    /// The debug activity console is open and renders over the transcript.
    show_console: bool,
}

impl App {
    /// The client for the tree of `crew`, opened as session `opened`: the
    /// root opens on the Chat, and a child on its thread.
    pub fn new(crew: CrewView, opened: &str) -> Self {
        let picked = crew.root_id.clone();
        let mut app = Self {
            state: ClientState::new(crew.into()),
            view: View::Chat,
            wide: false,
            picked,
            file_selected: 0,
            file_detail: false,
            scroll: 0,
            follow: true,
            viewport: 0,
            max_scroll: 0,
            connected: false,
            history: Vec::new(),
            history_pos: 0,
            draft: String::new(),
            personas: Vec::new(),
            persona_error: None,
            pick_persona: false,
            pick_index: 0,
            show_console: false,
        };
        if opened != app.root_id() {
            app.open_member(opened);
        }
        app
    }

    fn root_id(&self) -> &str {
        &self.state.crew.root_id
    }

    /// The session whose events the client reads: the picked member while
    /// its Log shows, otherwise the root while the console shows.
    fn log_target(&self) -> Option<&str> {
        if self.main_view() == View::Log {
            Some(&self.picked)
        } else if self.show_console {
            Some(self.root_id())
        } else {
            None
        }
    }

    /// The view the main pane draws: a side-column view shows Chat there.
    fn main_view(&self) -> View {
        if self.wide && self.view.in_side_column() {
            View::Chat
        } else {
            self.view
        }
    }

    /// Switches the main pane to `view`. A wide terminal shows Tasks and Files
    /// beside the main pane, so the keys switch only Chat, Crew and Log there.
    fn show_view(&mut self, view: View) {
        if self.wide && view.in_side_column() {
            return;
        }
        self.view = view;
        self.file_detail = false;
        // The threads and the log follow their newest rows; a list starts at
        // its top.
        self.follow = matches!(view, View::Chat | View::Thread | View::Log);
        self.scroll = 0;
    }

    /// The main pane shows a child's thread or log. A child takes orders
    /// only from its parent, so no input box is offered there.
    fn watching_child(&self) -> bool {
        matches!(self.main_view(), View::Thread | View::Log) && self.picked != self.root_id()
    }

    /// Opens member `id`'s thread. The root's thread is the Chat.
    fn open_member(&mut self, id: &str) {
        self.picked = id.to_string();
        if id == self.root_id() {
            self.show_view(View::Chat);
        } else {
            self.show_view(View::Thread);
        }
    }

    /// Moves the Crew mark one row up or down the tree, stopping at its
    /// ends. A mark the tree no longer shows restarts at the root.
    fn move_pick(&mut self, down: bool) {
        let order = crew::tree_order(&self.state.crew);
        let Some(index) = order.iter().position(|node| node.id == self.picked) else {
            if let Some(first) = order.first() {
                self.picked = first.id.clone();
            }
            return;
        };
        let next = if down {
            (index + 1).min(order.len() - 1)
        } else {
            index.saturating_sub(1)
        };
        self.picked = order[next].id.clone();
    }

    /// Moves the input to the previous submitted message, saving the current
    /// draft the first time the user leaves it.
    fn history_up(&mut self) {
        if self.history.is_empty() {
            return;
        }
        if self.history_pos == self.history.len() {
            self.draft = std::mem::take(&mut self.state.input);
            self.history_pos = self.history.len() - 1;
        } else if self.history_pos > 0 {
            self.history_pos -= 1;
        }
        self.state.input = self.history[self.history_pos].clone();
    }

    /// Moves the input back toward the fresh draft after recall.
    fn history_down(&mut self) {
        if self.history_pos >= self.history.len() {
            return;
        }
        self.history_pos += 1;
        if self.history_pos == self.history.len() {
            self.state.input = std::mem::take(&mut self.draft);
        } else {
            self.state.input = self.history[self.history_pos].clone();
        }
    }

    /// Records a submitted message so the next session can recall it.
    fn history_submit(&mut self, content: &str) {
        if !content.is_empty() && self.history.last().map(String::as_str) != Some(content) {
            self.history.push(content.to_string());
            if self.history.len() > MAX_HISTORY {
                self.history.remove(0);
            }
        }
        self.history_pos = self.history.len();
        self.draft.clear();
    }
}

/// Draws the whole screen: status bar, crew line, the main pane with the
/// side column on a wide terminal, and the input box pinned to the bottom
/// with a visible cursor.
fn draw(frame: &mut ratatui::Frame, app: &mut App) {
    let area = frame.area();
    let crew_rows = u16::from(!app.state.crew.members.is_empty());
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(crew_rows),
            Constraint::Min(0),
            Constraint::Length(3),
        ])
        .split(area);

    let body = chunks[2];
    app.wide = body.width >= WIDE_COLUMNS;
    frame.render_widget(Paragraph::new(status_line(app)), chunks[0]);
    if crew_rows > 0 {
        let line = crew::crew_line(&app.state.crew, chunks[1].width as usize);
        frame.render_widget(Paragraph::new(line), chunks[1]);
    }
    let output = if app.wide {
        let side_width = (body.width * 2 / 5).clamp(48, 72);
        let columns = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(0), Constraint::Length(side_width)])
            .split(body);
        draw_side_column(frame, app, columns[1]);
        columns[0]
    } else {
        body
    };
    draw_main_pane(frame, app, output);

    let input = chunks[3];
    let interactive = !app.watching_child();
    let inner_width = input.width.saturating_sub(2) as usize;
    let input_widget = if interactive {
        let (text, _tail_len) = input_row(&app.state.input, inner_width);
        let title = if app.state.crew.question.is_some() {
            "question — Enter answers · ^R rejects · esc/^C interrupt".to_string()
        } else {
            let lead = app
                .state
                .crew
                .root()
                .map_or_else(|| "the lead".to_string(), |member| member.name.clone());
            format!(
                "message {lead} (^R redirect)  ·  esc/^C interrupt  ·  ^P permission  ·  ^O persona  ·  ^D console  ·  ^Q quit  ·  alt+1-5 or F1-F5 views  ·  ↑/↓ history  ·  pgup/pgdn scroll"
            )
        };
        Paragraph::new(text)
            .block(
                TuiBlock::default()
                    .borders(Borders::ALL)
                    .title(Span::styled(title, Style::default().fg(Color::Yellow))),
            )
            .wrap(Wrap { trim: false })
    } else {
        let crew = &app.state.crew;
        let name = |id: Option<&str>| {
            id.and_then(|id| crew.member(id))
                .map_or_else(|| "its parent".to_string(), |member| member.name.clone())
        };
        let child = name(Some(&app.picked));
        let parent = name(
            crew.member(&app.picked)
                .and_then(|member| member.parent_id.as_deref()),
        );
        let lead = name(Some(app.root_id()));
        Paragraph::new(TuiLine::from(Span::styled(
            format!("{child} takes orders from {parent}. To change its work, tell {lead}."),
            Style::default().fg(Color::DarkGray),
        )))
        .block(
            TuiBlock::default()
                .borders(Borders::ALL)
                .title(Span::styled(
                    "esc crew  ·  1-5 views  ·  ^D console  ·  ^Q quit  ·  pgup/pgdn scroll",
                    Style::default().fg(Color::DarkGray),
                )),
        )
        .wrap(Wrap { trim: false })
    };
    frame.render_widget(input_widget, input);
    if interactive {
        let (_, tail_len) = input_row(&app.state.input, inner_width);
        frame.set_cursor_position((input.x + 1 + 2 + tail_len as u16, input.y + 1));
    }
    if app.pick_persona {
        render_persona_picker(frame, output, app);
    }
    if app.show_console {
        render_activity_console(frame, output, app);
    }
}

/// The main pane: the current view's rows, scrolled to follow the newest row
/// or held where the reader scrolled.
fn draw_main_pane(frame: &mut ratatui::Frame, app: &mut App, output: ratatui::layout::Rect) {
    let inner = output.inner(ratatui::layout::Margin {
        horizontal: 1,
        vertical: 1,
    });
    let width = inner.width as usize;
    let view = app.main_view();
    let lines = match view {
        View::Log => span_rows_to_lines(&transcript_rows(&mut app.state, &app.picked, width)),
        View::Chat => crew::chat_lines(&app.state.crew, width),
        View::Crew => crew::crew_lines(&app.state.crew, &app.picked, width),
        View::Thread => crew::thread_lines(&app.state.crew, &app.picked, width),
        View::Tasks => crew::tasks_lines(&app.state.crew, width),
        View::Files => crew::files_lines(
            &app.state.crew,
            Some(app.file_selected),
            app.file_detail,
            width,
            now_ms(),
        ),
    };
    app.viewport = inner.height;
    // The pane wraps a line wider than itself, so the bottom is counted in the
    // rows the wrapped lines take, not in lines: a long chat line counted as
    // one row would push the newest rows below the window.
    let rows = Paragraph::new(lines.clone())
        .wrap(Wrap { trim: false })
        .line_count(inner.width);
    let max_scroll = rows.saturating_sub(inner.height as usize);
    app.max_scroll = max_scroll;
    let scroll = if app.follow {
        max_scroll
    } else {
        app.scroll.min(max_scroll)
    };
    app.scroll = scroll;
    let scroll_y = scroll.min(u16::MAX as usize) as u16;

    let member = || crew::member_path(&app.state.crew, &app.picked);
    let title = match view {
        View::Log if app.picked == app.root_id() => "transcript".to_string(),
        View::Log => format!("{} · log (esc crew)", member()),
        View::Chat => "chat".to_string(),
        View::Crew => "crew (↑/↓ pick, enter thread, alt+5 log)".to_string(),
        View::Thread => format!("{} · thread (esc crew, alt+5 log)", member()),
        View::Tasks => "tasks".to_string(),
        View::Files => "files (↑/↓ pick, enter diff)".to_string(),
    };
    let pane = Paragraph::new(lines)
        .block(
            TuiBlock::default()
                .borders(Borders::ALL)
                .title(Span::styled(
                    title,
                    Style::default().add_modifier(Modifier::BOLD),
                )),
        )
        .scroll((scroll_y, 0))
        .wrap(Wrap { trim: false });
    frame.render_widget(pane, output);
}

/// The side column of a wide terminal: Tasks above Files.
fn draw_side_column(frame: &mut ratatui::Frame, app: &App, area: ratatui::layout::Rect) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(area);
    let width = area.width.saturating_sub(2) as usize;
    let panes = [
        ("tasks", crew::tasks_lines(&app.state.crew, width)),
        (
            "files",
            crew::files_lines(&app.state.crew, None, false, width, now_ms()),
        ),
    ];
    for ((title, lines), rect) in panes.into_iter().zip(rows.iter()) {
        let pane = Paragraph::new(lines).block(TuiBlock::default().borders(Borders::ALL).title(
            Span::styled(title, Style::default().add_modifier(Modifier::BOLD)),
        ));
        frame.render_widget(pane, *rect);
    }
}

/// The wall clock in unix milliseconds, for the Files view's ages.
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

/// The persona picker: a bordered list of the configured personas rendered
/// over the transcript. The highlighted row, or the current session's persona
/// when nothing is highlighted, is switched on Enter; Esc closes without a
/// change.
fn render_persona_picker(frame: &mut ratatui::Frame, area: ratatui::layout::Rect, app: &App) {
    frame.render_widget(Clear, area);
    let height = app.personas.len() as u16 + 2;
    let width = area.width.clamp(20, 60);
    let popup = ratatui::layout::Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width,
        height: height.min(area.height),
    };
    let list = if app.personas.is_empty() {
        List::new(vec![TuiLine::from(Span::styled(
            app.persona_error
                .as_deref()
                .unwrap_or("no personas configured"),
            Style::default().fg(Color::DarkGray),
        ))])
    } else {
        let items: Vec<TuiLine> = app
            .personas
            .iter()
            .map(|persona| {
                let mut line = TuiLine::from(Span::raw(persona.name.clone()));
                if persona.default {
                    line.spans.push(Span::styled(
                        " (default)",
                        Style::default().fg(Color::DarkGray),
                    ));
                }
                if !persona.description.is_empty() {
                    line.spans
                        .push(Span::raw(format!(" — {}", clip(&persona.description, 40))));
                }
                line
            })
            .collect();
        List::new(items)
            .highlight_style(Style::default().fg(Color::Black).bg(Color::Cyan))
            .highlight_symbol("› ")
    };
    if app.personas.is_empty() {
        frame.render_widget(
            list.block(TuiBlock::default().borders(Borders::ALL).title("personas")),
            popup,
        );
    } else {
        let mut state = ListState::default();
        state.select(Some(app.pick_index.min(app.personas.len() - 1)));
        frame.render_stateful_widget(
            list.block(
                TuiBlock::default()
                    .borders(Borders::ALL)
                    .title("switch persona (↑/↓ pick, enter switch, esc close)"),
            ),
            popup,
            &mut state,
        );
    }
}

/// The phase's detail for a console row.
fn phase_detail(phase: &ActivityPhase) -> String {
    match phase {
        ActivityPhase::WakeStarted => String::new(),
        ActivityPhase::WakeDropped { reason } => reason.clone(),
        ActivityPhase::RequestSent { model, provider } => format!("{model} via {provider}"),
        ActivityPhase::FirstToken { latency_ms } => format!("{latency_ms}ms"),
        ActivityPhase::ResponseComplete { stop_reason } => stop_reason.clone(),
        ActivityPhase::ToolStarted { name, .. } => name.clone(),
        ActivityPhase::ToolFinished {
            name,
            ok,
            elapsed_ms,
        } => {
            let outcome = if *ok { "ok" } else { "failed" };
            format!("{name} {outcome} {elapsed_ms}ms")
        }
        ActivityPhase::EmptyRetry {
            attempt,
            limit,
            reason,
        } => format!("{attempt}/{limit} {reason}"),
        ActivityPhase::CompactionStarted { input_tokens } => format!("{input_tokens} in"),
        ActivityPhase::CompactionFinished { retired_messages } => {
            format!("{retired_messages} retired")
        }
    }
}

/// A duration for a console row: milliseconds under a second, whole seconds
/// above it, so the row stays short.
fn format_duration(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else {
        format!("{}s", ms / 1000)
    }
}

/// The console's name for a loop phase.
fn console_label(phase: &ActivityPhase) -> String {
    match phase {
        ActivityPhase::WakeStarted => "working".to_string(),
        ActivityPhase::RequestSent { .. } => "awaiting model".to_string(),
        ActivityPhase::FirstToken { .. } => "receiving reply".to_string(),
        ActivityPhase::ResponseComplete { .. } => "processing reply".to_string(),
        ActivityPhase::ToolStarted { name, .. } => format!("running tool {name}"),
        ActivityPhase::ToolFinished { name, .. } => format!("ran tool {name}"),
        ActivityPhase::EmptyRetry { attempt, limit, .. } => {
            format!("retrying empty reply ({attempt}/{limit})")
        }
        ActivityPhase::CompactionStarted { .. } => "compacting".to_string(),
        ActivityPhase::CompactionFinished { .. } => "finishing compaction".to_string(),
        ActivityPhase::WakeDropped { .. } => "wake dropped".to_string(),
    }
}

/// One console row per activity: the phase label, its detail, and the time
/// since the previous activity derived from `at_ms`. The detail is clipped to
/// the space left in `width`, so a long detail never pushes the duration off
/// the row. The first row has no previous row, so it carries no duration.
fn console_rows(activities: &[ActivityRecord], width: usize) -> Vec<String> {
    activities
        .iter()
        .enumerate()
        .map(|(index, activity)| {
            let label = console_label(&activity.phase);
            let duration = index
                .checked_sub(1)
                .map(|previous| {
                    format!(
                        "  +{}",
                        format_duration(activity.at_ms.saturating_sub(activities[previous].at_ms))
                    )
                })
                .unwrap_or_default();
            let detail = phase_detail(&activity.phase);
            let detail_budget = width
                .saturating_sub(label.chars().count())
                .saturating_sub(duration.chars().count())
                .saturating_sub(2);
            let mut row = label;
            if !detail.is_empty() && detail_budget > 0 {
                row.push_str("  ");
                if detail.chars().count() <= detail_budget {
                    row.push_str(&detail);
                } else {
                    row.push_str(&clip(&detail, detail_budget - 1));
                }
            }
            row.push_str(&duration);
            row
        })
        .collect()
}

/// The debug activity console: a bordered list of the loop's recorded phases
/// drawn over the transcript. `render_persona_picker` draws the same kind of
/// popup; the list scrolls to keep the newest row visible.
fn render_activity_console(frame: &mut ratatui::Frame, area: ratatui::layout::Rect, app: &App) {
    frame.render_widget(Clear, area);
    let height = area.height.saturating_sub(2).max(3).min(area.height);
    let width = area.width.saturating_sub(4).clamp(20, 120).min(area.width);
    let popup = ratatui::layout::Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    };
    let activities = app
        .state
        .log
        .as_ref()
        .map_or(&[][..], |log| &log.activities);
    let rows: Vec<TuiLine> = console_rows(activities, popup.width.saturating_sub(2) as usize)
        .into_iter()
        .map(TuiLine::from)
        .collect();
    let mut state = ListState::default();
    if !rows.is_empty() {
        state.select(Some(rows.len() - 1));
    }
    frame.render_stateful_widget(
        List::new(rows).block(
            TuiBlock::default()
                .borders(Borders::ALL)
                .title("activity (^D close)"),
        ),
        popup,
        &mut state,
    );
}

fn status_line(app: &App) -> TuiLine<'static> {
    let id = clip(app.root_id(), 12);
    let root = app.state.crew.root();
    let model = root.map_or("", |root| root.model.as_str());
    let permission = root.map_or(Permission::ReadOnly, |root| root.permission);
    let connection = if app.connected {
        "connected"
    } else {
        "connecting"
    };
    let mut spans = vec![
        Span::styled("session", Style::default().fg(Color::Cyan)),
        Span::raw(format!(" {id} · {model} · ")),
    ];
    if let Some(root) = root {
        spans.extend(crew::word_spans(root, true));
        if let Some(elapsed) = elapsed_secs(root, now_ms()) {
            spans.push(Span::styled(
                format!(" · {elapsed}s"),
                Style::default().fg(crew::MUTED),
            ));
        }
    }
    spans.extend([
        Span::raw(format!(" · {} · ", permission_name(permission))),
        Span::styled(connection, Style::default().fg(Color::DarkGray)),
        Span::raw("  "),
    ]);
    // A member's thread opens from Crew, so Crew stays marked while it shows.
    let shown = match app.main_view() {
        View::Thread => View::Crew,
        view => view,
    };
    for (index, view) in View::KEYED.into_iter().enumerate() {
        if app.wide && view.in_side_column() {
            continue;
        }
        let style = if view == shown {
            Style::default()
                .fg(Color::Black)
                .bg(crew::ACCENT)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(crew::MUTED)
        };
        spans.push(Span::styled(
            format!(" {} {} ", index + 1, view.name()),
            style,
        ));
    }
    TuiLine::from(spans)
}

/// The whole seconds a working member has spent on its newest activity at
/// `now_ms`, or None when it is not working or has no activity.
fn elapsed_secs(member: &Member, now_ms: u64) -> Option<u64> {
    if member.status.state != MemberState::Working {
        return None;
    }
    let since_ms = member.status.since_ms?;
    Some(now_ms.saturating_sub(since_ms) / 1000)
}

/// The input box content and the length of the visible text tail. The text is
/// the input tail that fits the box, prefixed with a prompt; the caller places
/// the cursor after it.
fn input_row(input: &str, inner_width: usize) -> (TuiLine<'static>, usize) {
    let inner_width = inner_width.max(1);
    let prompt_len = 2;
    let visible = inner_width.saturating_sub(prompt_len);
    let chars: Vec<char> = input.chars().collect();
    let tail: String = if chars.len() > visible {
        chars[chars.len() - visible..].iter().collect()
    } else {
        input.to_string()
    };
    let line = TuiLine::from(vec![
        Span::styled("> ", Style::default().fg(Color::DarkGray)),
        Span::raw(tail.clone()),
    ]);
    (line, tail.chars().count())
}

/// Applies one SSE frame of a session's events to its Log. A frame this
/// client does not know, or one that does not parse, is skipped.
fn apply_log_sse(log: &mut SessionLog, sse: &SseEvent) {
    let Some(event) = sse.event.as_deref() else {
        return;
    };
    match SessionEventsFrame::parse(event, &sse.data) {
        Some(SessionEventsFrame::Event(EventFrame { seq, event })) => {
            log.apply_event(seq, &event);
        }
        Some(SessionEventsFrame::Delta(LiveDelta { text })) => log.apply_delta(&text),
        Some(SessionEventsFrame::History(_)) | None => {}
    }
}

/// The crew frame an SSE event of the crew stream carries.
fn crew_frame(sse: &SseEvent) -> Option<CrewFrame<'static>> {
    CrewFrame::parse(sse.event.as_deref()?, &sse.data)
}

/// Attaches to a session's tree: renders it live and forwards the user's
/// input, interrupt, and permission changes to the tree's root until the user
/// exits or the root's session ends. A child's id opens its root's tree on
/// the child's thread.
pub async fn attach(cp_url: &str, session_id: &str) -> anyhow::Result<()> {
    let client = crate::cp_client()?;
    let response = client
        .get(format!("{cp_url}/api/v1/sessions/{session_id}/crew"))
        .send()
        .await
        .with_context(|| format!("failed to reach control plane at {cp_url}"))?;
    let response = response
        .error_for_status()
        .with_context(|| format!("session {session_id} is not available"))?;
    crate::maybe_print_update_notice(response.headers());
    let crew: CrewView = response.json().await.context("failed to parse the crew")?;
    let root_id = crew.root_id.clone();

    terminal::enable_raw_mode()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let restore = RestoreTerminal;
    execute!(io::stdout(), EnterAlternateScreen, EnableBracketedPaste)?;

    let quit = Arc::new(AtomicBool::new(false));
    let (input_tx, input_rx) = mpsc::unbounded_channel();
    spawn_input_thread(input_tx, Arc::clone(&quit))?;

    // A SIGINT/SIGTERM from outside (kill -INT <pid>, or a Ctrl-C in the
    // terminal that owns the process) must exit cleanly: without a handler
    // the process dies without restoring the terminal, leaving the shell in
    // raw mode on the alternate screen.
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
    spawn_signal_waiter(stop_tx);

    let mut app = App::new(crew, session_id);
    fetch_personas(&client, cp_url, &mut app).await;
    let result = run_attach(
        &mut terminal,
        &client,
        cp_url,
        &root_id,
        &mut app,
        input_rx,
        stop_rx,
    )
    .await;
    quit.store(true, Ordering::Relaxed);
    let _ = terminal.show_cursor();
    drop(restore);
    if result? == StreamOutcome::Ended {
        println!("session {root_id} ended");
    }
    Ok(())
}

/// Watches for SIGINT and SIGTERM and resolves `stop` on the first one. The
/// terminal restore guard then runs, so an external kill leaves the terminal
/// usable.
fn spawn_signal_waiter(stop: tokio::sync::oneshot::Sender<()>) {
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::SignalKind;
            use tokio::signal::unix::signal;
            let mut sigint =
                signal(SignalKind::interrupt()).expect("failed to install the SIGINT handler");
            let mut sigterm =
                signal(SignalKind::terminate()).expect("failed to install the SIGTERM handler");
            tokio::select! {
                _ = sigint.recv() => {}
                _ = sigterm.recv() => {}
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
        let _ = stop.send(());
    });
}

/// Restores the terminal when attach exits, including on error or panic.
struct RestoreTerminal;

impl Drop for RestoreTerminal {
    fn drop(&mut self) {
        let _ = terminal::disable_raw_mode();
        let _ = execute!(io::stdout(), DisableBracketedPaste, LeaveAlternateScreen);
    }
}

/// Reads terminal events on a background thread. Polls with a timeout so the
/// thread also exits when the quit flag is set and the terminal is restored.
fn spawn_input_thread(
    tx: mpsc::UnboundedSender<TermEvent>,
    quit: Arc<AtomicBool>,
) -> io::Result<()> {
    std::thread::Builder::new()
        .name("bosun-input".to_string())
        .spawn(move || {
            while !quit.load(Ordering::Relaxed) {
                if event::poll(Duration::from_millis(100)).unwrap_or(false) {
                    match event::read() {
                        Ok(event) => {
                            if tx.send(event).is_err() {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
            }
        })
        .map(|_| ())
}

/// Appends text to the input line up to the cap. Reports when the cap
/// truncates the text.
fn push_input(state: &mut ClientState, text: &str) {
    let room = MAX_INPUT_CHARS.saturating_sub(state.input.chars().count());
    let kept: String = text.chars().take(room).collect();
    state.input.push_str(&kept);
    if kept.chars().count() < text.chars().count() {
        state.note("input limit reached");
    }
}

/// Follows the crew stream of tree `session_id` until the user exits or the
/// root's session ends, reconnecting when the stream drops.
async fn run_attach(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    client: &reqwest::Client,
    cp_url: &str,
    session_id: &str,
    app: &mut App,
    mut input_rx: mpsc::UnboundedReceiver<TermEvent>,
    mut stop_rx: tokio::sync::oneshot::Receiver<()>,
) -> anyhow::Result<StreamOutcome> {
    redraw(terminal, app)?;
    let mut noticed = false;
    let mut log_events = LogEvents::default();
    let crew_url = format!("{cp_url}/api/v1/sessions/{session_id}/crew/stream");
    loop {
        let opened = tokio::select! {
            result = open_sse(client, &crew_url) => result,
            _ = &mut stop_rx => return Ok(StreamOutcome::Exited),
        };
        if let Ok(Opened::NotFound) = opened {
            // The root was removed while the client was away.
            return Ok(StreamOutcome::Ended);
        }
        if let Ok(Opened::Stream(stream)) = opened {
            // The outage is over, so the next drop reports again. The
            // stream's snapshot replaces the crew.
            noticed = false;
            app.connected = true;
            redraw(terminal, app)?;
            let outcome = stream_events(
                terminal,
                app,
                &mut input_rx,
                client,
                cp_url,
                session_id,
                stream,
                &mut log_events,
                &mut stop_rx,
            )
            .await?;
            if outcome != StreamOutcome::Reconnect {
                return Ok(outcome);
            }
            app.connected = false;
        }
        if !noticed {
            noticed = true;
            app.state.note("connection lost; reconnecting");
            redraw(terminal, app)?;
        }
        tokio::select! {
            _ = tokio::time::sleep(RECONNECT_DELAY) => {}
            _ = &mut stop_rx => return Ok(StreamOutcome::Exited),
        }
    }
}

type SseStream = BoxStream<'static, Result<SseEvent, SseError>>;

/// What opening a stream gave.
enum Opened {
    Stream(SseStream),
    /// The control plane has no such session.
    NotFound,
}

async fn open_sse(client: &reqwest::Client, url: &str) -> anyhow::Result<Opened> {
    let send = tokio::time::timeout(REQUEST_TIMEOUT, client.get(url).send()).await;
    let response = match send {
        Ok(response) => response.context("failed to reach the control plane")?,
        Err(_) => anyhow::bail!("the stream request timed out"),
    };
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(Opened::NotFound);
    }
    let response = response
        .error_for_status()
        .context("the control plane returned an error")?;
    Ok(Opened::Stream(sse_stream(response.bytes_stream()).boxed()))
}

/// The events of the session the Log or the console shows: the open stream,
/// or the request that opens it. The request runs beside the other work of
/// the stream loop, so the screen never waits for it.
#[derive(Default)]
struct LogEvents {
    stream: Option<SseStream>,
    opening: Option<BoxFuture<'static, anyhow::Result<Opened>>>,
    /// A note already says this Log cannot open.
    noted: bool,
}

/// Opens the events of the session the Log or the console shows, and closes
/// them when neither does. A Log the client stops following is dropped, and
/// a stream that failed opens again from the Log's last seq.
fn follow_log(app: &mut App, client: &reqwest::Client, cp_url: &str, events: &mut LogEvents) {
    let target = app.log_target().map(str::to_string);
    if app.state.log.as_ref().map(|log| &log.id) != target.as_ref() {
        *events = LogEvents::default();
        app.state.log = target.as_deref().map(SessionLog::new);
    }
    let Some(log) = &app.state.log else {
        return;
    };
    if events.stream.is_some() || events.opening.is_some() {
        return;
    }
    let url = format!(
        "{cp_url}/api/v1/sessions/{}/events?after={}",
        log.id, log.last_seq
    );
    let client = client.clone();
    events.opening = Some(async move { open_sse(&client, &url).await }.boxed());
}

/// Takes the result of opening the Log's events. A Log that cannot open
/// gets one note, and the next tick tries again.
fn log_opened(app: &mut App, events: &mut LogEvents, opened: anyhow::Result<Opened>) {
    events.opening = None;
    let Some(log) = &mut app.state.log else {
        return;
    };
    let error = match opened {
        Ok(Opened::Stream(stream)) => {
            // Live deltas do not survive a reconnect.
            log.pending_delta = None;
            events.stream = Some(stream);
            events.noted = false;
            return;
        }
        Ok(Opened::NotFound) => "the session was not found".to_string(),
        Err(error) => error.to_string(),
    };
    if !events.noted {
        events.noted = true;
        let id = log.id.clone();
        app.state
            .note(format!("the Log of {id} cannot open: {error}"));
    }
}

/// The next frame of `events`, or never while none are open.
async fn next_log_frame(events: &mut Option<SseStream>) -> Option<Result<SseEvent, SseError>> {
    match events {
        Some(stream) => stream.next().await,
        None => std::future::pending().await,
    }
}

/// The result of the request opening the Log's events, or never while none
/// runs.
async fn log_opening(
    opening: &mut Option<BoxFuture<'static, anyhow::Result<Opened>>>,
) -> anyhow::Result<Opened> {
    match opening {
        Some(opening) => opening.await,
        None => std::future::pending().await,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamOutcome {
    Exited,
    Reconnect,
    /// The root's session is gone.
    Ended,
}

#[allow(clippy::too_many_arguments)] // the stream loop needs the whole attach context
async fn stream_events(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
    input_rx: &mut mpsc::UnboundedReceiver<TermEvent>,
    client: &reqwest::Client,
    cp_url: &str,
    session_id: &str,
    mut stream: SseStream,
    log_events: &mut LogEvents,
    stop_rx: &mut tokio::sync::oneshot::Receiver<()>,
) -> anyhow::Result<StreamOutcome> {
    let mut tick = tokio::time::interval(TICK_INTERVAL);
    tick.tick().await;
    follow_log(app, client, cp_url, log_events);
    loop {
        tokio::select! {
            event = input_rx.recv() => {
                let Some(event) = event else {
                    return Ok(StreamOutcome::Exited);
                };
                let action = handle_term_event(app, client, cp_url, session_id, event).await?;
                if action == Action::Exit {
                    return Ok(StreamOutcome::Exited);
                }
                follow_log(app, client, cp_url, log_events);
                redraw(terminal, app)?;
            }
            item = stream.next() => match item {
                Some(Ok(sse)) => match crew_frame(&sse) {
                    Some(CrewFrame::Ended(_)) => return Ok(StreamOutcome::Ended),
                    Some(frame) => {
                        app.state.crew.apply(frame);
                        redraw(terminal, app)?;
                    }
                    None => {}
                },
                Some(Err(_)) | None => return Ok(StreamOutcome::Reconnect),
            },
            item = next_log_frame(&mut log_events.stream) => {
                match (item, &mut app.state.log) {
                    (Some(Ok(sse)), Some(log)) => apply_log_sse(log, &sse),
                    _ => log_events.stream = None,
                }
                redraw(terminal, app)?;
            }
            opened = log_opening(&mut log_events.opening) => {
                log_opened(app, log_events, opened);
                redraw(terminal, app)?;
            }
            _ = tick.tick() => {
                follow_log(app, client, cp_url, log_events);
                if app.state.crew.root().is_some_and(|root| elapsed_secs(root, now_ms()).is_some()) {
                    redraw(terminal, app)?;
                }
            }
            _ = &mut *stop_rx => return Ok(StreamOutcome::Exited),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Continue,
    Exit,
}

async fn handle_term_event(
    app: &mut App,
    client: &reqwest::Client,
    cp_url: &str,
    session_id: &str,
    event: TermEvent,
) -> anyhow::Result<Action> {
    match event {
        TermEvent::Key(key) if key.kind == KeyEventKind::Press => {
            handle_key(app, client, cp_url, session_id, key).await
        }
        TermEvent::Paste(text) => {
            push_input(&mut app.state, &text);
            Ok(Action::Continue)
        }
        _ => Ok(Action::Continue),
    }
}

async fn handle_key(
    app: &mut App,
    client: &reqwest::Client,
    cp_url: &str,
    session_id: &str,
    key: KeyEvent,
) -> anyhow::Result<Action> {
    if app.watching_child() && handle_view_key(app, &key) {
        return Ok(Action::Continue);
    }
    if app.watching_child() {
        // A child's thread or log offers no input: the view keys, scroll
        // keys, the console, the lead's interrupt and quit work, and every
        // other key is ignored so nothing typed there reaches the lead.
        return match key.code {
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                interrupt(app, client, cp_url, session_id).await;
                Ok(Action::Continue)
            }
            KeyCode::Char('q') if key.modifiers.contains(KeyModifiers::CONTROL) => Ok(Action::Exit),
            KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                app.show_console = !app.show_console;
                Ok(Action::Continue)
            }
            KeyCode::PageUp => {
                app.follow = false;
                app.scroll = app.scroll.saturating_sub(app.viewport.max(1) as usize);
                Ok(Action::Continue)
            }
            KeyCode::PageDown => {
                app.follow = false;
                app.scroll = app.scroll.saturating_add(app.viewport.max(1) as usize);
                if app.scroll >= app.max_scroll {
                    app.follow = true;
                }
                Ok(Action::Continue)
            }
            KeyCode::End => {
                app.follow = true;
                Ok(Action::Continue)
            }
            _ => Ok(Action::Continue),
        };
    }
    if app.pick_persona {
        // The picker owns the keys while it is open: arrows move the
        // highlight, Enter switches the persona, Esc closes it.
        return match key.code {
            KeyCode::Esc => {
                app.pick_persona = false;
                Ok(Action::Continue)
            }
            KeyCode::Up => {
                if !app.personas.is_empty() {
                    app.pick_index = app.pick_index.saturating_sub(1);
                }
                Ok(Action::Continue)
            }
            KeyCode::Down => {
                if !app.personas.is_empty() {
                    app.pick_index = (app.pick_index + 1).min(app.personas.len() - 1);
                }
                Ok(Action::Continue)
            }
            KeyCode::Enter => {
                let persona = app
                    .personas
                    .get(app.pick_index.min(app.personas.len().saturating_sub(1)))
                    .cloned();
                app.pick_persona = false;
                if let Some(persona) = persona {
                    switch_persona(app, client, cp_url, session_id, &persona.name).await;
                }
                Ok(Action::Continue)
            }
            _ => Ok(Action::Continue),
        };
    }
    if handle_view_key(app, &key) {
        return Ok(Action::Continue);
    }
    match key.code {
        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            interrupt(app, client, cp_url, session_id).await;
            Ok(Action::Continue)
        }
        KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            app.show_console = !app.show_console;
            Ok(Action::Continue)
        }
        KeyCode::Char('o') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            open_persona_picker(app);
            Ok(Action::Continue)
        }
        KeyCode::Char('p') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            toggle_permission(app, client, cp_url, session_id).await;
            Ok(Action::Continue)
        }
        KeyCode::Char('q') if key.modifiers.contains(KeyModifiers::CONTROL) => Ok(Action::Exit),
        // Ctrl-R sends the input as a redirect: "new instruction, not an
        // answer", for when a child's surfaced question is on screen. With an
        // empty input while a question is live it rejects the question
        // instead: the durable note lands in the transcript and the session
        // keeps waiting for the user's next message.
        KeyCode::Char('r') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            if app.state.input.is_empty() && app.state.crew.question.is_some() {
                reject_question(app, client, cp_url, session_id).await;
                Ok(Action::Continue)
            } else {
                submit_input(app, client, cp_url, session_id, true).await
            }
        }
        // Esc interrupts like Ctrl-C; Ctrl-Q and /exit quit.
        KeyCode::Esc => {
            interrupt(app, client, cp_url, session_id).await;
            Ok(Action::Continue)
        }
        KeyCode::Enter => submit_input(app, client, cp_url, session_id, false).await,
        KeyCode::Backspace | KeyCode::Delete => {
            app.state.input.pop();
            Ok(Action::Continue)
        }
        // Up and Down recall previous inputs; PgUp/PgDn scroll the transcript.
        KeyCode::Up => {
            app.history_up();
            Ok(Action::Continue)
        }
        KeyCode::Down => {
            app.history_down();
            Ok(Action::Continue)
        }
        KeyCode::PageUp => {
            app.follow = false;
            app.scroll = app.scroll.saturating_sub(app.viewport.max(1) as usize);
            Ok(Action::Continue)
        }
        KeyCode::PageDown => {
            app.follow = false;
            app.scroll = app.scroll.saturating_add(app.viewport.max(1) as usize);
            if app.scroll >= app.max_scroll {
                app.follow = true;
            }
            Ok(Action::Continue)
        }
        KeyCode::End => {
            app.follow = true;
            Ok(Action::Continue)
        }
        KeyCode::Char(c) => {
            push_input(&mut app.state, &c.to_string());
            Ok(Action::Continue)
        }
        _ => Ok(Action::Continue),
    }
}

/// The view a key switches to. Alt+1 to Alt+5 and F1 to F5 always do; a bare
/// digit does only where there is no input box, so a message can start with
/// a digit.
fn view_for_key(key: &KeyEvent, bare_digits: bool) -> Option<View> {
    let number = match key.code {
        KeyCode::F(number @ 1..=5) => number as usize,
        KeyCode::Char(digit @ '1'..='5')
            if key.modifiers.contains(KeyModifiers::ALT)
                || (bare_digits && key.modifiers.is_empty()) =>
        {
            digit as usize - '0' as usize
        }
        _ => return None,
    };
    Some(View::KEYED[number - 1])
}

/// Handles the keys the views own: the view keys, Crew's arrows and Enter,
/// Esc from a child's thread or log back to Crew, and the Files view's
/// arrows, Enter and Esc. Returns true when the key was used.
fn handle_view_key(app: &mut App, key: &KeyEvent) -> bool {
    if let Some(view) = view_for_key(key, app.watching_child()) {
        app.show_view(view);
        return true;
    }
    match (app.main_view(), key.code) {
        (View::Crew, KeyCode::Up | KeyCode::Down) => {
            app.move_pick(key.code == KeyCode::Down);
            true
        }
        // Enter with a typed message still sends it.
        (View::Crew, KeyCode::Enter) if app.state.input.is_empty() => {
            let picked = app.picked.clone();
            app.open_member(&picked);
            true
        }
        // The root's log keeps Esc as the interrupt.
        (View::Thread | View::Log, KeyCode::Esc) if app.watching_child() => {
            app.show_view(View::Crew);
            true
        }
        (View::Files, KeyCode::Up) => {
            app.file_selected = app.file_selected.saturating_sub(1);
            true
        }
        (View::Files, KeyCode::Down) => {
            if app.file_selected + 1 < app.state.crew.files.len() {
                app.file_selected += 1;
            }
            true
        }
        // Enter with a typed message still sends it.
        (View::Files, KeyCode::Enter)
            if app.state.input.is_empty() && !app.state.crew.files.is_empty() =>
        {
            app.file_detail = true;
            true
        }
        (View::Files, KeyCode::Esc) if app.file_detail => {
            app.file_detail = false;
            true
        }
        _ => false,
    }
}

async fn submit_input(
    app: &mut App,
    client: &reqwest::Client,
    cp_url: &str,
    session_id: &str,
    as_redirect: bool,
) -> anyhow::Result<Action> {
    // Sending a message is the user saying "look at what comes next", so the
    // transcript returns to the newest rows even after a manual scroll-up.
    app.follow = true;
    let content = std::mem::take(&mut app.state.input);
    match persona_switch_target(&content) {
        Some(persona) => {
            app.history_submit(&content);
            switch_persona(app, client, cp_url, session_id, &persona).await;
            Ok(Action::Continue)
        }
        None => match content.as_str() {
            "/exit" => Ok(Action::Exit),
            "/permission" => {
                toggle_permission(app, client, cp_url, session_id).await;
                Ok(Action::Continue)
            }
            "/persona" => {
                open_persona_picker(app);
                Ok(Action::Continue)
            }
            _ => {
                if !content.is_empty() {
                    app.history_submit(&content);
                    send_message(app, client, cp_url, session_id, &content, as_redirect).await;
                }
                Ok(Action::Continue)
            }
        },
    }
}

/// The persona named by a `/persona <name>` input. A bare `/persona` or any
/// other input returns None, so a stray `/persona xyzzy` never reaches the
/// model as a chat message.
fn persona_switch_target(content: &str) -> Option<String> {
    let name = content.strip_prefix("/persona ")?.trim();
    if name.is_empty() {
        return None;
    }
    Some(name.to_string())
}

/// Opens the persona picker over the transcript, highlighting the session's
/// current persona when it is in the catalog.
fn open_persona_picker(app: &mut App) {
    app.pick_persona = true;
    app.pick_index = app
        .personas
        .iter()
        .position(|persona| {
            app.state
                .crew
                .root()
                .is_some_and(|root| root.persona == persona.name)
        })
        .unwrap_or(0);
}

/// Why a request failed: the server's error message for an error status, or
/// the transport error. None when it succeeded.
async fn request_failure(result: reqwest::Result<reqwest::Response>) -> Option<String> {
    let response = match result {
        Ok(response) if response.status().is_success() => return None,
        Ok(response) => response,
        Err(error) => return Some(error.to_string()),
    };
    let status = response.status();
    match response.text().await {
        Ok(text) if !text.is_empty() => Some(error_message(&text)),
        _ => Some(status.to_string()),
    }
}

/// Sends the input as a session message. `redirect` marks it as a new
/// instruction rather than an answer, which matters while a surfaced child
/// ask is pending: an answer routes mechanically to the child that asked, and
/// a redirect wakes the root model instead.
async fn send_message(
    app: &mut App,
    client: &reqwest::Client,
    cp_url: &str,
    session_id: &str,
    content: &str,
    redirect: bool,
) {
    let send = tokio::time::timeout(
        REQUEST_TIMEOUT,
        client
            .post(format!("{cp_url}/api/v1/sessions/{session_id}/messages"))
            .json(&serde_json::json!({ "content": content, "redirect": redirect }))
            .send(),
    )
    .await;
    let Ok(result) = send else {
        app.state.note("request timed out");
        return;
    };
    if let Some(failure) = request_failure(result).await {
        app.state.note(format!("send failed: {failure}"));
    }
}

async fn reject_question(app: &mut App, client: &reqwest::Client, cp_url: &str, session_id: &str) {
    // The durable note the reject endpoint appends comes back over the event
    // stream as a Rejected line; only a failure needs a local status line.
    let send = tokio::time::timeout(
        REQUEST_TIMEOUT,
        client
            .post(format!("{cp_url}/api/v1/sessions/{session_id}/reject"))
            .send(),
    )
    .await;
    let Ok(result) = send else {
        app.state.note("request timed out");
        return;
    };
    if let Some(failure) = request_failure(result).await {
        app.state.note(format!("reject failed: {failure}"));
    }
}

async fn interrupt(app: &mut App, client: &reqwest::Client, cp_url: &str, session_id: &str) {
    let send = tokio::time::timeout(
        REQUEST_TIMEOUT,
        client
            .post(format!("{cp_url}/api/v1/sessions/{session_id}/interrupt"))
            .send(),
    )
    .await;
    let Ok(result) = send else {
        app.state.note("request timed out");
        return;
    };
    if let Some(failure) = request_failure(result).await {
        app.state.note(format!("interrupt failed: {failure}"));
    }
}

async fn toggle_permission(
    app: &mut App,
    client: &reqwest::Client,
    cp_url: &str,
    session_id: &str,
) {
    let current = app
        .state
        .crew
        .root()
        .map_or(Permission::ReadOnly, |root| root.permission);
    let next = match current {
        Permission::ReadOnly => Permission::ReadWrite,
        Permission::ReadWrite => Permission::ReadOnly,
    };
    let send = tokio::time::timeout(
        REQUEST_TIMEOUT,
        client
            .patch(format!("{cp_url}/api/v1/sessions/{session_id}"))
            .json(&serde_json::json!({ "permission": next }))
            .send(),
    )
    .await;
    let Ok(result) = send else {
        app.state.note("request timed out");
        return;
    };
    match request_failure(result).await {
        Some(failure) => app
            .state
            .note(format!("permission change failed: {failure}")),
        // The next `members` frame confirms it; until then a second toggle
        // starts from the new value.
        None => {
            let root_id = app.state.crew.root_id.clone();
            if let Some(root) = app.state.crew.members.iter_mut().find(|m| m.id == root_id) {
                root.permission = next;
            }
        }
    }
}

async fn switch_persona(
    app: &mut App,
    client: &reqwest::Client,
    cp_url: &str,
    session_id: &str,
    persona: &str,
) {
    let send = tokio::time::timeout(
        REQUEST_TIMEOUT,
        client
            .patch(format!("{cp_url}/api/v1/sessions/{session_id}"))
            .json(&serde_json::json!({ "persona": persona }))
            .send(),
    )
    .await;
    let Ok(result) = send else {
        app.state.note("request timed out");
        return;
    };
    if let Some(failure) = request_failure(result).await {
        app.state.note(format!("persona switch failed: {failure}"));
    }
}

/// Fetches the configured personas for the picker. A miss keeps the picker
/// out of the way and explains itself when invoked.
async fn fetch_personas(client: &reqwest::Client, cp_url: &str, app: &mut App) {
    let send = tokio::time::timeout(
        REQUEST_TIMEOUT,
        client.get(format!("{cp_url}/api/v1/personas")).send(),
    )
    .await;
    let result = match send {
        Ok(result) => result.and_then(reqwest::Response::error_for_status),
        Err(_) => {
            app.persona_error = Some("request timed out".into());
            return;
        }
    };
    match result {
        Ok(response) => match response.json::<Vec<PersonaSummary>>().await {
            Ok(personas) => app.personas = personas,
            Err(error) => app.persona_error = Some(format!("failed to parse personas: {error}")),
        },
        Err(error) => app.persona_error = Some(format!("failed to fetch personas: {error}")),
    }
}

/// Renders the current frame.
fn redraw(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
) -> anyhow::Result<()> {
    terminal
        .draw(|frame| draw(frame, app))
        .context("failed to render the terminal")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use bosun_common::crew::Crew;
    use bosun_common::crew::CrewQuestion;
    use bosun_common::crew::Item;
    use bosun_common::crew::ItemBody;
    use bosun_common::crew::fixtures::view;
    use bosun_common::session::ChildEventKind;
    use bosun_common::session::Message;
    use bosun_common::session::SessionState;
    use serde_json::json;

    use super::*;

    #[test]
    fn wrap_hard_breaks_words_longer_than_the_width() {
        assert_eq!(wrap_text("abcdefghij", 5), vec!["abcde", "fghij"]);
        assert_eq!(wrap_text("abcdefghijk", 5), vec!["abcde", "fghij", "k"]);
        assert_eq!(
            wrap_text("one abcdefghij two", 5),
            vec!["one", "abcde", "fghij", "two"]
        );
        assert_eq!(wrap_text("ab", 5), vec!["ab"]);
    }

    #[test]
    fn tool_results_render_json_content_as_readable_lines() {
        assert_eq!(output_text(&json!("plain")), "plain");
        assert_eq!(
            output_text(&json!({ "stdout": "hi", "stderr": "", "exit_code": 0 })),
            "exit_code: 0\nstderr: \nstdout: hi"
        );
        assert_eq!(output_text(&json!({ "content": "a\nb" })), "content: a\nb");
        assert_eq!(
            output_text(&json!({ "paths": ["a", "b"] })),
            "paths: - a\n- b"
        );
        assert_eq!(
            output_text(&json!([{ "line": 1, "path": "a.rs", "text": "fn" }])),
            "- line: 1\npath: a.rs\ntext: fn"
        );
    }

    #[test]
    fn tool_results_are_cut_to_the_inline_limit() {
        let long = "x".repeat(MAX_INLINE_CHARS + 10);
        let rendered = output_text(&json!({ "content": long }));
        assert_eq!(rendered.chars().count(), MAX_INLINE_CHARS + 1);
        assert!(rendered.ends_with('…'));
    }

    fn row_texts(rows: &[(LineKind, Vec<Span<'static>>)]) -> Vec<String> {
        rows.iter()
            .map(|(_, spans)| TuiLine::from(spans.clone()).to_string())
            .collect()
    }

    /// Whether the row leads with an `HH:MM:SS ` gutter: two digits, a colon,
    /// two digits, a colon, two digits and a space. The shape alone, because
    /// the clock a machine renders is its own.
    fn leads_with_a_clock(row: &str) -> bool {
        let digit = |c: char| c.is_ascii_digit();
        let shape: Vec<char> = row.chars().take(TIME_GUTTER_WIDTH).collect();
        shape.len() == TIME_GUTTER_WIDTH
            && digit(shape[0])
            && digit(shape[1])
            && shape[2] == ':'
            && digit(shape[3])
            && digit(shape[4])
            && shape[5] == ':'
            && digit(shape[6])
            && digit(shape[7])
            && shape[8] == ' '
    }

    #[test]
    fn transcript_rows_align_each_kind_and_include_the_delta() {
        let mut state = SessionLog::new("s1");
        state.push_line(Line {
            kind: LineKind::User,
            text: "hello".into(),
            at_ms: None,
        });
        state.push_line(Line {
            kind: LineKind::ToolCall,
            text: "shell {\"cmd\":\"ls\"}".into(),
            at_ms: None,
        });
        state.push_line(Line {
            kind: LineKind::Status,
            text: "state: waiting_for_input".into(),
            at_ms: None,
        });
        state.pending_delta = Some("streaming".into());

        let rows = rows_of(&state, 40);
        assert_eq!(
            row_texts(&rows),
            vec![
                "         you: hello",
                "           $ shell {\"cmd\":\"ls\"}",
                "         ── state: waiting_for_input",
                "         streaming",
            ]
        );
        let kinds: Vec<LineKind> = rows.iter().map(|(k, _)| *k).collect();
        assert_eq!(
            kinds,
            vec![
                LineKind::User,
                LineKind::ToolCall,
                LineKind::Status,
                LineKind::Assistant,
            ]
        );
    }

    #[test]
    fn transcript_rows_wrap_long_rows() {
        let mut state = SessionLog::new("s1");
        state.push_line(Line {
            kind: LineKind::Assistant,
            text: "one two three four".into(),
            at_ms: None,
        });
        // The gutter takes nine of the nineteen columns, so the text wraps at
        // ten.
        let rows = rows_of(&state, 19);
        assert_eq!(
            row_texts(&rows),
            vec!["         one two", "         three four"]
        );
    }

    #[test]
    fn assistant_rows_render_markdown() {
        let mut state = SessionLog::new("s1");
        state.push_line(Line {
            kind: LineKind::Assistant,
            text: "## Done\n\nIt **works** now.".into(),
            at_ms: None,
        });
        let rows = rows_of(&state, 40);
        assert_eq!(
            row_texts(&rows),
            vec!["         Done", "         ", "         It works now."]
        );
        let (kind, spans) = &rows[0];
        assert_eq!(*kind, LineKind::Assistant);
        // The dim gutter leads; the heading keeps its own style.
        assert_eq!(spans[0].style.fg, Some(Color::DarkGray));
        assert_eq!(spans[1].style.fg, Some(Color::Cyan));
        assert!(spans[1].style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn assistant_mermaid_fences_render_as_diagrams_in_the_transcript() {
        let mut state = SessionLog::new("s1");
        state.push_line(Line {
            kind: LineKind::Assistant,
            text: "```mermaid\nflowchart TD\n  A[Start] --> B[End]\n```".into(),
            at_ms: None,
        });
        let rows = row_texts(&rows_of(&state, 40));
        assert!(rows.iter().any(|row| row.contains('┌')), "{rows:?}");
        assert!(rows.iter().any(|row| row.contains("Start")), "{rows:?}");
        assert!(
            !rows.iter().any(|row| row.contains("flowchart")),
            "{rows:?}"
        );
    }

    #[test]
    fn a_diagram_times_only_its_first_row() {
        let mut state = SessionLog::new("s1");
        state.push_line(Line {
            kind: LineKind::Assistant,
            text: "```mermaid\nflowchart TD\n  A[Start] --> B[End]\n```".into(),
            at_ms: Some(1_700_000_000_000),
        });
        let rows = row_texts(&rows_of(&state, 40));
        assert!(rows.len() > 1);
        assert!(rows.iter().any(|row| row.contains('┌')), "{rows:?}");
        assert!(leads_with_a_clock(&rows[0]), "first row: {:?}", rows[0]);
        // The diagram's later rows carry blanks, like any wrapped row.
        assert!(!leads_with_a_clock(&rows[1]), "second row: {:?}", rows[1]);
    }

    #[test]
    fn a_table_times_only_its_first_row() {
        let mut state = SessionLog::new("s1");
        state.push_line(Line {
            kind: LineKind::Assistant,
            text: "| a | b |\n|---|---|\n| c | d |".into(),
            at_ms: Some(1_700_000_000_000),
        });
        let rows = row_texts(&rows_of(&state, 40));
        assert_eq!(rows.len(), 3);
        assert!(leads_with_a_clock(&rows[0]), "first row: {:?}", rows[0]);
        // The table's later rows carry blanks, like any wrapped row.
        assert!(!leads_with_a_clock(&rows[1]), "second row: {:?}", rows[1]);
        assert!(!leads_with_a_clock(&rows[2]), "third row: {:?}", rows[2]);
    }

    // The tests below pin fixed offsets: the local conversion itself is not
    // covered, because it follows the machine's timezone and an assertion on
    // the wall clock would pass or fail with the runner's zone. `time_gutter`
    // is covered through injected offsets instead.

    #[test]
    fn time_gutter_renders_the_stamp_at_the_given_offset() {
        // The wire stamp is UTC; the gutter renders the reader's offset.
        let west = FixedOffset::east_opt(-5 * 3600).unwrap();
        assert_eq!(time_gutter(1_700_000_000_000, west), "17:13:20 ");
        let east = FixedOffset::east_opt(2 * 3600).unwrap();
        assert_eq!(time_gutter(1_700_000_000_000, east), "00:13:20 ");
    }

    #[test]
    fn a_rendered_time_and_the_blank_gutter_are_both_time_gutter_width() {
        let zero = FixedOffset::east_opt(0).unwrap();
        assert_eq!(BLANK_GUTTER.chars().count(), TIME_GUTTER_WIDTH);
        assert_eq!(
            time_gutter(1_700_000_000_000, zero).chars().count(),
            TIME_GUTTER_WIDTH
        );
    }

    #[test]
    fn a_wrapped_entry_times_only_its_first_row() {
        // Nineteen columns leave five after the gutter and the "you: " prefix,
        // so the second row starts where the first one's text does.
        let rows = line_rows(
            LineKind::User,
            "hello world",
            "22:13:20 ",
            19,
            &mut DiagramCache::new(),
        );
        assert_eq!(
            row_texts(&rows),
            vec!["22:13:20 you: hello", "              world"]
        );
        assert_eq!(rows[0].1[0].style.fg, Some(Color::DarkGray));
        assert_eq!(rows[1].1[0].content, BLANK_GUTTER);
    }

    #[test]
    fn assistant_markdown_wraps_to_the_width_left_after_the_gutter() {
        // The text fits nineteen columns but not the ten left after the gutter.
        let rows = row_texts(&line_rows(
            LineKind::Assistant,
            "alpha beta gamma",
            "22:13:20 ",
            19,
            &mut DiagramCache::new(),
        ));
        assert_eq!(rows, vec!["22:13:20 alpha beta", "         gamma"]);
    }

    #[test]
    fn a_stamped_line_renders_a_clock_gutter_through_the_public_path() {
        let mut state = SessionLog::new("s1");
        state.push_line(Line {
            kind: LineKind::User,
            text: "hello world".into(),
            at_ms: Some(1_700_000_000_000),
        });
        state.pending_delta = Some("streaming".into());

        let rows = row_texts(&rows_of(&state, 19));
        assert_eq!(rows.len(), 3);
        assert!(leads_with_a_clock(&rows[0]), "first row: {:?}", rows[0]);
        assert!(!leads_with_a_clock(&rows[1]), "wrapped row: {:?}", rows[1]);
        assert!(!leads_with_a_clock(&rows[2]), "delta row: {:?}", rows[2]);
    }

    #[test]
    fn an_unstamped_line_renders_nine_blanks_in_the_gutter() {
        let mut state = SessionLog::new("s1");
        state.push_line(Line {
            kind: LineKind::User,
            text: "hello".into(),
            at_ms: None,
        });
        assert_eq!(row_texts(&rows_of(&state, 40)), vec!["         you: hello"]);
    }

    #[test]
    fn input_row_tails_a_long_input_and_reports_the_visible_length() {
        let (line, tail_len) = input_row("hello", 10);
        assert_eq!(line.to_string(), "> hello");
        assert_eq!(tail_len, 5);

        let (line, tail_len) = input_row(&"x".repeat(50), 10);
        let text = line.to_string();
        assert_eq!(text.chars().count(), 10, "the input tail fits the box");
        assert_eq!(tail_len, 8);
    }

    #[test]
    fn input_is_capped_at_max_input_chars() {
        let mut state = ClientState::new(CrewState::default());
        state.input = "x".repeat(MAX_INPUT_CHARS);
        push_input(&mut state, "y");
        assert_eq!(state.input.chars().count(), MAX_INPUT_CHARS);
        assert_eq!(note_texts(&state), ["input limit reached"]);
    }

    #[test]
    fn paste_is_trimmed_to_fit_the_input_cap() {
        let mut state = ClientState::new(CrewState::default());
        state.input = "x".repeat(MAX_INPUT_CHARS - 3);
        push_input(&mut state, "abcdef");
        assert_eq!(state.input, "x".repeat(MAX_INPUT_CHARS - 3) + "abc");
        assert_eq!(note_texts(&state), ["input limit reached"]);
    }

    #[test]
    fn durable_text_supersedes_the_pending_delta() {
        let mut state = SessionLog::new("s1");
        state.apply_delta("building");
        state.apply_delta(" the crate");
        assert_eq!(state.pending_delta.as_deref(), Some("building the crate"));

        let event = Event::Message {
            at_ms: None,
            message: Message {
                role: Role::Assistant,
                block: Block::Text {
                    text: "building the crate".into(),
                },
            },
        };
        assert!(state.apply_event(1, &event));
        assert_eq!(state.pending_delta, None);
        assert_eq!(
            state.lines,
            vec![Line {
                kind: LineKind::Assistant,
                text: "building the crate".into(),
                at_ms: None,
            }]
        );
    }

    #[test]
    fn state_events_clear_the_pending_delta_at_turn_boundaries() {
        let mut state = SessionLog::new("s1");

        // An interrupted turn never commits text, so its delta must not
        // linger on screen.
        state.apply_delta("phantom text");
        let interrupted = Event::State {
            at_ms: None,
            state: SessionState::Interrupted,
            interrupt_cause: None,
        };
        assert!(state.apply_event(1, &interrupted));
        assert_eq!(state.pending_delta, None);

        // Deltas from the prior turn are cleared before the next turn's
        // deltas append.
        state.apply_delta("stale text");
        let running = Event::State {
            at_ms: None,
            state: SessionState::Running,
            interrupt_cause: None,
        };
        assert!(state.apply_event(2, &running));
        assert_eq!(state.pending_delta, None);

        state.apply_delta("fresh text");
        assert_eq!(state.pending_delta.as_deref(), Some("fresh text"));
    }

    #[test]
    fn the_log_reads_live_and_durable_frames() {
        let mut state = SessionLog::new("s1");
        apply_log_sse(
            &mut state,
            &SseEvent {
                event: Some("delta".into()),
                data: r#"{"text":"hel"}"#.into(),
            },
        );
        apply_log_sse(
            &mut state,
            &SseEvent {
                event: Some("delta".into()),
                data: r#"{"text":"lo"}"#.into(),
            },
        );
        assert_eq!(state.pending_delta.as_deref(), Some("hello"));
        apply_log_sse(
            &mut state,
            &SseEvent {
                event: None,
                data: r#"{"seq":1,"event":{"kind":"state","state":"running"}}"#.into(),
            },
        );
        assert_eq!(state.last_seq, 0, "a frame without a name is skipped");

        apply_log_sse(
            &mut state,
            &SseEvent {
                event: Some("event".into()),
                data: r#"{"seq":1,"event":{"kind":"message","message":{"role":"assistant","block":{"kind":"text","text":"hello"}}}}"#
                    .into(),
            },
        );
        assert_eq!(state.pending_delta, None);
        assert_eq!(state.last_seq, 1);
        assert_eq!(
            state.lines,
            vec![Line {
                kind: LineKind::Assistant,
                text: "hello".into(),
                at_ms: None,
            }]
        );
    }

    #[test]
    fn the_log_takes_an_activity_frame_without_a_transcript_line() {
        let mut state = SessionLog::new("s1");
        apply_log_sse(
            &mut state,
            &SseEvent {
                event: Some("event".into()),
                data: r#"{"seq":1,"event":{"kind":"activity","at_ms":1700000000000,"phase":"request_sent","model":"alpha","provider":"x"}}"#
                    .into(),
            },
        );
        assert_eq!(state.activities.len(), 1);
        assert_eq!(state.activities[0].at_ms, 1_700_000_000_000);
        assert_eq!(
            state.activities[0].phase,
            ActivityPhase::RequestSent {
                model: "alpha".into(),
                provider: "x".into(),
            }
        );
        assert!(state.lines.is_empty(), "activity adds no transcript line");
    }

    #[test]
    fn event_lines_draw_the_context_size_note_as_the_loop_words_it() {
        let note = Event::Message {
            at_ms: None,
            message: Message {
                role: Role::Assistant,
                block: Block::ContextSize {
                    tokens: 600_000,
                    window: 1_000_000,
                    compact_at: 950_000,
                },
            },
        };
        // The terminal's copy of the wording: the loop's line, the pane's line
        // and this one say the same thing, and a change to one of them has to be
        // made in the others.
        assert_eq!(
            event_lines(&note),
            vec![Line {
                kind: LineKind::ContextSize,
                text: "context: 600000 / 1000000 tokens (60%), compaction at 950000".into(),
                at_ms: None,
            }]
        );
    }

    #[test]
    fn event_lines_maps_each_durable_event_kind() {
        let text = Event::Message {
            at_ms: None,
            message: Message {
                role: Role::User,
                block: Block::Text { text: "go".into() },
            },
        };
        assert_eq!(
            event_lines(&text),
            vec![Line {
                kind: LineKind::User,
                text: "go".into(),
                at_ms: None,
            }]
        );

        let call = Event::Message {
            at_ms: None,
            message: Message {
                role: Role::Assistant,
                block: Block::ToolCall {
                    id: "1".into(),
                    name: "shell".into(),
                    args: json!({"cmd": "ls"}),
                    continues_completion: false,
                },
            },
        };
        assert_eq!(
            event_lines(&call),
            vec![Line {
                kind: LineKind::ToolCall,
                text: "shell {\"cmd\":\"ls\"}".into(),
                at_ms: None,
            }]
        );

        let result = Event::Message {
            at_ms: None,
            message: Message {
                role: Role::User,
                block: Block::ToolResult {
                    id: "1".into(),
                    name: "shell".into(),
                    is_error: false,
                    content: json!("ok"),
                },
            },
        };
        assert_eq!(
            event_lines(&result),
            vec![Line {
                kind: LineKind::ToolResult,
                text: "shell ok".into(),
                at_ms: None,
            }]
        );

        let error = Event::Message {
            at_ms: None,
            message: Message {
                role: Role::User,
                block: Block::ToolResult {
                    id: "1".into(),
                    name: "shell".into(),
                    is_error: true,
                    content: json!("boom"),
                },
            },
        };
        assert_eq!(
            event_lines(&error),
            vec![Line {
                kind: LineKind::ToolResult,
                text: "error: shell boom".into(),
                at_ms: None,
            }]
        );

        let ask = Event::Message {
            at_ms: None,
            message: Message {
                role: Role::Assistant,
                block: Block::Ask {
                    message: "pick".into(),
                    options: vec!["a".into(), "b".into()],
                    child_id: None,
                    answer: None,
                    origin: None,
                },
            },
        };
        assert_eq!(
            event_lines(&ask),
            vec![Line {
                kind: LineKind::Ask,
                text: "pick [a, b]".into(),
                at_ms: None,
            }]
        );

        let bound_ask = Event::Message {
            at_ms: None,
            message: Message {
                role: Role::Assistant,
                block: Block::Ask {
                    message: "may I push?".into(),
                    options: vec!["yes".into(), "no".into()],
                    child_id: Some("explorer-1".into()),
                    answer: None,
                    origin: None,
                },
            },
        };
        assert_eq!(
            event_lines(&bound_ask),
            vec![Line {
                kind: LineKind::Ask,
                text: "child explorer-1: may I push? [yes, no]".into(),
                at_ms: None,
            }]
        );

        let summary = Event::Message {
            at_ms: None,
            message: Message {
                role: Role::Assistant,
                block: Block::Summary {
                    text: "compacted".into(),
                },
            },
        };
        assert_eq!(
            event_lines(&summary),
            vec![Line {
                kind: LineKind::Summary,
                text: "compacted".into(),
                at_ms: None,
            }]
        );

        let child_report = Event::Message {
            at_ms: None,
            message: Message {
                role: Role::Assistant,
                block: Block::ChildEvent {
                    child_id: "explorer-1".into(),
                    kind: ChildEventKind::Report,
                    text: "found it".into(),
                    origin: None,
                },
            },
        };
        assert_eq!(
            event_lines(&child_report),
            vec![Line {
                kind: LineKind::ChildEvent,
                text: "child explorer-1 reported: found it".into(),
                at_ms: None,
            }]
        );

        let state = Event::State {
            at_ms: None,
            state: SessionState::WaitingForInput,
            interrupt_cause: None,
        };
        assert_eq!(
            event_lines(&state),
            vec![Line {
                kind: LineKind::Status,
                text: "state: waiting_for_input".into(),
                at_ms: None,
            }]
        );

        let permission = Event::Permission {
            at_ms: None,
            permission: Permission::ReadOnly,
        };
        assert_eq!(
            event_lines(&permission),
            vec![Line {
                kind: LineKind::Status,
                text: "permission: read_only".into(),
                at_ms: None,
            }]
        );

        let model = Event::ModelCall {
            at_ms: None,
            model: "alpha".into(),
            provider: "x".into(),
            kind: "completion".into(),
            input_tokens: Some(10),
            cached_input_tokens: None,
            output_tokens: Some(2),
            cost: Some(0.01),
        };
        assert_eq!(
            event_lines(&model),
            vec![Line {
                kind: LineKind::ModelCall,
                text: "alpha completion (10 in, 2 out, $0.0100)".into(),
                at_ms: None,
            }]
        );

        let cached = Event::ModelCall {
            at_ms: None,
            model: "alpha".into(),
            provider: "x".into(),
            kind: "completion".into(),
            input_tokens: Some(10),
            cached_input_tokens: Some(8),
            output_tokens: Some(2),
            cost: None,
        };
        assert_eq!(
            event_lines(&cached),
            vec![Line {
                kind: LineKind::ModelCall,
                text: "alpha completion (10 in, 8 cached, 2 out)".into(),
                at_ms: None,
            }]
        );

        let activity = Event::Activity {
            at_ms: 1_700_000_000_000,
            phase: ActivityPhase::WakeStarted,
        };
        assert_eq!(
            event_lines(&activity),
            Vec::new(),
            "activity never becomes a transcript line"
        );
    }

    #[test]
    fn event_lines_carry_the_events_time() {
        let stamped = Event::Message {
            at_ms: Some(1_700_000_000_000),
            message: Message {
                role: Role::User,
                block: Block::Text { text: "go".into() },
            },
        };
        assert_eq!(
            event_lines(&stamped),
            vec![Line {
                kind: LineKind::User,
                text: "go".into(),
                at_ms: Some(1_700_000_000_000),
            }]
        );

        // An event the store wrote before it stamped events has no time.
        let unstamped = Event::State {
            at_ms: None,
            state: SessionState::Running,
            interrupt_cause: None,
        };
        assert_eq!(event_lines(&unstamped)[0].at_ms, None);
    }

    #[test]
    fn event_lines_carry_the_events_time_on_every_kind_that_renders() {
        let at_ms = Some(1_700_000_000_000);
        let assistant_message = |block: Block| Event::Message {
            at_ms,
            message: Message {
                role: Role::Assistant,
                block,
            },
        };
        let events = [
            // Every Message block that reaches the transcript, plus the
            // rejection marker, which is user text with a reserved body.
            Event::Message {
                at_ms,
                message: Message {
                    role: Role::User,
                    block: Block::Text { text: "go".into() },
                },
            },
            Event::Message {
                at_ms,
                message: Message {
                    role: Role::User,
                    block: Block::Text {
                        text: USER_REJECTED_TEXT.into(),
                    },
                },
            },
            assistant_message(Block::ToolCall {
                id: "1".into(),
                name: "shell".into(),
                args: json!({ "cmd": "ls" }),
                continues_completion: false,
            }),
            assistant_message(Block::ToolResult {
                id: "1".into(),
                name: "shell".into(),
                is_error: true,
                content: json!("boom"),
            }),
            assistant_message(Block::Ask {
                message: "pick".into(),
                options: vec!["a".into(), "b".into()],
                child_id: Some("explorer-1".into()),
                answer: None,
                origin: None,
            }),
            assistant_message(Block::Reasoning {
                text: "thinking".into(),
            }),
            assistant_message(Block::Summary {
                text: "compacted".into(),
            }),
            assistant_message(Block::ChildEvent {
                child_id: "explorer-1".into(),
                kind: ChildEventKind::Report,
                text: "found it".into(),
                origin: None,
            }),
            Event::State {
                at_ms,
                state: SessionState::Running,
                interrupt_cause: None,
            },
            Event::Permission {
                at_ms,
                permission: Permission::ReadOnly,
            },
            Event::Persona {
                at_ms,
                persona: "reviewer".into(),
            },
            Event::ModelCall {
                at_ms,
                model: "alpha".into(),
                provider: "x".into(),
                kind: "completion".into(),
                input_tokens: Some(10),
                cached_input_tokens: None,
                output_tokens: Some(2),
                cost: Some(0.01),
            },
        ];
        for event in &events {
            let lines = event_lines(event);
            assert!(!lines.is_empty(), "{event:?} contributes a line");
            for line in lines {
                assert_eq!(
                    line.at_ms, at_ms,
                    "{event:?} carries its time onto the {:?} line",
                    line.kind
                );
            }
        }
    }

    #[test]
    fn apply_event_records_an_activity_and_adds_no_transcript_line() {
        let mut state = SessionLog::new("s1");
        let activity = Event::Activity {
            at_ms: 1_700_000_000_000,
            phase: ActivityPhase::RequestSent {
                model: "alpha".into(),
                provider: "x".into(),
            },
        };
        assert!(state.apply_event(1, &activity));
        assert_eq!(state.activities.len(), 1);
        assert_eq!(state.activities[0].at_ms, 1_700_000_000_000);
        assert_eq!(
            state.activities[0].phase,
            ActivityPhase::RequestSent {
                model: "alpha".into(),
                provider: "x".into(),
            }
        );
        assert!(state.lines.is_empty(), "activity adds no transcript line");
    }

    #[test]
    fn activity_buffer_drops_the_oldest_when_full() {
        let mut state = SessionLog::new("s1");
        for index in 0..MAX_ACTIVITIES + 1 {
            let event = Event::Activity {
                at_ms: index as u64,
                phase: ActivityPhase::WakeStarted,
            };
            assert!(state.apply_event(index as i64 + 1, &event));
        }
        assert_eq!(state.activities.len(), MAX_ACTIVITIES);
        assert_eq!(
            state.activities[0].at_ms, 1,
            "the oldest activity is dropped"
        );
        assert_eq!(
            state.activities[MAX_ACTIVITIES - 1].at_ms,
            MAX_ACTIVITIES as u64,
            "the newest activity is kept"
        );
    }

    fn activity(at_ms: u64, phase: ActivityPhase) -> ActivityRecord {
        ActivityRecord { at_ms, phase }
    }

    #[test]
    fn phase_detail_names_each_phase() {
        let cases = [
            (ActivityPhase::WakeStarted, ""),
            (
                ActivityPhase::WakeDropped {
                    reason: "redundant".into(),
                },
                "redundant",
            ),
            (
                ActivityPhase::RequestSent {
                    model: "alpha".into(),
                    provider: "x".into(),
                },
                "alpha via x",
            ),
            (ActivityPhase::FirstToken { latency_ms: 120 }, "120ms"),
            (
                ActivityPhase::ResponseComplete {
                    stop_reason: "stop_response".into(),
                },
                "stop_response",
            ),
            (
                ActivityPhase::ToolStarted {
                    name: "shell".into(),
                    target: None,
                },
                "shell",
            ),
            (
                ActivityPhase::ToolFinished {
                    name: "shell".into(),
                    ok: false,
                    elapsed_ms: 12,
                },
                "shell failed 12ms",
            ),
            (
                ActivityPhase::EmptyRetry {
                    attempt: 2,
                    limit: 3,
                    reason: "empty".into(),
                },
                "2/3 empty",
            ),
            (
                ActivityPhase::CompactionStarted { input_tokens: 900 },
                "900 in",
            ),
            (
                ActivityPhase::CompactionFinished {
                    retired_messages: 4,
                },
                "4 retired",
            ),
        ];
        for (phase, expected) in cases {
            assert_eq!(phase_detail(&phase), expected);
        }
    }

    #[test]
    fn console_rows_render_detail_and_a_duration_after_the_first() {
        let rows = console_rows(
            &[
                activity(
                    1_000,
                    ActivityPhase::RequestSent {
                        model: "alpha".into(),
                        provider: "x".into(),
                    },
                ),
                activity(
                    3_500,
                    ActivityPhase::ToolFinished {
                        name: "file_read".into(),
                        ok: true,
                        elapsed_ms: 250,
                    },
                ),
                activity(
                    9_000,
                    ActivityPhase::CompactionFinished {
                        retired_messages: 4,
                    },
                ),
            ],
            80,
        );
        assert_eq!(rows.len(), 3, "one row per activity");
        assert_eq!(rows[0], "awaiting model  alpha via x");
        assert_eq!(rows[1], "ran tool file_read  file_read ok 250ms  +2s");
        assert_eq!(rows[2], "finishing compaction  4 retired  +5s");
    }

    #[test]
    fn console_rows_name_a_dropped_wake() {
        let rows = console_rows(
            &[activity(
                1_000,
                ActivityPhase::WakeDropped {
                    reason: "redundant".into(),
                },
            )],
            80,
        );
        assert_eq!(rows, vec!["wake dropped  redundant"]);
    }

    #[test]
    fn console_rows_keep_the_duration_when_the_detail_is_long() {
        let width = 40;
        let rows = console_rows(
            &[
                activity(0, ActivityPhase::WakeStarted),
                activity(
                    1_000,
                    ActivityPhase::RequestSent {
                        model: "a-very-long-model-name-that-will-not-fit".into(),
                        provider: "a-very-long-provider-name".into(),
                    },
                ),
            ],
            width,
        );
        assert!(
            rows[1].chars().count() <= width,
            "the row fits the console width: {:?}",
            rows[1]
        );
        assert!(
            rows[1].starts_with("awaiting model"),
            "the phase label stays: {:?}",
            rows[1]
        );
        assert!(
            rows[1].ends_with("+1s"),
            "the duration survives a long detail: {:?}",
            rows[1]
        );
    }

    #[test]
    fn format_duration_switches_from_milliseconds_to_seconds() {
        assert_eq!(format_duration(0), "0ms");
        assert_eq!(format_duration(999), "999ms");
        assert_eq!(format_duration(1_000), "1s");
        assert_eq!(format_duration(12_400), "12s");
    }

    #[test]
    fn apply_event_skips_replayed_seq() {
        let mut state = SessionLog::new("s1");
        let event = Event::State {
            at_ms: None,
            state: SessionState::Running,
            interrupt_cause: None,
        };
        assert!(state.apply_event(5, &event));
        assert_eq!(state.last_seq, 5);
        assert_eq!(state.lines.len(), 1);

        assert!(!state.apply_event(5, &event));
        assert!(!state.apply_event(3, &event));
        assert_eq!(state.lines.len(), 1);

        assert!(state.apply_event(6, &event));
        assert_eq!(state.last_seq, 6);
        assert_eq!(state.lines.len(), 2);
    }

    fn ask_event(ask: Block, at_ms: Option<u64>) -> Event {
        Event::Message {
            at_ms,
            message: Message {
                role: Role::Assistant,
                block: ask,
            },
        }
    }

    #[test]
    fn a_resolved_ask_does_not_repeat_its_line() {
        let mut state = SessionLog::new("s1");

        let ask = Block::Ask {
            message: "may I push?".into(),
            options: vec!["yes".into(), "no".into()],
            child_id: Some("child-1".into()),
            answer: None,
            origin: None,
        };
        assert!(state.apply_event(1, &ask_event(ask.clone(), Some(1_700_000_000_000))));

        // Its answered form, appended durably by a routed answer, repeats the
        // surface, so it is not drawn as a second transcript line, even
        // though the replay is a later append and carries its own time.
        let answered = Block::Ask {
            message: "may I push?".into(),
            options: vec!["yes".into(), "no".into()],
            child_id: Some("child-1".into()),
            answer: Some("yes".into()),
            origin: None,
        };
        assert!(state.apply_event(2, &ask_event(answered, Some(1_700_000_005_000))));
        assert_eq!(state.lines.len(), 1, "the resolved ask does not duplicate");
        assert_eq!(state.lines[0].kind, LineKind::Ask);
        // The surface keeps its own time; the replay's time is dropped with it.
        assert_eq!(state.lines[0].at_ms, Some(1_700_000_000_000));
    }

    #[test]
    fn the_rejection_note_draws_as_a_user_action() {
        let mut state = SessionLog::new("s1");
        let ask = Block::Ask {
            message: "which approach?".into(),
            options: vec!["a".into(), "b".into()],
            child_id: None,
            answer: None,
            origin: None,
        };
        assert!(state.apply_event(1, &ask_event(ask, None)));

        let user_text = Event::Message {
            at_ms: None,
            message: Message {
                role: Role::User,
                block: Block::Text {
                    text: USER_REJECTED_TEXT.into(),
                },
            },
        };
        assert!(state.apply_event(2, &user_text));
        assert_eq!(
            state.lines.last(),
            Some(&Line {
                kind: LineKind::Rejected,
                text: USER_REJECTED_TEXT.to_string(),
                at_ms: None,
            }),
            "the rejection renders as a user action note, not a typed message"
        );
    }

    #[test]
    fn event_lines_renders_the_rejection_marker_as_a_rejection_line() {
        let marker = Event::Message {
            at_ms: None,
            message: Message {
                role: Role::User,
                block: Block::Text {
                    text: USER_REJECTED_TEXT.into(),
                },
            },
        };
        assert_eq!(
            event_lines(&marker),
            vec![Line {
                kind: LineKind::Rejected,
                text: USER_REJECTED_TEXT.to_string(),
                at_ms: None,
            }]
        );
        // Ordinary user text stays a user line.
        let plain = Event::Message {
            at_ms: None,
            message: Message {
                role: Role::User,
                block: Block::Text { text: "go".into() },
            },
        };
        assert_eq!(
            event_lines(&plain),
            vec![Line {
                kind: LineKind::User,
                text: "go".into(),
                at_ms: None,
            }]
        );
    }

    #[test]
    fn persona_events_render_as_a_status_line() {
        let persona = Event::Persona {
            at_ms: None,
            persona: "reviewer".into(),
        };
        assert_eq!(
            event_lines(&persona),
            vec![Line {
                kind: LineKind::Status,
                text: "persona: reviewer".into(),
                at_ms: None,
            }]
        );
    }

    #[test]
    fn warning_events_render_as_a_status_line() {
        let warning = Event::Warning {
            text: "MCP server srv-a is unavailable".into(),
        };
        assert_eq!(
            event_lines(&warning),
            vec![Line {
                kind: LineKind::Status,
                text: "warning: MCP server srv-a is unavailable".into(),
                at_ms: None,
            }]
        );
    }

    #[test]
    fn persona_switch_target_extracts_the_persona_name() {
        assert_eq!(
            persona_switch_target("/persona reviewer").as_deref(),
            Some("reviewer")
        );
        assert_eq!(
            persona_switch_target("/persona   reviewer  ").as_deref(),
            Some("reviewer"),
            "the name is trimmed"
        );
        assert_eq!(
            persona_switch_target("/persona"),
            None,
            "a bare command names nothing"
        );
        assert_eq!(
            persona_switch_target("/persona "),
            None,
            "a command with only whitespace names nothing"
        );
        assert_eq!(
            persona_switch_target("/personax reviewer"),
            None,
            "a lookalike word is not the command"
        );
        assert_eq!(
            persona_switch_target("switch to reviewer"),
            None,
            "plain text is not the command"
        );
    }

    fn summary(name: &str, description: &str, default: bool) -> PersonaSummary {
        PersonaSummary {
            name: name.into(),
            description: description.into(),
            default,
            avatar_seed: name.to_string(),
            picture_at_secs: None,
        }
    }

    #[test]
    fn open_persona_picker_highlights_the_sessions_persona() {
        let mut app = lone_app();
        app.personas = vec![
            summary("coder", "", false),
            summary("reviewer", "", true),
            summary("architect", "", false),
        ];
        app.state.crew.members[0].persona = "reviewer".into();

        open_persona_picker(&mut app);

        assert!(app.pick_persona, "the picker opens");
        assert_eq!(app.pick_index, 1, "the session's persona is highlighted");
    }

    #[test]
    fn open_persona_picker_falls_back_to_the_first_entry() {
        let mut app = lone_app();
        app.personas = vec![summary("coder", "", true)];
        app.state.crew.members[0].persona = "ghost".into();

        open_persona_picker(&mut app);

        assert!(app.pick_persona);
        assert_eq!(app.pick_index, 0, "a stranger persona starts at the top");
    }

    #[tokio::test]
    async fn persona_picker_switches_on_enter_and_closes_on_escape() {
        let client = reqwest::Client::new();
        let mut app = lone_app();
        app.personas = vec![summary("coder", "", true), summary("reviewer", "", false)];
        app.pick_persona = true;
        app.pick_index = 1;

        // Enter switches to the highlighted persona. The local test server
        // errors, so the line records the failure; the picker still closes.
        let action = handle_key(
            &mut app,
            &client,
            "http://x",
            "s1",
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        )
        .await
        .unwrap();
        assert_eq!(action, Action::Continue);
        assert!(
            !app.pick_persona,
            "Enter closes the picker and issues the switch"
        );

        // Esc closes the picker without a switch.
        app.pick_persona = true;
        let action = handle_key(
            &mut app,
            &client,
            "http://x",
            "s1",
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        )
        .await
        .unwrap();
        assert_eq!(action, Action::Continue);
        assert!(!app.pick_persona, "Esc closes the picker");
    }

    #[tokio::test]
    async fn persona_picker_arrows_move_the_highlight_within_bounds() {
        let client = reqwest::Client::new();
        let mut app = lone_app();
        app.personas = vec![summary("coder", "", true), summary("reviewer", "", false)];
        app.pick_persona = true;
        app.pick_index = 0;

        let down = KeyEvent::new(KeyCode::Down, KeyModifiers::NONE);
        handle_key(&mut app, &client, "http://x", "s1", down)
            .await
            .unwrap();
        assert_eq!(app.pick_index, 1);
        handle_key(&mut app, &client, "http://x", "s1", down)
            .await
            .unwrap();
        assert_eq!(app.pick_index, 1, "Down stops at the last entry");

        let up = KeyEvent::new(KeyCode::Up, KeyModifiers::NONE);
        handle_key(&mut app, &client, "http://x", "s1", up)
            .await
            .unwrap();
        assert_eq!(app.pick_index, 0);
        handle_key(&mut app, &client, "http://x", "s1", up)
            .await
            .unwrap();
        assert_eq!(app.pick_index, 0, "Up stops at the first entry");
        assert!(app.pick_persona, "arrows keep the picker open");
    }

    #[tokio::test]
    async fn ctrl_o_opens_the_persona_picker() {
        let client = reqwest::Client::new();
        let mut app = lone_app();
        let action = handle_key(
            &mut app,
            &client,
            "http://x",
            "s1",
            KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
        )
        .await
        .unwrap();
        assert_eq!(action, Action::Continue);
        assert!(app.pick_persona, "^O opens the persona picker");
    }

    #[tokio::test]
    async fn ctrl_d_toggles_the_activity_console() {
        let client = reqwest::Client::new();
        let mut app = lone_app();
        let key = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL);

        let action = handle_key(&mut app, &client, "http://x", "s1", key)
            .await
            .unwrap();
        assert_eq!(action, Action::Continue);
        assert!(app.show_console, "^D opens the console");

        handle_key(&mut app, &client, "http://x", "s1", key)
            .await
            .unwrap();
        assert!(!app.show_console, "^D closes the console");
    }

    #[tokio::test]
    async fn ctrl_d_opens_the_activity_console_on_a_childs_thread() {
        let client = reqwest::Client::new();
        let mut app = crew_app();
        app.open_member("c1");
        assert!(app.watching_child());

        let action = handle_key(
            &mut app,
            &client,
            "http://x",
            "s1",
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
        )
        .await
        .unwrap();

        assert_eq!(action, Action::Continue);
        assert!(app.show_console, "a watcher can open the console");
    }

    #[tokio::test]
    async fn ctrl_o_and_bare_persona_do_not_reach_the_session() {
        let client = reqwest::Client::new();
        let mut app = lone_app();
        let action = handle_key(
            &mut app,
            &client,
            "http://x",
            "s1",
            KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
        )
        .await
        .unwrap();
        assert_eq!(action, Action::Continue);
        assert!(app.state.notes.is_empty(), "no request leaves the client");

        // A bare /persona submit opens the picker instead of sending text.
        let mut app = lone_app();
        app.state.input = "/persona".into();
        let action = submit_input(&mut app, &client, "http://x", "s1", false)
            .await
            .unwrap();
        assert_eq!(action, Action::Continue);
        assert!(app.pick_persona, "a bare /persona opens the picker");
        assert!(
            app.state.notes.is_empty(),
            "a bare /persona sends nothing to the session"
        );
        assert!(
            persona_switch_target("/persona").is_none(),
            "the bare form still names nothing"
        );
    }

    #[tokio::test]
    async fn empty_ctrl_r_rejects_a_live_question_and_leaves_ordinary_input_alone() {
        let client = reqwest::Client::new();
        let key = |code| KeyEvent::new(code, KeyModifiers::CONTROL);

        // A live question with an empty input: ^R rejects it (the local
        // server errors, so the failure is recorded; the key still routes to
        // the reject endpoint rather than sending nothing).
        let mut app = lone_app();
        app.state.crew.question = Some(CrewQuestion {
            item_id: "1".into(),
            origin: "s1".into(),
            path: vec!["s1".into()],
            caption: "may I push?".into(),
        });
        let action = handle_key(&mut app, &client, "http://x", "s1", key(KeyCode::Char('r')))
            .await
            .unwrap();
        assert_eq!(action, Action::Continue);
        assert!(
            app.state
                .notes
                .iter()
                .any(|line| line.text.starts_with("reject failed")
                    || line.text.starts_with("request timed out")),
            "empty ^R on a live question issues a reject: {:?}",
            app.state.notes
        );

        // With no live question an empty ^R is a plain redirect submit, which
        // sends nothing and records nothing.
        let mut app = lone_app();
        let action = handle_key(&mut app, &client, "http://x", "s1", key(KeyCode::Char('r')))
            .await
            .unwrap();
        assert_eq!(action, Action::Continue);
        assert!(app.state.notes.is_empty(), "no request leaves the client");
    }

    /// A lead `s1` with no crew, waiting for the reader.
    fn lone_app() -> App {
        let mut lead = view("s1", "s1", None, "lead");
        lead.session.state = SessionState::WaitingForInput;
        let mut crew = Crew::new("s1");
        crew.set_sessions(&[lead], None, &[]);
        App::new(crew.view(), "s1")
    }

    /// The Log of the root, followed as the Log view follows it.
    fn root_log(app: &mut App) -> &mut SessionLog {
        app.state.log.get_or_insert_with(|| SessionLog::new("s1"))
    }

    /// The rows of `log` as its Log view draws them.
    fn rows_of(log: &SessionLog, width: usize) -> Vec<(LineKind, Vec<Span<'static>>)> {
        let mut state = ClientState::new(CrewState::default());
        state.log = Some(log.clone());
        transcript_rows(&mut state, &log.id, width)
    }

    fn note_texts(state: &ClientState) -> Vec<&str> {
        state.notes.iter().map(|note| note.text.as_str()).collect()
    }

    fn buffer_row_text(buffer: &ratatui::buffer::Buffer, y: u16, width: u16) -> String {
        let mut text = String::new();
        for x in 0..width {
            text.push_str(buffer.cell((x, y)).map(|c| c.symbol()).unwrap_or(""));
        }
        text
    }

    #[test]
    fn follow_keeps_the_newest_rows_visible() {
        use ratatui::backend::TestBackend;

        let mut terminal = Terminal::new(TestBackend::new(40, 10)).unwrap();
        let mut app = lone_app();
        // The transcript is the Log view; a root opens on the chat.
        app.view = View::Log;
        for i in 0..50 {
            root_log(&mut app).push_line(Line {
                kind: LineKind::Assistant,
                text: format!("line {i}"),
                at_ms: None,
            });
        }
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        // Layout: status row 0, output rows 1..=6 (inner 2..=5), input 7..=9.
        let bottom = buffer_row_text(terminal.backend().buffer(), 5, 40);
        assert!(
            bottom.contains("line 49"),
            "the newest row must be visible at the bottom: {bottom:?}"
        );

        for i in 50..60 {
            root_log(&mut app).push_line(Line {
                kind: LineKind::Assistant,
                text: format!("line {i}"),
                at_ms: None,
            });
        }
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let bottom = buffer_row_text(terminal.backend().buffer(), 5, 40);
        assert!(
            bottom.contains("line 59"),
            "the view must follow to the newest row: {bottom:?}"
        );
    }

    #[test]
    fn draw_shows_a_diagram_and_follows_to_its_last_row() {
        use ratatui::backend::TestBackend;

        // Layout: status row 0, crew line 1, output rows 2..=9 (inner 3..=8),
        // input 10..=12.
        // The pane shows six transcript rows and the diagram is eleven, so
        // following has to land on its last row.
        let mut terminal = Terminal::new(TestBackend::new(40, 13)).unwrap();
        let mut app = lone_app();
        app.view = View::Log;
        root_log(&mut app).push_line(Line {
            kind: LineKind::Assistant,
            text: "```mermaid\nflowchart TD\n  A[Start] --> B[End]\n```".into(),
            at_ms: None,
        });
        terminal.draw(|f| draw(f, &mut app)).unwrap();

        let buffer = terminal.backend().buffer();
        let rows: Vec<String> = (0..13).map(|y| buffer_row_text(buffer, y, 40)).collect();
        let text = rows.join("\n");
        assert!(text.contains("│ End │"), "the box art must render: {text}");
        assert!(
            rows[8].contains('└'),
            "following must end on the diagram's last row: {:?}",
            rows[8]
        );
        // Every diagram row carries the transcript's blank gutter.
        let gutter = format!("│{BLANK_GUTTER}");
        for (i, row) in rows[3..=8].iter().enumerate() {
            assert!(row.starts_with(&gutter), "row {}: {row:?}", i + 3);
        }
    }

    #[test]
    fn draw_renders_the_activity_console_when_open() {
        use ratatui::backend::TestBackend;

        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
        let mut app = lone_app();
        root_log(&mut app).activities.push(activity(
            1_000,
            ActivityPhase::RequestSent {
                model: "alpha".into(),
                provider: "x".into(),
            },
        ));
        app.show_console = true;
        terminal.draw(|f| draw(f, &mut app)).unwrap();

        let buffer = terminal.backend().buffer();
        let text: String = (0..12)
            .map(|y| buffer_row_text(buffer, y, 80))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            text.contains("activity (^D close)"),
            "the console title must render: {text}"
        );
        assert!(
            text.contains("awaiting model"),
            "the activity row must render: {text}"
        );
    }

    #[test]
    fn a_childs_thread_offers_no_input_prompt() {
        use ratatui::backend::TestBackend;

        let mut terminal = Terminal::new(TestBackend::new(90, 10)).unwrap();
        let mut app = crew_app();
        app.open_member("c1");
        assert_eq!(app.view, View::Thread);
        assert!(app.watching_child(), "a child's thread is watch-only");
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        // Layout: status row 0, crew line 1, output rows 2..=6, input 7..=9.
        let footer = buffer_row_text(terminal.backend().buffer(), 8, 90);
        assert!(
            !footer.contains("> "),
            "a child's thread offers no input prompt: {footer}"
        );

        app.show_view(View::Chat);
        assert!(!app.watching_child(), "the chat talks to the lead");
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let footer = buffer_row_text(terminal.backend().buffer(), 8, 90);
        assert!(footer.contains("> "), "the chat has its prompt: {footer}");
    }

    #[tokio::test]
    async fn a_childs_thread_takes_no_typing_and_esc_returns_to_crew() {
        let client = reqwest::Client::new();
        let mut app = crew_app();
        app.state.input = "typed before".into();
        app.open_member("c1");
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);

        let action = handle_key(&mut app, &client, "http://x", "s1", key(KeyCode::Char('h')))
            .await
            .unwrap();
        assert_eq!(action, Action::Continue);
        assert_eq!(app.state.input, "typed before", "typing changes nothing");
        let action = handle_key(&mut app, &client, "http://x", "s1", key(KeyCode::Enter))
            .await
            .unwrap();
        assert_eq!(action, Action::Continue);
        assert!(app.state.notes.is_empty(), "Enter sends no message");

        let action = handle_key(&mut app, &client, "http://x", "s1", key(KeyCode::Esc))
            .await
            .unwrap();
        assert_eq!(action, Action::Continue);
        assert_eq!(app.view, View::Crew, "Esc returns to Crew");
        assert!(app.state.notes.is_empty(), "Esc did not interrupt the lead");

        app.open_member("c1");
        let control_q = KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL);
        let action = handle_key(&mut app, &client, "http://x", "s1", control_q)
            .await
            .unwrap();
        assert_eq!(action, Action::Exit, "^Q still quits");
    }

    #[tokio::test]
    async fn paging_up_disables_follow_and_paging_to_the_bottom_resumes_it() {
        let client = reqwest::Client::new();
        let mut app = lone_app();
        app.follow = true;
        app.max_scroll = 100;
        app.viewport = 30;

        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        app.follow = true;
        handle_key(&mut app, &client, "http://x", "s1", key(KeyCode::PageUp))
            .await
            .unwrap();
        assert!(!app.follow, "paging up must stop auto-follow");

        // Paging back to the bottom resumes auto-follow, no End needed.
        app.follow = false;
        app.scroll = 80;
        handle_key(&mut app, &client, "http://x", "s1", key(KeyCode::PageDown))
            .await
            .unwrap();
        assert!(app.follow, "paging to the bottom must resume auto-follow");
    }

    #[test]
    fn up_and_down_arrows_recall_submitted_inputs() {
        let mut app = lone_app();
        app.history_submit("first message");
        app.history_submit("second message");

        // Up recalls the newest, then the previous one.
        app.history_up();
        assert_eq!(app.state.input, "second message");
        app.history_up();
        assert_eq!(app.state.input, "first message");

        // Down walks back to the draft that was being edited.
        app.draft = "draft in progress".into();
        app.history_pos = app.history.len();
        app.state.input = app.draft.clone();
        app.history_up();
        assert_eq!(app.state.input, "second message");
        app.history_down();
        assert_eq!(app.state.input, "draft in progress");
    }

    #[test]
    fn history_keeps_the_last_entry_and_skips_duplicates() {
        let mut app = lone_app();
        for i in 0..(MAX_HISTORY + 5) {
            app.history_submit(&format!("message {i}"));
        }
        assert_eq!(app.history.len(), MAX_HISTORY);
        assert_eq!(app.history[0], "message 5");

        app.history_submit("repeat");
        app.history_submit("repeat");
        assert_eq!(app.history.last().map(String::as_str), Some("repeat"));
        assert_eq!(
            app.history
                .iter()
                .filter(|m| m.as_str() == "repeat")
                .count(),
            1,
            "consecutive duplicates must not be stored twice"
        );
    }

    #[tokio::test]
    async fn escape_interrupts_instead_of_exiting() {
        let client = reqwest::Client::new();
        let mut app = lone_app();
        let action = handle_key(
            &mut app,
            &client,
            "http://x",
            "s1",
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        )
        .await
        .unwrap();
        assert_eq!(action, Action::Continue, "Esc must interrupt, not exit");
        assert!(
            app.state
                .notes
                .iter()
                .any(|line| line.text.starts_with("interrupt failed")
                    || line.text.starts_with("request timed out")),
            "Esc must issue an interrupt request"
        );
    }

    #[tokio::test]
    async fn submitting_re_enables_follow() {
        let client = reqwest::Client::new();
        let mut app = lone_app();
        app.follow = false;

        let action = submit_input(&mut app, &client, "http://x", "s1", false)
            .await
            .unwrap();
        assert_eq!(action, Action::Continue);
        assert!(
            app.follow,
            "sending a message must return to the newest rows"
        );
    }

    /// The crew of a root `s1` that waits on one builder child `c1`.
    fn crew_view() -> CrewView {
        let mut lead = view("s1", "s1", None, "lead");
        lead.session.state = SessionState::WaitingForInput;
        let mut child = view("c1", "s1", Some("s1"), "builder");
        child.session.created_at_secs = 1;
        let mut crew = Crew::new("s1");
        crew.set_sessions(&[lead, child], None, &[]);
        crew.view()
    }

    fn crew_app() -> App {
        App::new(crew_view(), "s1")
    }

    fn text_item(id: &str, author: &str, at_ms: Option<u64>, text: &str) -> CrewFrame<'static> {
        CrewFrame::Item(Cow::Owned(Item {
            id: id.into(),
            author: author.into(),
            threads: vec![author.into()],
            at_ms,
            flow: None,
            body: ItemBody::Text { text: text.into() },
        }))
    }

    #[test]
    fn a_root_opens_on_the_chat_and_a_child_on_its_thread_in_the_roots_tree() {
        let app = crew_app();
        assert_eq!((app.root_id(), app.view), ("s1", View::Chat));
        let names: Vec<&str> = app
            .state
            .crew
            .members
            .iter()
            .map(|member| member.name.as_str())
            .collect();
        assert_eq!(names, ["Lead", "Builder"]);

        // `bosun open c1` reads the crew of c1's tree, whose root is s1.
        let app = App::new(crew_view(), "c1");
        assert_eq!(app.root_id(), "s1", "the reader talks to the root");
        assert_eq!((app.view, app.picked.as_str()), (View::Thread, "c1"));
        assert!(app.watching_child());
    }

    #[test]
    fn the_log_reads_events_only_while_it_or_the_console_shows() {
        let mut app = crew_app();
        assert_eq!(app.log_target(), None, "the chat reads no events");
        app.show_view(View::Log);
        assert_eq!(app.log_target(), Some("s1"));
        app.show_view(View::Crew);
        app.move_pick(true);
        assert_eq!(app.log_target(), None, "leaving the Log closes it");
        app.show_view(View::Log);
        assert_eq!(app.log_target(), Some("c1"), "the picked member's Log");
        app.show_view(View::Tasks);
        app.show_console = true;
        assert_eq!(app.log_target(), Some("s1"), "the console reads the root's");
        app.show_console = false;
        assert_eq!(app.log_target(), None);
    }

    #[tokio::test]
    async fn following_a_log_drops_it_when_the_reader_leaves() {
        let client = reqwest::Client::new();
        let mut app = crew_app();
        let mut events = LogEvents::default();
        app.show_view(View::Log);
        // Nothing listens at the address. Following starts the request and
        // returns at once; the request fails when it is polled.
        follow_log(&mut app, &client, "http://127.0.0.1:9", &mut events);
        assert_eq!(
            app.state.log.as_ref().map(|log| log.id.as_str()),
            Some("s1")
        );
        let opened = log_opening(&mut events.opening).await;
        log_opened(&mut app, &mut events, opened);
        assert!(events.stream.is_none() && events.opening.is_none());
        assert_eq!(app.state.notes.len(), 1, "{:?}", app.state.notes);

        // The next try fails too, and adds no second note.
        follow_log(&mut app, &client, "http://127.0.0.1:9", &mut events);
        let opened = log_opening(&mut events.opening).await;
        log_opened(&mut app, &mut events, opened);
        assert_eq!(app.state.notes.len(), 1, "one note for the outage");

        follow_log(&mut app, &client, "http://127.0.0.1:9", &mut events);
        app.show_view(View::Chat);
        follow_log(&mut app, &client, "http://127.0.0.1:9", &mut events);
        assert_eq!(app.state.log, None, "the Log is closed and dropped");
        assert!(events.opening.is_none(), "its request is dropped with it");
    }

    #[tokio::test]
    async fn a_stream_of_a_session_the_control_plane_lacks_is_not_found() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, axum::Router::new()).await.unwrap();
        });
        let opened = open_sse(
            &reqwest::Client::new(),
            &format!("http://{addr}/api/v1/sessions/gone/crew/stream"),
        )
        .await
        .unwrap();
        assert!(matches!(opened, Opened::NotFound));
    }

    #[test]
    fn crew_frames_feed_the_crew_and_log_frames_the_log() {
        let mut app = crew_app();
        let crew = |name: &str, data: &str| SseEvent {
            event: Some(name.into()),
            data: data.into(),
        };
        let frame = crew_frame(&crew("delta", r#"{"member":"s1","text":"hel"}"#)).unwrap();
        app.state.crew.apply(frame);
        assert_eq!(app.state.crew.live["s1"], "hel");
        assert_eq!(
            crew_frame(&crew("ended", "{}")),
            Some(CrewFrame::Ended(bosun_common::crew::CrewEnded {}))
        );
        assert_eq!(
            crew_frame(&SseEvent {
                event: None,
                data: "{}".into()
            }),
            None,
            "a crew frame is named"
        );

        let log = root_log(&mut app);
        apply_log_sse(
            log,
            &SseEvent {
                event: Some("event".into()),
                data: r#"{"seq":3,"event":{"kind":"state","state":"waiting_for_input"}}"#.into(),
            },
        );
        assert_eq!(log.last_seq, 3);
        let rows = row_texts(&transcript_rows(&mut app.state, "s1", 60));
        assert!(rows[0].contains("state: waiting_for_input"), "{rows:?}");
        assert!(
            transcript_rows(&mut app.state, "c1", 60).is_empty(),
            "another member's Log is not open"
        );
    }

    #[test]
    fn the_roots_log_draws_the_clients_notes_among_its_rows_by_time() {
        let mut app = crew_app();
        let line = |text: &str, at_ms| Line {
            kind: LineKind::Assistant,
            text: text.into(),
            at_ms,
        };
        let log = root_log(&mut app);
        log.push_line(line("first", Some(1_000)));
        log.push_line(line("untimed", None));
        log.push_line(line("third", Some(3_000)));
        let note = |text: &str, at_ms| Line {
            kind: LineKind::Status,
            text: text.into(),
            at_ms: Some(at_ms),
        };
        app.state.notes = vec![note("between", 2_000), note("last", 4_000)];

        let rows = row_texts(&transcript_rows(&mut app.state, "s1", 60));
        let order: Vec<&str> = ["first", "untimed", "between", "third", "last"]
            .into_iter()
            .filter(|text| rows.iter().any(|row| row.contains(text)))
            .collect();
        assert_eq!(order.len(), 5, "{rows:?}");
        let position = |text: &str| rows.iter().position(|row| row.contains(text)).unwrap();
        assert!(
            position("first") < position("untimed")
                && position("untimed") < position("between")
                && position("between") < position("third")
                && position("third") < position("last"),
            "{rows:?}"
        );
        app.show_view(View::Crew);
        app.move_pick(true);
        assert!(
            transcript_rows(&mut app.state, "c1", 60).is_empty(),
            "a child's Log holds no notes"
        );
    }

    #[test]
    fn a_members_live_paragraph_draws_in_its_thread() {
        let mut app = crew_app();
        app.state
            .crew
            .apply(CrewFrame::Delta(bosun_common::crew::CrewDelta {
                member: "c1".into(),
                text: "parsing the".into(),
            }));
        app.open_member("c1");
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(60, 12)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let rows = screen_text(&terminal, 60, 12);
        assert!(
            rows.iter().any(|row| row.contains("parsing the")),
            "{rows:?}"
        );
    }

    #[test]
    fn the_status_line_draws_the_leads_status_and_its_elapsed() {
        let mut app = crew_app();
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(140, 8)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let status = screen_text(&terminal, 140, 8)[0].clone();
        assert!(
            status.starts_with("session s1 · m · waiting on 1 · read_write · connecting"),
            "{status}"
        );

        let root = &mut app.state.crew.members[0];
        root.status.state = MemberState::Working;
        root.status.since_ms = Some(10_000);
        assert_eq!(elapsed_secs(root, 14_500), Some(4));
        root.status.since_ms = None;
        assert_eq!(elapsed_secs(root, 14_500), None, "no activity, no counter");
        root.status.state = MemberState::Idle;
        root.status.since_ms = Some(10_000);
        assert_eq!(
            elapsed_secs(root, 14_500),
            None,
            "only a working lead counts"
        );
    }

    #[tokio::test]
    async fn a_failed_request_names_the_server_s_message() {
        let response = |status: u16, body: &str| {
            Ok(reqwest::Response::from(
                axum::http::Response::builder()
                    .status(status)
                    .body(body.to_string())
                    .unwrap(),
            ))
        };
        let refused = r#"{"error":{"code":"session_running","message":"session s1 is running"}}"#;
        assert_eq!(
            request_failure(response(409, refused)).await.as_deref(),
            Some("session s1 is running")
        );
        assert_eq!(
            request_failure(response(502, "")).await.as_deref(),
            Some("502 Bad Gateway")
        );
        assert_eq!(request_failure(response(204, "")).await, None);
    }

    #[tokio::test]
    async fn view_keys_switch_views_and_a_bare_digit_is_typed_text() {
        let client = reqwest::Client::new();
        let mut app = crew_app();
        assert_eq!(app.view, View::Chat, "a root opens on the chat");
        let press = |code, modifiers| KeyEvent::new(code, modifiers);
        let cases = [
            (press(KeyCode::Char('2'), KeyModifiers::ALT), View::Crew),
            (press(KeyCode::F(3), KeyModifiers::NONE), View::Tasks),
            (press(KeyCode::Char('4'), KeyModifiers::ALT), View::Files),
            (press(KeyCode::F(5), KeyModifiers::NONE), View::Log),
            (press(KeyCode::F(1), KeyModifiers::NONE), View::Chat),
        ];
        for (key, view) in cases {
            handle_key(&mut app, &client, "http://x", "s1", key)
                .await
                .unwrap();
            assert_eq!(app.view, view, "{key:?}");
        }
        handle_key(
            &mut app,
            &client,
            "http://x",
            "s1",
            press(KeyCode::Char('4'), KeyModifiers::NONE),
        )
        .await
        .unwrap();
        assert_eq!(app.view, View::Chat, "a bare digit is not a view key");
        assert_eq!(app.state.input, "4", "a message can start with a digit");
        let tab = press(KeyCode::Tab, KeyModifiers::NONE);
        handle_key(&mut app, &client, "http://x", "s1", tab)
            .await
            .unwrap();
        assert_eq!(app.view, View::Chat, "Tab does not change the chat");

        // A child's thread has no input box, so a bare digit switches.
        app.open_member("c1");
        handle_key(
            &mut app,
            &client,
            "http://x",
            "s1",
            press(KeyCode::Char('1'), KeyModifiers::NONE),
        )
        .await
        .unwrap();
        assert_eq!(app.view, View::Chat);
    }

    #[tokio::test]
    async fn crew_arrows_pick_a_member_whose_thread_and_log_open() {
        let client = reqwest::Client::new();
        let mut app = crew_app();
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        app.show_view(View::Crew);
        assert_eq!(app.picked, "s1", "the root is picked first");
        for _ in 0..3 {
            handle_key(&mut app, &client, "http://x", "s1", key(KeyCode::Down))
                .await
                .unwrap();
        }
        assert_eq!(app.picked, "c1", "the mark stops at the last member");
        handle_key(&mut app, &client, "http://x", "s1", key(KeyCode::Enter))
            .await
            .unwrap();
        assert_eq!(app.view, View::Thread);
        handle_key(&mut app, &client, "http://x", "s1", key(KeyCode::F(5)))
            .await
            .unwrap();
        assert_eq!(app.view, View::Log);
        assert!(app.watching_child(), "a child's log is watch-only");
        handle_key(&mut app, &client, "http://x", "s1", key(KeyCode::Esc))
            .await
            .unwrap();
        assert_eq!(app.view, View::Crew);

        // The root's thread is the chat.
        handle_key(&mut app, &client, "http://x", "s1", key(KeyCode::Up))
            .await
            .unwrap();
        handle_key(&mut app, &client, "http://x", "s1", key(KeyCode::Enter))
            .await
            .unwrap();
        assert_eq!(app.view, View::Chat);
        assert!(app.state.notes.is_empty(), "no key reached the session");
    }

    #[tokio::test]
    async fn the_files_view_picks_a_file_and_shows_its_diff_until_esc() {
        let client = reqwest::Client::new();
        let mut app = crew_app();
        let files = bosun_common::crew::tool_file_changes(
            "c1",
            None,
            "shell",
            &serde_json::Value::Null,
            false,
            &json!({"files": [{"path": "a", "op": "edited"}, {"path": "b", "op": "created"}]}),
        );
        for file in files {
            app.state.crew.apply(CrewFrame::File(Cow::Owned(file)));
        }
        app.show_view(View::Files);
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        for _ in 0..3 {
            handle_key(&mut app, &client, "http://x", "s1", key(KeyCode::Down))
                .await
                .unwrap();
        }
        assert_eq!(app.file_selected, 1, "the selection stops at the last file");
        handle_key(&mut app, &client, "http://x", "s1", key(KeyCode::Enter))
            .await
            .unwrap();
        assert!(app.file_detail);
        handle_key(&mut app, &client, "http://x", "s1", key(KeyCode::Esc))
            .await
            .unwrap();
        assert!(!app.file_detail, "Esc closes the diff");
        assert!(
            app.state.notes.is_empty(),
            "Esc did not interrupt the session"
        );
    }

    fn screen_text(
        terminal: &Terminal<ratatui::backend::TestBackend>,
        width: u16,
        height: u16,
    ) -> Vec<String> {
        let buffer = terminal.backend().buffer();
        (0..height)
            .map(|y| buffer_row_text(buffer, y, width))
            .collect()
    }

    #[test]
    fn the_chat_follows_its_newest_line_when_long_lines_wrap() {
        use ratatui::backend::TestBackend;

        let mut app = crew_app();
        app.view = View::Chat;
        for n in 0..12 {
            // Emoji and CJK take two cells each, so a row cut by its
            // character count is wider than the pane, and wraps when drawn.
            let text = format!("post {n} {}", "✅ 完了 ".repeat(40));
            let id = (n + 1).to_string();
            let frame = text_item(&id, "s1", Some(1_700_000_000_000 + n), &text);
            app.state.crew.apply(frame);
        }
        let frame = text_item("100", "s1", Some(1_700_000_001_000), "the newest line");
        app.state.crew.apply(frame);
        let mut terminal = Terminal::new(TestBackend::new(60, 20)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let rows = screen_text(&terminal, 60, 20);
        assert!(
            rows.iter().any(|row| row.contains("the newest line")),
            "wrapped lines must not push the newest one out of the window: {rows:?}"
        );
    }

    #[test]
    fn a_wide_terminal_puts_tasks_and_files_beside_the_chat() {
        use ratatui::backend::TestBackend;

        let mut app = crew_app();
        app.view = View::Tasks;
        let mut terminal = Terminal::new(TestBackend::new(160, 20)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let rows = screen_text(&terminal, 160, 20);
        assert!(app.wide);
        assert_eq!(
            app.main_view(),
            View::Chat,
            "Tasks moves out of the main pane"
        );
        assert!(
            rows[1].starts_with("Ld waiting on 1  Bu working"),
            "the crew line: {}",
            rows[1]
        );
        assert!(
            rows[2].contains("chat") && rows[2].contains("tasks"),
            "{}",
            rows[2]
        );
        assert!(rows.iter().any(|row| row.contains("files")), "{rows:?}");
        assert!(
            rows[0].contains(" 1 Chat ")
                && rows[0].contains(" 2 Crew ")
                && rows[0].contains(" 5 Log ")
                && !rows[0].contains("Tasks"),
            "{}",
            rows[0]
        );

        // The side-column keys do nothing while it is shown.
        app.show_view(View::Files);
        assert_eq!(app.view, View::Tasks);
        app.show_view(View::Log);
        assert_eq!(app.view, View::Log);

        let mut narrow = crew_app();
        narrow.view = View::Tasks;
        let mut terminal = Terminal::new(TestBackend::new(100, 20)).unwrap();
        terminal.draw(|f| draw(f, &mut narrow)).unwrap();
        let rows = screen_text(&terminal, 100, 20);
        assert!(!narrow.wide);
        assert_eq!(narrow.main_view(), View::Tasks);
        assert!(
            rows[2].contains("tasks") && !rows[2].contains("chat"),
            "{}",
            rows[2]
        );
        assert!(rows[0].contains(" 3 Tasks "), "{}", rows[0]);
    }
}
