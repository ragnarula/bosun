//! The crew a session tree is drawn as in the terminal: each member's flag tag
//! and state word, and the threads, tree, flow, task list and file list of the
//! crew `bosun_common::crew` builds. `bosun list` and `bosun open` both draw
//! from here.

use bosun_common::crew::Crew;
use bosun_common::crew::DiffLine;
use bosun_common::crew::EntryKind;
use bosun_common::crew::FlowKind;
use bosun_common::crew::Member;
use bosun_common::crew::Order;
use bosun_common::crew::OrderOutcome;
use bosun_common::crew::OrderState;
use bosun_common::crew::Party;
use bosun_common::crew::StateWord;
use bosun_common::crew::TodoStatus;
use bosun_common::crew::activity_caption;
use bosun_common::crew::clip;
use bosun_common::crew::crew_word;
use bosun_common::crew::display_name;
use bosun_common::crew::fold_text;
use bosun_common::crew::newest_exchange;
use bosun_common::crew::order_state;
use bosun_common::crew::path_to_root;
use bosun_common::crew::short_id;
use bosun_common::crew::task_groups;
use bosun_common::crew::thread_entries;
use bosun_common::session::ChildEventKind;
use chrono::Local;
use chrono::TimeZone;
use ratatui::style::Color;
use ratatui::style::Modifier;
use ratatui::style::Style;
use ratatui::text::Line as TuiLine;
use ratatui::text::Span;

use crate::attach::wrap_text;

// The Bosun Signal palette. The four flag colours draw the tags; the rest
// colour headings, state words and diff lines.
pub const FLAG_RED: Color = Color::Rgb(0xe5, 0x33, 0x2a);
pub const FLAG_YELLOW: Color = Color::Rgb(0xff, 0xcc, 0x00);
pub const FLAG_BLUE: Color = Color::Rgb(0x1f, 0x5f, 0xd1);
pub const FLAG_WHITE: Color = Color::Rgb(0xf4, 0xf6, 0xfa);
pub const ACCENT: Color = Color::Rgb(0x6a, 0xa6, 0xff);
pub const WORKING: Color = Color::Rgb(0x2d, 0xd4, 0xbf);
pub const NEEDS_YOU: Color = Color::Rgb(0xff, 0xb0, 0x20);
pub const STOPPED: Color = Color::Rgb(0xff, 0x6b, 0x6b);
pub const MUTED: Color = Color::Rgb(0x5d, 0x70, 0x90);
pub const ADDED: Color = Color::Rgb(0x4a, 0xde, 0x80);
pub const REMOVED: Color = Color::Rgb(0xff, 0x8a, 0x8a);
pub const BRASS: Color = Color::Rgb(0xd6, 0xa8, 0x5c);

/// Rows a report, question or failure line shows before it is cut.
const MAX_EVENT_ROWS: usize = 3;

/// Columns the body of a chat entry is indented under its head line.
const CHAT_INDENT: &str = "   ";

/// An International Code of Signals flag. Each persona flies one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flag {
    P,
    K,
    O,
    U,
    G,
    D,
    T,
    J,
    N,
    X,
}

/// The flags a persona outside the five known ones may get.
const SPARE_FLAGS: [Flag; 5] = [Flag::D, Flag::T, Flag::J, Flag::N, Flag::X];

impl Flag {
    /// The tag's foreground and background: the flag's two main colours.
    pub fn colours(self) -> (Color, Color) {
        match self {
            Flag::P => (FLAG_WHITE, FLAG_BLUE),
            Flag::K => (FLAG_BLUE, FLAG_YELLOW),
            Flag::O => (FLAG_YELLOW, FLAG_RED),
            Flag::U => (FLAG_RED, FLAG_WHITE),
            Flag::G => (FLAG_YELLOW, FLAG_BLUE),
            Flag::D => (FLAG_BLUE, FLAG_YELLOW),
            Flag::T => (FLAG_WHITE, FLAG_RED),
            Flag::J => (FLAG_WHITE, FLAG_BLUE),
            Flag::N => (FLAG_BLUE, FLAG_WHITE),
            Flag::X => (FLAG_BLUE, FLAG_WHITE),
        }
    }
}

/// The flag a persona flies. The five known personas have fixed flags; any
/// other name gets a spare flag chosen by a hash of its lowercase name, so a
/// persona keeps its flag across runs and machines.
pub fn persona_flag(persona: &str) -> Flag {
    match persona.to_ascii_lowercase().as_str() {
        "lead" => Flag::P,
        "architect" => Flag::K,
        "builder" => Flag::O,
        "reviewer" => Flag::U,
        "researcher" => Flag::G,
        other => SPARE_FLAGS[(fnv1a(other.as_bytes()) % SPARE_FLAGS.len() as u32) as usize],
    }
}

/// 32-bit FNV-1a: small, stable across platforms and Rust versions, which
/// `std`'s hasher is not.
pub fn fnv1a(bytes: &[u8]) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in bytes {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

/// The two letters a persona's tag shows.
pub fn tag_text(persona: &str) -> String {
    match persona.to_ascii_lowercase().as_str() {
        "lead" => "Ld".into(),
        "architect" => "Ar".into(),
        "builder" => "Bu".into(),
        "reviewer" => "Rv".into(),
        "researcher" => "Rs".into(),
        other => {
            let mut letters = other.chars().filter(|c| c.is_alphanumeric());
            let first = letters.next().map_or('?', |c| c.to_ascii_uppercase());
            let second = letters.next().unwrap_or(' ');
            format!("{first}{second}")
        }
    }
}

/// A persona's tag: its two letters in its flag's colours.
pub fn tag_span(persona: &str) -> Span<'static> {
    let (fg, bg) = persona_flag(persona).colours();
    Span::styled(
        tag_text(persona),
        Style::default().fg(fg).bg(bg).add_modifier(Modifier::BOLD),
    )
}

pub fn state_colour(word: StateWord) -> Color {
    match word {
        StateWord::NeedsYou | StateWord::AsksYou => NEEDS_YOU,
        StateWord::Working | StateWord::WaitingOn(_) => WORKING,
        StateWord::Waiting | StateWord::Done | StateWord::Idle => MUTED,
        StateWord::Stopped => STOPPED,
    }
}

pub fn order_colour(state: OrderState) -> Color {
    match state {
        OrderState::Starting => WORKING,
        OrderState::Live(word) => state_colour(word),
        OrderState::Ended(OrderOutcome::Done) => MUTED,
        OrderState::Ended(OrderOutcome::Asked) => NEEDS_YOU,
        OrderState::Ended(OrderOutcome::Failed) => STOPPED,
    }
}

/// The child an order went to, or the persona a spawn starts.
fn order_party(order: &Order) -> Party {
    match (&order.child, &order.persona) {
        (Some(child), _) => Party::Session(child.clone()),
        (None, Some(persona)) => Party::Persona(persona.clone()),
        (None, None) => Party::Persona("agent".into()),
    }
}

/// One order, report, question, answer or failure in a tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlowItem<'a> {
    pub from: Party,
    pub to: Party,
    pub kind: FlowKind,
    pub text: &'a str,
    pub at_ms: Option<u64>,
}

/// Everything that passed between the parties of the tree, newest first.
pub fn flow(crew: &Crew) -> Vec<FlowItem<'_>> {
    crew.entries
        .iter()
        .rev()
        .filter_map(|entry| {
            let owner = || Party::Session(entry.thread.clone());
            let (from, to, kind, text) = match &entry.kind {
                EntryKind::Order(order) => {
                    (owner(), order_party(order), FlowKind::Order, &order.text)
                }
                EntryKind::ChildEvent {
                    child, kind, text, ..
                } => (Party::Session(child.clone()), owner(), (*kind).into(), text),
                EntryKind::Ask { message, .. } if entry.thread == crew.root_id => {
                    (owner(), Party::You, FlowKind::Question, message)
                }
                EntryKind::Answer { to, text } => (
                    Party::You,
                    Party::Session(to.clone()),
                    FlowKind::Answer,
                    text,
                ),
                _ => return None,
            };
            Some(FlowItem {
                from,
                to,
                kind,
                text: text.as_str(),
                at_ms: entry.at_ms,
            })
        })
        .collect()
}

/// One member's row in the tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeNode {
    pub id: String,
    /// The root is at depth 0, under the reader.
    pub depth: usize,
    /// The connector lines before the member's tag.
    pub lead: String,
    /// The connector lines before the rows drawn under the member.
    pub under: String,
}

/// The crew as a tree: the root, then each member under its `parent_id`,
/// siblings in the order the crew lists them. A member whose parent is not in
/// the crew hangs under the root. Empty until the session list names the root.
pub fn tree_order(crew: &Crew) -> Vec<TreeNode> {
    let Some(root) = crew.member(&crew.root_id) else {
        return Vec::new();
    };
    let parent_of = |member: &Member| -> String {
        match &member.parent_id {
            Some(parent) if crew.member(parent).is_some() => parent.clone(),
            _ => crew.root_id.clone(),
        }
    };
    let mut nodes = Vec::new();
    let mut seen = vec![root.id.clone()];
    // Each frame is a member, its depth, the lines its ancestors draw, and
    // whether it is the last of its siblings.
    let mut stack: Vec<(&Member, usize, String, bool)> = vec![(root, 0, String::new(), true)];
    while let Some((member, depth, ancestors, last)) = stack.pop() {
        let (branch, rest) = if last {
            ("└─ ", "   ")
        } else {
            ("├─ ", "│  ")
        };
        nodes.push(TreeNode {
            id: member.id.clone(),
            depth,
            lead: format!("{ancestors}{branch}"),
            under: format!("{ancestors}{rest}"),
        });
        let children: Vec<&Member> = crew
            .members
            .iter()
            .filter(|child| child.id != crew.root_id && parent_of(child) == member.id)
            .filter(|child| !seen.contains(&child.id))
            .collect();
        seen.extend(children.iter().map(|child| child.id.clone()));
        let count = children.len();
        let ancestors = format!("{ancestors}{rest}");
        // Pushed in reverse so the first child is drawn first.
        for (index, child) in children.into_iter().enumerate().rev() {
            stack.push((child, depth + 1, ancestors.clone(), index + 1 == count));
        }
    }
    nodes
}

/// The local `HH:MM` a stamp names.
pub fn clock(at_ms: u64) -> Option<String> {
    Local
        .timestamp_millis_opt(at_ms as i64)
        .single()
        .map(|time| time.format("%H:%M").to_string())
}

/// How long ago a stamp was: "12s", "4m", "2h", "3d".
pub fn age(now_ms: u64, at_ms: u64) -> String {
    let secs = now_ms.saturating_sub(at_ms) / 1000;
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m", secs / 60),
        3600..86_400 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86_400),
    }
}

/// A task bar `cells` wide: done cells in green, in-progress cells in blue,
/// the rest dim.
pub fn task_bar(done: usize, in_progress: usize, total: usize, cells: usize) -> Vec<Span<'static>> {
    if total == 0 {
        return Vec::new();
    }
    let done_cells = (done * cells / total).min(cells);
    let progress_cells = (in_progress * cells)
        .div_ceil(total)
        .min(cells - done_cells);
    let rest = cells - done_cells - progress_cells;
    [(done_cells, ADDED), (progress_cells, ACCENT), (rest, MUTED)]
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, colour)| Span::styled("━".repeat(count), Style::default().fg(colour)))
        .collect()
}

/// A member's persona and name, or a placeholder for a session the crew does
/// not list.
fn who(crew: &Crew, id: &str) -> (String, String) {
    match crew.member(id) {
        Some(member) => (member.persona.clone(), member.name.clone()),
        None => ("agent".into(), short_id(id)),
    }
}

fn party_name(crew: &Crew, party: &Party) -> String {
    match party {
        Party::You => "You".into(),
        Party::Session(id) => who(crew, id).1,
        Party::Persona(persona) => display_name(persona),
    }
}

/// A party's tag and name, or "You" for the reader.
fn party_spans(crew: &Crew, party: &Party, colour: Option<Color>) -> Vec<Span<'static>> {
    let bold = colour
        .map_or_else(Style::default, |colour| Style::default().fg(colour))
        .add_modifier(Modifier::BOLD);
    match party {
        Party::You => vec![Span::styled(
            "You",
            Style::default().fg(BRASS).add_modifier(Modifier::BOLD),
        )],
        Party::Session(id) => {
            let (persona, name) = who(crew, id);
            vec![tag_span(&persona), Span::raw(" "), Span::styled(name, bold)]
        }
        Party::Persona(persona) => vec![
            tag_span(persona),
            Span::raw(" "),
            Span::styled(display_name(persona), bold),
        ],
    }
}

/// The party a session's questions and reports go to: the reader for the
/// root, the parent for a child.
fn upward(crew: &Crew, id: &str) -> Party {
    if id == crew.root_id {
        return Party::You;
    }
    crew.member(id)
        .and_then(|member| member.parent_id.clone())
        .map_or(Party::Persona("parent".into()), Party::Session)
}

/// The names from the root down to member `id`: "Lead › Builder".
pub fn member_path(crew: &Crew, id: &str) -> String {
    let mut path = path_to_root(&crew.members, id);
    path.reverse();
    path.iter()
        .map(|id| who(crew, id).1)
        .collect::<Vec<_>>()
        .join(" › ")
}

fn dim() -> Style {
    Style::default().fg(MUTED)
}

/// `<from> → <to> · HH:MM`, or `<from> · HH:MM` with no recipient.
fn head_line(
    crew: &Crew,
    from: &Party,
    to: Option<&Party>,
    at_ms: Option<u64>,
    colour: Option<Color>,
) -> TuiLine<'static> {
    let mut spans = party_spans(crew, from, colour);
    if let Some(to) = to {
        spans.push(Span::styled(format!(" → {}", party_name(crew, to)), dim()));
    }
    if let Some(time) = at_ms.and_then(clock) {
        spans.push(Span::styled(format!(" · {time}"), dim()));
    }
    TuiLine::from(spans)
}

/// `text` wrapped under a head line, indented, in `style`.
fn body_lines(text: &str, width: usize, style: Style) -> Vec<TuiLine<'static>> {
    let inner = width.saturating_sub(CHAT_INDENT.len()).max(1);
    wrap_text(text, inner)
        .into_iter()
        .map(|row| TuiLine::from(vec![Span::raw(CHAT_INDENT), Span::styled(row, style)]))
        .collect()
}

/// `lead` and `text` on one line, wrapped to `width` and cut to
/// `MAX_EVENT_ROWS` rows, the last cut row ending in '…'.
fn short_lines(
    lead: Vec<Span<'static>>,
    text: &str,
    width: usize,
    style: Style,
) -> Vec<TuiLine<'static>> {
    let lead_width: usize = lead.iter().map(|span| span.content.chars().count()).sum();
    let inner = width.saturating_sub(lead_width).max(1);
    let mut rows = wrap_text(text, inner);
    if rows.len() > MAX_EVENT_ROWS {
        rows.truncate(MAX_EVENT_ROWS);
        if let Some(last) = rows.last_mut() {
            *last = format!("{}…", clip(last, inner.saturating_sub(1).max(1)));
        }
    }
    let pad = " ".repeat(lead_width);
    let mut lead = Some(lead);
    rows.into_iter()
        .map(|row| {
            let mut spans = lead.take().unwrap_or_else(|| vec![Span::raw(pad.clone())]);
            spans.push(Span::styled(row, style));
            TuiLine::from(spans)
        })
        .collect()
}

fn diff_lines(diff: &[DiffLine], width: usize) -> Vec<TuiLine<'static>> {
    let inner = width.saturating_sub(CHAT_INDENT.len() + 2).max(1);
    diff.iter()
        .map(|line| {
            let (sign, colour) = if line.added {
                ("+ ", ADDED)
            } else {
                ("− ", REMOVED)
            };
            TuiLine::from(vec![
                Span::raw(CHAT_INDENT),
                Span::styled(
                    format!("{sign}{}", clip(&line.text, inner)),
                    Style::default().fg(colour),
                ),
            ])
        })
        .collect()
}

fn counts_spans(added: u64, removed: u64) -> Vec<Span<'static>> {
    vec![
        Span::styled(format!("+{added}"), Style::default().fg(ADDED)),
        Span::raw(" "),
        Span::styled(format!("−{removed}"), Style::default().fg(REMOVED)),
    ]
}

/// The first non-blank line of `text`.
fn first_line(text: &str) -> &str {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default()
}

/// One order row: `→ <tag> <Child>  <first line>  <state>`.
fn order_line(crew: &Crew, order: &Order, width: usize) -> TuiLine<'static> {
    let state = order_state(crew, order);
    let mut spans = vec![Span::styled(format!("{CHAT_INDENT}→ "), dim())];
    spans.extend(party_spans(crew, &order_party(order), None));
    let state_text = state.text().into_owned();
    let used: usize = spans.iter().map(|span| span.content.chars().count()).sum();
    let room = width
        .saturating_sub(used + state_text.chars().count() + 4)
        .max(1);
    spans.push(Span::raw(format!(
        "  {}  ",
        clip(first_line(&order.text), room)
    )));
    spans.push(Span::styled(
        state_text,
        Style::default().fg(order_colour(state)),
    ));
    clip_spans(spans, width)
}

/// The Chat view: the root's thread, with its streaming text last.
pub fn chat_lines(crew: &Crew, width: usize) -> Vec<TuiLine<'static>> {
    thread_lines(crew, &crew.root_id, width)
}

/// A session's thread, wrapped to `width`: the orders it received, its text,
/// edits and folded tool calls, its questions with their answers, its orders
/// to its children with their state, and the reports between it and them.
/// The root's thread is the Chat: its received texts are the reader's.
pub fn thread_lines(crew: &Crew, id: &str, width: usize) -> Vec<TuiLine<'static>> {
    let is_root = id == crew.root_id;
    let me = Party::Session(id.to_string());
    let up = upward(crew, id);
    let mut lines = Vec::new();
    for entry in thread_entries(crew, id) {
        let at_ms = entry.at_ms;
        match &entry.kind {
            EntryKind::Received(text) => {
                lines.push(TuiLine::default());
                let head = if is_root {
                    head_line(crew, &Party::You, None, at_ms, None)
                } else {
                    head_line(crew, &up, Some(&me), at_ms, None)
                };
                lines.push(head);
                lines.extend(body_lines(text, width, Style::default()));
            }
            EntryKind::Text(text) => {
                lines.push(TuiLine::default());
                lines.push(head_line(crew, &me, None, at_ms, None));
                lines.extend(body_lines(text, width, Style::default()));
            }
            EntryKind::Fold(items) => {
                let text = clip(
                    &fold_text(items),
                    width.saturating_sub(CHAT_INDENT.len()).max(1),
                );
                lines.push(TuiLine::from(vec![
                    Span::raw(CHAT_INDENT),
                    Span::styled(text, dim()),
                ]));
            }
            EntryKind::Edit {
                path,
                added,
                removed,
                diff,
            } => {
                let mut spans = vec![
                    Span::raw(CHAT_INDENT),
                    Span::styled(format!("✎ {path}  "), Style::default().fg(ACCENT)),
                ];
                spans.extend(counts_spans(*added, *removed));
                lines.push(TuiLine::from(spans));
                lines.extend(diff_lines(diff, width));
            }
            EntryKind::Order(order) => lines.push(order_line(crew, order, width)),
            EntryKind::ChildEvent {
                child, kind, text, ..
            } => {
                // In this thread a child reports to the session; in the
                // child's own thread the session is the child.
                let (from, to) = if entry.thread == id {
                    (Party::Session(child.clone()), me.clone())
                } else {
                    (me.clone(), Party::Session(entry.thread.clone()))
                };
                let style = if *kind == ChildEventKind::Failure {
                    Style::default().fg(STOPPED)
                } else {
                    dim()
                };
                let (persona, name) = match &from {
                    Party::Session(from) => who(crew, from),
                    _ => ("agent".into(), party_name(crew, &from)),
                };
                let verb = match kind {
                    ChildEventKind::Report => {
                        format!(" {name} reported to {}: ", party_name(crew, &to))
                    }
                    ChildEventKind::Ask => format!(" {name} asked {}: ", party_name(crew, &to)),
                    ChildEventKind::Failure => format!(" {name} failed: "),
                };
                lines.extend(short_lines(
                    vec![tag_span(&persona), Span::styled(verb, style)],
                    text,
                    width,
                    style,
                ));
            }
            EntryKind::Ask {
                message,
                options,
                origin,
                answer,
                ..
            } => {
                let amber = Style::default().fg(NEEDS_YOU);
                lines.push(TuiLine::default());
                lines.push(head_line(crew, &me, Some(&up), at_ms, Some(NEEDS_YOU)));
                lines.extend(body_lines(&format!("? {message}"), width, amber));
                if !options.is_empty() {
                    let choices = options
                        .iter()
                        .map(|option| format!("[{option}]"))
                        .collect::<Vec<_>>()
                        .join(" ");
                    lines.extend(body_lines(&choices, width, amber));
                }
                if let Some(leaf) = origin {
                    let mut route: Vec<String> = path_to_root(&crew.members, leaf)
                        .iter()
                        .take_while(|step| *step != id)
                        .map(|step| who(crew, step).1)
                        .collect();
                    route.push(who(crew, id).1);
                    route.push(party_name(crew, &up));
                    let leaf_name = who(crew, leaf).1;
                    lines.extend(body_lines(
                        &format!("asked by {leaf_name} · {}", route.join(" › ")),
                        width,
                        dim(),
                    ));
                    if is_root && answer.is_none() {
                        lines.extend(body_lines(
                            &format!("your answer goes to {leaf_name} word for word"),
                            width,
                            dim(),
                        ));
                    }
                }
                if let Some(answer) = answer {
                    let head = if is_root {
                        head_line(crew, &Party::You, None, None, None)
                    } else {
                        TuiLine::from(Span::styled("Answer", dim().add_modifier(Modifier::BOLD)))
                    };
                    lines.push(head);
                    lines.extend(body_lines(answer, width, Style::default()));
                }
            }
            EntryKind::Answer { .. } => {}
            EntryKind::Rejected => {
                lines.push(TuiLine::from(Span::styled(
                    "  ~ you rejected the question",
                    dim(),
                )));
            }
            EntryKind::Cleared(reason) => {
                lines.push(TuiLine::from(Span::styled(
                    clip(&format!("── context cleared: {reason}"), width.max(1)),
                    dim(),
                )));
            }
        }
    }
    if is_root && let Some(delta) = &crew.chat_delta {
        lines.push(TuiLine::default());
        lines.push(head_line(crew, &me, None, None, None));
        lines.extend(body_lines(delta, width, Style::default()));
    }
    if lines.first().is_some_and(|line| line.spans.is_empty()) {
        lines.remove(0);
    }
    lines
}

/// The Crew view: the tree under "You", each member as its tag, name, state
/// word and caption with its newest order or report under it, `picked`
/// marked; then the flow between the parties, newest first.
pub fn crew_lines(crew: &Crew, picked: &str, width: usize) -> Vec<TuiLine<'static>> {
    let heading = Style::default().fg(ACCENT).add_modifier(Modifier::BOLD);
    let mut lines = vec![TuiLine::from(vec![
        Span::raw("  "),
        Span::styled(
            "You",
            Style::default().fg(BRASS).add_modifier(Modifier::BOLD),
        ),
    ])];
    for node in tree_order(crew) {
        let Some(member) = crew.member(&node.id) else {
            continue;
        };
        let is_picked = node.id == picked;
        let marker = if is_picked { "› " } else { "  " };
        let mut spans = vec![
            Span::styled(marker, Style::default().fg(ACCENT)),
            Span::styled(node.lead.clone(), dim()),
        ];
        let name_style = if is_picked {
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
        } else {
            Style::default().add_modifier(Modifier::BOLD)
        };
        spans.push(tag_span(&member.persona));
        spans.push(Span::styled(format!(" {} ", member.name), name_style));
        spans.extend(word_spans(crew, member, true));
        lines.push(clip_spans(spans, width));
        if let Some((kind, text)) = newest_exchange(crew, &node.id) {
            lines.push(clip_spans(
                vec![
                    Span::raw("  "),
                    Span::styled(format!("{}   ", node.under), dim()),
                    Span::styled(format!("{}: {}", kind.label(), first_line(text)), dim()),
                ],
                width,
            ));
        }
    }
    lines.push(TuiLine::default());
    lines.push(TuiLine::from(Span::styled("FLOW", heading)));
    let items = flow(crew);
    if items.is_empty() {
        lines.push(TuiLine::from(Span::styled(
            "nothing between agents yet",
            dim(),
        )));
    }
    for item in items {
        let style = match item.kind {
            FlowKind::Failure => Style::default().fg(STOPPED),
            FlowKind::Question | FlowKind::Ask => Style::default().fg(NEEDS_YOU),
            _ => dim(),
        };
        let mut spans = party_spans(crew, &item.from, None);
        spans.push(Span::styled(" → ", dim()));
        spans.extend(party_spans(crew, &item.to, None));
        if let Some(time) = item.at_ms.and_then(clock) {
            spans.push(Span::styled(format!(" · {time}"), dim()));
        }
        spans.push(Span::styled(
            format!("  {}: {}", item.kind.label(), first_line(item.text)),
            style,
        ));
        lines.push(clip_spans(spans, width));
    }
    lines
}

/// A member's tag, state word and caption, as the crew line and the Tasks
/// view show them.
fn member_spans(crew: &Crew, member: &Member, caption: bool) -> Vec<Span<'static>> {
    let mut spans = vec![tag_span(&member.persona), Span::raw(" ")];
    spans.extend(word_spans(crew, member, caption));
    spans
}

/// A member's state word in the tree, then what it is doing while it works
/// when `caption` is set.
fn word_spans(crew: &Crew, member: &Member, caption: bool) -> Vec<Span<'static>> {
    let word = crew_word(crew, member);
    let mut spans = vec![Span::styled(
        word.text().into_owned(),
        Style::default().fg(state_colour(word)),
    )];
    if caption
        && word == StateWord::Working
        && let Some(text) = crew
            .activity
            .get(&member.id)
            .and_then(|phase| activity_caption(phase, &crew.members))
    {
        spans.push(Span::styled(format!(" {text}"), dim()));
    }
    spans
}

/// The crew line under the status line: each member's tag, state word and
/// what it is doing, clipped to `width`.
pub fn crew_line(crew: &Crew, width: usize) -> TuiLine<'static> {
    let mut spans = Vec::new();
    for (index, member) in crew.members.iter().enumerate() {
        if index > 0 {
            spans.push(Span::styled("  ", dim()));
        }
        spans.extend(member_spans(crew, member, true));
    }
    clip_spans(spans, width)
}

/// Cuts spans to `width` characters, ending the cut one with '…'.
pub fn clip_spans(spans: Vec<Span<'static>>, width: usize) -> TuiLine<'static> {
    let mut used = 0;
    let mut kept = Vec::new();
    for span in spans {
        let len = span.content.chars().count();
        if used + len <= width {
            used += len;
            kept.push(span);
            continue;
        }
        let room = width.saturating_sub(used);
        if room > 0 {
            kept.push(Span::styled(clip(&span.content, room), span.style));
        }
        break;
    }
    TuiLine::from(kept)
}

/// The Tasks view: a progress bar, then the task list grouped by status,
/// each row `kind  content  <owner tag> state`.
pub fn tasks_lines(crew: &Crew, width: usize) -> Vec<TuiLine<'static>> {
    let mut lines = Vec::new();
    if crew.todos.is_empty() {
        lines.push(TuiLine::from(Span::styled("no tasks yet", dim())));
        return lines;
    }
    let total = crew.todos.len();
    let done = crew
        .todos
        .iter()
        .filter(|item| item.status == TodoStatus::Done)
        .count();
    let in_progress = crew
        .todos
        .iter()
        .filter(|item| item.status == TodoStatus::InProgress)
        .count();
    let mut bar = task_bar(
        done,
        in_progress,
        total,
        width.saturating_sub(16).clamp(4, 30),
    );
    bar.push(Span::styled(format!("  {done} of {total} done"), dim()));
    lines.push(TuiLine::from(bar));
    for (heading, items) in task_groups(&crew.todos) {
        lines.push(TuiLine::default());
        lines.push(TuiLine::from(Span::styled(
            heading,
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        )));
        for item in items {
            let kind = item.kind.as_deref().unwrap_or("");
            let owner = item
                .owner
                .as_deref()
                .and_then(|owner| crew.member(owner))
                .map(|member| member_spans(crew, member, false))
                .unwrap_or_default();
            let owner_width: usize = owner.iter().map(|span| span.content.chars().count()).sum();
            let content_room = width.saturating_sub(2 + 9 + owner_width + 2).max(8);
            let content_style = if item.status == TodoStatus::Done {
                dim()
            } else {
                Style::default()
            };
            let mut spans = vec![
                Span::styled(format!("  {kind:<8} "), dim()),
                Span::styled(
                    format!("{:<content_room$}", clip(&item.content, content_room)),
                    content_style,
                ),
            ];
            if !owner.is_empty() {
                spans.push(Span::raw("  "));
                spans.extend(owner);
            }
            lines.push(clip_spans(spans, width));
        }
    }
    lines
}

/// The Files view. `NOW` leads with the newest edit, then `CHANGED IN THIS
/// SESSION` lists every changed path, newest first, with `selected` marked.
/// With `detail` set, the selected file's diff lines replace the list.
pub fn files_lines(
    crew: &Crew,
    selected: Option<usize>,
    detail: bool,
    width: usize,
    now_ms: u64,
) -> Vec<TuiLine<'static>> {
    let heading = Style::default().fg(ACCENT).add_modifier(Modifier::BOLD);
    let mut lines = Vec::new();
    if detail && let Some(file) = selected.and_then(|index| crew.files.get(index)) {
        let mut spans = vec![Span::styled(format!("{}  ", file.path), heading)];
        if let Some((added, removed)) = file.lines {
            spans.extend(counts_spans(added, removed));
        }
        spans.push(Span::styled("  (esc back)", dim()));
        lines.push(clip_spans(spans, width));
        if file.diff.is_empty() {
            lines.push(TuiLine::from(Span::styled(
                "no diff lines: the file was written whole or changed by a command",
                dim(),
            )));
        } else {
            lines.extend(diff_lines(&file.diff, width));
        }
        return lines;
    }
    if let Some(now) = &crew.now_edit {
        let (persona, name) = who(crew, &now.by);
        let verb = if now.finished { "edited" } else { "is editing" };
        lines.push(TuiLine::from(Span::styled("NOW", heading)));
        lines.push(clip_spans(
            vec![
                tag_span(&persona),
                Span::raw(format!(" {name} {verb} {}", now.path)),
            ],
            width,
        ));
        for tail in &now.tail {
            lines.push(clip_spans(
                vec![Span::raw(CHAT_INDENT), Span::styled(tail.clone(), dim())],
                width,
            ));
        }
        lines.push(TuiLine::default());
    }
    lines.push(TuiLine::from(Span::styled(
        "CHANGED IN THIS SESSION",
        heading,
    )));
    if crew.files.is_empty() {
        lines.push(TuiLine::from(Span::styled("nothing changed yet", dim())));
        return lines;
    }
    let path_room = width.saturating_sub(4 + 14 + 20).max(12);
    for (index, file) in crew.files.iter().enumerate() {
        let marker = if selected == Some(index) {
            "› "
        } else {
            "  "
        };
        let mut spans = vec![
            Span::styled(marker, Style::default().fg(ACCENT)),
            Span::raw(format!("{}  ", file.op.letter())),
            Span::raw(format!("{:<path_room$}", clip(&file.path, path_room))),
        ];
        match file.lines {
            Some((added, removed)) => {
                let counts = format!("+{added} −{removed}");
                spans.push(Span::raw("  "));
                spans.extend(counts_spans(added, removed));
                spans.push(Span::raw(
                    " ".repeat(12usize.saturating_sub(counts.chars().count())),
                ));
            }
            None => spans.push(Span::raw(" ".repeat(14))),
        }
        let (_, name) = who(crew, &file.by);
        let when = file
            .at_ms
            .map(|at_ms| format!(" · {}", age(now_ms, at_ms)))
            .unwrap_or_default();
        spans.push(Span::styled(format!("  {name}{when}"), dim()));
        let mut line = clip_spans(spans, width);
        if selected == Some(index) {
            line = line.style(Style::default().add_modifier(Modifier::BOLD));
        }
        lines.push(line);
    }
    lines
}

#[cfg(test)]
mod tests {
    use bosun_common::crew::crew_members;
    use bosun_common::session::ActivityPhase;
    use bosun_common::session::Block;
    use bosun_common::session::Event;
    use bosun_common::session::Message;
    use bosun_common::session::Role;
    use bosun_common::session::Session;
    use bosun_common::session::SessionOverview;
    use bosun_common::session::SessionState;
    use bosun_common::session::SessionView;
    use serde_json::Value;
    use serde_json::json;

    use super::*;

    fn line_text(line: &TuiLine) -> String {
        line.to_string()
    }

    fn texts(lines: &[TuiLine]) -> Vec<String> {
        lines.iter().map(line_text).collect()
    }

    fn view(id: &str, owner: &str, parent: Option<&str>, persona: &str) -> SessionView {
        SessionView {
            session: Session {
                id: id.into(),
                node: "n1".into(),
                repo_url: None,
                git_ref: None,
                dir: "/work".into(),
                model: "m".into(),
                persona: Some(persona.into()),
                parent_id: parent.map(str::to_string),
                owner_id: owner.into(),
                permission: bosun_common::session::Permission::ReadWrite,
                allowed_tools: "*".into(),
                mcp_servers: "".into(),
                state: SessionState::Running,
                interrupt_cause: None,
                created_at_secs: 0,
                prompt: None,
                summary: None,
            },
            overview: SessionOverview::default(),
        }
    }

    fn message(role: Role, block: Block) -> Event {
        Event::Message {
            at_ms: None,
            message: Message { role, block },
        }
    }

    fn call(id: &str, name: &str, args: Value) -> Event {
        message(
            Role::Assistant,
            Block::ToolCall {
                id: id.into(),
                name: name.into(),
                args,
                continues_completion: false,
            },
        )
    }

    fn result(id: &str, name: &str, content: Value) -> Event {
        message(
            Role::User,
            Block::ToolResult {
                id: id.into(),
                name: name.into(),
                is_error: false,
                content,
            },
        )
    }

    fn text(role: Role, text: &str) -> Event {
        message(role, Block::Text { text: text.into() })
    }

    /// A crew of a lead `root` and one builder `child`.
    fn crew() -> Crew {
        let mut crew = Crew::new("root");
        crew.set_members(crew_members(
            "root",
            &[
                view("root", "root", None, "lead"),
                view("child", "root", Some("root"), "builder"),
            ],
            None,
        ));
        crew
    }

    fn child_event(child: &str, kind: ChildEventKind, text: &str, origin: Option<&str>) -> Event {
        message(
            Role::Assistant,
            Block::ChildEvent {
                child_id: child.into(),
                kind,
                text: text.into(),
                origin: origin.map(str::to_string),
            },
        )
    }

    fn ask(text: &str, child_id: Option<&str>, answer: Option<&str>) -> Event {
        message(
            Role::Assistant,
            Block::Ask {
                message: text.into(),
                options: vec!["yes".into(), "no".into()],
                child_id: child_id.map(str::to_string),
                answer: answer.map(str::to_string),
            },
        )
    }

    /// A crew three deep: lead `root`, builder `mid` under it, researcher
    /// `leaf` under `mid`.
    fn deep_crew() -> Crew {
        let mut mid = view("mid", "root", Some("root"), "builder");
        mid.session.created_at_secs = 1;
        let mut leaf = view("leaf", "root", Some("mid"), "researcher");
        leaf.session.created_at_secs = 2;
        let mut crew = Crew::new("root");
        crew.set_members(crew_members(
            "root",
            &[view("root", "root", None, "lead"), mid, leaf],
            None,
        ));
        crew
    }

    #[test]
    fn the_five_known_personas_fly_their_flags_in_their_colours() {
        let cases = [
            ("lead", Flag::P, "Ld", FLAG_WHITE, FLAG_BLUE),
            ("Architect", Flag::K, "Ar", FLAG_BLUE, FLAG_YELLOW),
            ("builder", Flag::O, "Bu", FLAG_YELLOW, FLAG_RED),
            ("reviewer", Flag::U, "Rv", FLAG_RED, FLAG_WHITE),
            ("researcher", Flag::G, "Rs", FLAG_YELLOW, FLAG_BLUE),
        ];
        for (persona, flag, tag, fg, bg) in cases {
            assert_eq!(persona_flag(persona), flag, "{persona}");
            assert_eq!(tag_text(persona), tag, "{persona}");
            let span = tag_span(persona);
            assert_eq!(span.content, tag);
            assert_eq!(
                (span.style.fg, span.style.bg),
                (Some(fg), Some(bg)),
                "{persona}"
            );
        }
    }

    #[test]
    fn another_persona_gets_a_spare_flag_that_stays_the_same() {
        for persona in ["designer", "tester", "ops", "x"] {
            let flag = persona_flag(persona);
            assert!(SPARE_FLAGS.contains(&flag), "{persona}: {flag:?}");
            assert_eq!(persona_flag(persona), flag, "the hash is stable");
            assert_eq!(
                persona_flag(&persona.to_uppercase()),
                flag,
                "case does not change the flag"
            );
        }
        assert_eq!(tag_text("designer"), "De");
        assert_eq!(tag_text("x"), "X ");
        // The FNV-1a of "designer" picks the same spare flag on every machine.
        assert_eq!(fnv1a(b"designer"), 0xd4f1_9184);
        assert_eq!(persona_flag("designer"), Flag::D);
        assert_eq!(persona_flag("tester"), Flag::X);
    }

    #[test]
    fn the_chat_draws_the_roots_thread_only() {
        let mut crew = crew();
        crew.apply("root", &text(Role::User, "please start"));
        crew.apply("child", &text(Role::User, "build the parser"));
        crew.apply("child", &text(Role::Assistant, "builder says"));
        crew.apply("child", &call("1", "file_read", json!({"path": "a"})));
        crew.apply("root", &text(Role::Assistant, "lead says"));
        let chat = texts(&chat_lines(&crew, 60)).join("\n");
        assert!(chat.contains("lead says"), "{chat}");
        assert!(
            !chat.contains("builder says") && !chat.contains("build the parser"),
            "a child's thread stays out of the chat: {chat}"
        );
    }

    #[test]
    fn a_surfaced_question_draws_its_path_and_the_answer_to_the_leaf() {
        let mut crew = deep_crew();
        crew.apply("leaf", &ask("which db?", None, None));
        crew.apply(
            "mid",
            &child_event("leaf", ChildEventKind::Ask, "which db?", Some("leaf")),
        );
        crew.apply("mid", &ask("which db?", Some("leaf"), None));
        crew.apply(
            "root",
            &child_event("mid", ChildEventKind::Ask, "which db?", Some("leaf")),
        );
        crew.apply("root", &ask("which db?", Some("mid"), None));
        let chat = texts(&chat_lines(&crew, 80)).join("\n");
        assert!(chat.contains("Researcher › Builder › Lead › You"), "{chat}");

        crew.apply("leaf", &text(Role::User, "postgres"));
        crew.apply("root", &ask("which db?", Some("mid"), Some("postgres")));
        assert_eq!(flow(&crew)[0].kind, FlowKind::Answer);
        assert_eq!(flow(&crew)[0].to, Party::Session("leaf".into()));
    }

    #[test]
    fn the_tree_puts_each_member_under_its_parent_at_any_depth() {
        let mut builder = view("b", "root", Some("root"), "builder");
        builder.session.created_at_secs = 1;
        let mut reviewer = view("r", "root", Some("root"), "reviewer");
        reviewer.session.created_at_secs = 2;
        let mut grandchild = view("g", "root", Some("b"), "researcher");
        grandchild.session.created_at_secs = 3;
        let mut orphan = view("o", "root", Some("gone"), "architect");
        orphan.session.created_at_secs = 4;
        let mut crew = Crew::new("root");
        crew.set_members(crew_members(
            "root",
            &[
                orphan,
                grandchild,
                reviewer,
                builder,
                view("root", "root", None, "lead"),
            ],
            None,
        ));
        let nodes: Vec<(&str, usize)> = tree_order(&crew)
            .iter()
            .map(|node| (crew.member(&node.id).unwrap().id.as_str(), node.depth))
            .collect::<Vec<_>>()
            .into_iter()
            .collect();
        assert_eq!(
            nodes,
            vec![("root", 0), ("b", 1), ("g", 2), ("r", 1), ("o", 1)],
            "a grandchild sits under its parent; a member whose parent left hangs under the root"
        );
        let order = tree_order(&crew);
        // The grandchild's parent has siblings below it, so its line runs on.
        assert_eq!(order[2].lead.chars().filter(|c| *c == '│').count(), 1);
        assert!(order[4].lead.ends_with("└─ "), "the last sibling closes");
        assert!(
            tree_order(&Crew::new("root")).is_empty(),
            "no root, no tree"
        );
    }

    #[test]
    fn the_flow_lists_what_passed_between_parties_newest_first() {
        let mut crew = crew();
        crew.apply(
            "root",
            &call(
                "1",
                "spawn",
                json!({"persona": "builder", "instructions": "build"}),
            ),
        );
        crew.apply("root", &result("1", "spawn", json!({"child_id": "child"})));
        crew.apply("child", &text(Role::Assistant, "working on it"));
        crew.apply(
            "root",
            &child_event("child", ChildEventKind::Report, "built", None),
        );
        crew.apply("root", &ask("ship it?", None, None));
        crew.apply("root", &text(Role::User, "yes"));
        let items: Vec<(FlowKind, Party, Party)> = flow(&crew)
            .into_iter()
            .map(|item| (item.kind, item.from, item.to))
            .collect();
        let root = || Party::Session("root".into());
        let child = || Party::Session("child".into());
        assert_eq!(
            items,
            vec![
                (FlowKind::Answer, Party::You, root()),
                (FlowKind::Question, root(), Party::You),
                (FlowKind::Report, child(), root()),
                (FlowKind::Order, root(), child()),
            ]
        );
    }

    #[test]
    fn a_childs_edit_stays_out_of_the_chat() {
        let mut crew = crew();
        crew.apply(
            "child",
            &call(
                "1",
                "edit",
                json!({"path": "src/a.rs", "old": "keep\nold line\nend", "new": "keep\nnew line\nend"}),
            ),
        );
        crew.apply(
            "child",
            &result(
                "1",
                "edit",
                json!({"replaced": true, "added": 1, "removed": 1}),
            ),
        );
        assert!(
            chat_lines(&crew, 60).is_empty(),
            "a child's edit is not the chat's"
        );
    }

    #[test]
    fn the_files_view_leads_with_the_newest_edit() {
        let mut crew = crew();
        crew.apply(
            "child",
            &call(
                "1",
                "file_write",
                json!({"path": "new.md", "content": "a\nb"}),
            ),
        );
        crew.apply(
            "child",
            &result(
                "1",
                "file_write",
                json!({"created": true, "added": 2, "removed": 0}),
            ),
        );
        crew.apply(
            "child",
            &call(
                "2",
                "edit",
                json!({"path": "new.md", "old": "a", "new": "c"}),
            ),
        );
        crew.apply(
            "child",
            &result(
                "2",
                "edit",
                json!({"replaced": true, "added": 1, "removed": 1}),
            ),
        );
        crew.apply(
            "root",
            &result(
                "3",
                "shell",
                json!({"stdout": "", "files": [
                    {"path": "gone.rs", "op": "deleted"},
                    {"path": "made.rs", "op": "created"}
                ]}),
            ),
        );
        let lines = texts(&files_lines(&crew, Some(2), false, 80, 0));
        assert!(lines[0] == "NOW" && lines[1].starts_with("Bu Builder edited new.md"));
        let row = lines
            .iter()
            .find(|line| line.contains("new.md") && line.contains("C  "))
            .expect("the file row");
        assert!(row.starts_with("› C  new.md"), "{row}");
        assert!(row.contains("+3 −1") && row.contains("Builder"), "{row}");

        let detail = texts(&files_lines(&crew, Some(2), true, 80, 0));
        assert!(detail[0].starts_with("new.md"));
        assert_eq!(&detail[1..], ["   − a", "   + c"]);
    }

    #[test]
    fn the_tasks_view_shows_the_owners_tag_and_state() {
        let mut crew = crew();
        crew.apply(
            "child",
            &Event::Todos {
                at_ms: None,
                items: vec![json!({"id": "x", "content": "child list", "status": "todo"})],
            },
        );
        assert!(crew.todos.is_empty(), "only the root's list is the crew's");
        crew.apply(
            "root",
            &Event::Todos {
                at_ms: None,
                items: vec![
                    json!({"id": "1", "content": "write docs", "status": "done", "kind": "other"}),
                    json!({"id": "2", "content": "build parser", "status": "in_progress", "kind": "build", "owner": "child"}),
                    json!({"id": "3", "content": "test it", "status": "todo"}),
                    json!({"id": "4", "status": "todo"}),
                ],
            },
        );
        let lines = texts(&tasks_lines(&crew, 60));
        assert!(lines[0].ends_with("1 of 3 done"), "{}", lines[0]);
        let row = lines
            .iter()
            .find(|line| line.contains("build parser"))
            .unwrap();
        assert!(row.starts_with("  build    build parser"), "{row}");
        assert!(row.ends_with("Bu working"), "{row}");
    }

    #[test]
    fn task_bar_splits_done_in_progress_and_the_rest() {
        let bar = task_bar(3, 1, 7, 14);
        let cells: Vec<(usize, Option<Color>)> = bar
            .iter()
            .map(|span| (span.content.chars().count(), span.style.fg))
            .collect();
        assert_eq!(
            cells,
            vec![(6, Some(ADDED)), (2, Some(ACCENT)), (6, Some(MUTED))]
        );
        assert!(task_bar(0, 0, 0, 10).is_empty());
        let full: usize = task_bar(7, 0, 7, 10)
            .iter()
            .map(|span| span.content.chars().count())
            .sum();
        assert_eq!(full, 10);
    }

    #[test]
    fn the_crew_line_shows_each_member_with_its_state_and_caption() {
        let mut crew = crew();
        crew.members[0].state = SessionState::WaitingForInput;
        crew.apply(
            "child",
            &Event::Activity {
                at_ms: 1,
                phase: ActivityPhase::ToolStarted {
                    name: "edit".into(),
                    target: Some("src/winsw.ts".into()),
                },
            },
        );
        assert_eq!(
            line_text(&crew_line(&crew, 80)),
            "Ld waiting on 1  Bu working editing winsw.ts"
        );
        assert_eq!(line_text(&crew_line(&crew, 24)), "Ld waiting on 1  Bu wor…");
    }

    #[test]
    fn age_moves_from_seconds_to_days() {
        assert_eq!(age(59_000, 0), "59s");
        assert_eq!(age(60_000, 0), "1m");
        assert_eq!(age(7_200_000, 0), "2h");
        assert_eq!(age(3 * 86_400_000, 0), "3d");
        assert_eq!(age(0, 5_000), "0s", "a stamp in the future reads as now");
    }
}
