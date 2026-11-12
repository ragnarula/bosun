//! The terminal's copy of a crew: the snapshot the control plane's crew
//! stream sends, with each later frame applied. Every frame carries the
//! complete current value of what it names, so applying one replaces the
//! copy; only a member's live paragraph adds up its deltas.

use std::collections::HashMap;

use bosun_common::crew::CrewQuestion;
use bosun_common::crew::CrewView;
use bosun_common::crew::FileChange;
use bosun_common::crew::Item;
use bosun_common::crew::ItemBody;
use bosun_common::crew::MAX_CHAT_ENTRIES;
use bosun_common::crew::MAX_FILES;
use bosun_common::crew::Member;
use bosun_common::crew::MemberState;
use bosun_common::crew::NowEdit;
use bosun_common::crew::Party;
use bosun_common::crew::TodoItem;
use bosun_common::crew::upward;
use serde::Deserialize;

/// One frame of the crew stream, named by its SSE `event:` field.
#[derive(Debug, Clone, PartialEq)]
pub enum CrewFrame {
    Snapshot(CrewView),
    Members(Vec<Member>),
    Item(Item),
    Tasks(Vec<TodoItem>),
    File(FileChange),
    Now(Option<NowEdit>),
    Question(Option<CrewQuestion>),
    Delta(Delta),
    /// The root's session is gone, and the server closes the stream.
    Ended,
}

/// Live output a member's loop broadcast.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Delta {
    pub member: String,
    pub text: String,
}

impl CrewFrame {
    /// The frame named `event` with the JSON body `data`. None for a name
    /// this client does not know, or a body that does not parse.
    pub fn parse(event: &str, data: &str) -> Option<CrewFrame> {
        fn body<T: for<'de> Deserialize<'de>>(data: &str) -> Option<T> {
            serde_json::from_str(data).ok()
        }
        Some(match event {
            "snapshot" => CrewFrame::Snapshot(body(data)?),
            "members" => CrewFrame::Members(body(data)?),
            "item" => CrewFrame::Item(body(data)?),
            "tasks" => CrewFrame::Tasks(body(data)?),
            "file" => CrewFrame::File(body(data)?),
            "now" => CrewFrame::Now(body(data)?),
            "question" => CrewFrame::Question(body(data)?),
            "delta" => CrewFrame::Delta(body(data)?),
            "ended" => CrewFrame::Ended,
            _ => return None,
        })
    }
}

/// A crew as the stream has given it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CrewState {
    pub root_id: String,
    pub members: Vec<Member>,
    /// Oldest first.
    pub items: Vec<Item>,
    pub tasks: Vec<TodoItem>,
    /// Newest change first.
    pub files: Vec<FileChange>,
    pub now: Option<NowEdit>,
    pub question: Option<CrewQuestion>,
    /// Each member's live paragraph, by member id.
    pub live: HashMap<String, String>,
}

impl From<CrewView> for CrewState {
    fn from(view: CrewView) -> Self {
        CrewState {
            root_id: view.root_id,
            members: view.members,
            items: view.items,
            tasks: view.tasks,
            files: view.files,
            now: view.now,
            question: view.question,
            live: HashMap::new(),
        }
    }
}

impl CrewState {
    /// Applies one frame. `Ended` changes nothing: the caller leaves the
    /// crew.
    pub fn apply(&mut self, frame: CrewFrame) {
        match frame {
            CrewFrame::Snapshot(view) => *self = view.into(),
            CrewFrame::Members(members) => {
                let earlier = std::mem::replace(&mut self.members, members);
                let working = |members: &[Member], id: &str| {
                    members.iter().any(|member| {
                        member.id == id && member.status.state == MemberState::Working
                    })
                };
                let members = &self.members;
                // A delta can arrive before the frame that shows its member
                // working, so only a member that stops working, or leaves,
                // loses its paragraph.
                self.live.retain(|id, _| {
                    members.iter().any(|member| &member.id == id)
                        && (working(members, id) || !working(&earlier, id))
                });
            }
            CrewFrame::Item(item) => {
                if matches!(item.body, ItemBody::Text { .. }) {
                    self.live.remove(&item.author);
                }
                match self.items.iter_mut().find(|held| held.id == item.id) {
                    Some(held) => *held = item,
                    None => {
                        if self.items.len() >= MAX_CHAT_ENTRIES {
                            self.items.remove(0);
                        }
                        self.items.push(item);
                    }
                }
            }
            CrewFrame::Tasks(tasks) => self.tasks = tasks,
            CrewFrame::File(file) => {
                self.files.retain(|held| held.path != file.path);
                self.files.insert(0, file);
                self.files.truncate(MAX_FILES);
            }
            CrewFrame::Now(now) => self.now = now,
            CrewFrame::Question(question) => self.question = question,
            CrewFrame::Delta(Delta { member, text }) => {
                self.live.entry(member).or_default().push_str(&text);
            }
            CrewFrame::Ended => {}
        }
    }

    pub fn member(&self, id: &str) -> Option<&Member> {
        self.members.iter().find(|member| member.id == id)
    }

    pub fn root(&self) -> Option<&Member> {
        self.member(&self.root_id)
    }

    /// Where member `id`'s questions and reports go.
    pub fn upward(&self, id: &str) -> Option<Party> {
        upward(&self.members, &self.root_id, id)
    }
}

#[cfg(test)]
mod tests {
    use bosun_common::crew::FileOp;
    use bosun_common::crew::fixtures::*;
    use bosun_common::session::Role;
    use serde_json::json;

    use super::*;

    /// The crew of a lead `root` and a builder `child`, both working, with
    /// one item from each.
    fn state() -> CrewState {
        let mut crew = crew();
        crew.apply(1, "root", &text(Role::User, "build it"));
        crew.apply(2, "child", &text(Role::Assistant, "on it"));
        crew.view().into()
    }

    fn item(id: &str, author: &str, body: ItemBody) -> Item {
        Item {
            id: id.into(),
            author: author.into(),
            threads: vec![author.into()],
            at_ms: None,
            flow: None,
            body,
        }
    }

    fn file(path: &str, by: &str) -> FileChange {
        FileChange {
            path: path.into(),
            op: FileOp::Edited,
            lines: Some((1, 0)),
            by: by.into(),
            at_ms: None,
            diff: Default::default(),
        }
    }

    fn delta(member: &str, text: &str) -> CrewFrame {
        CrewFrame::Delta(Delta {
            member: member.into(),
            text: text.into(),
        })
    }

    #[test]
    fn frames_parse_by_their_event_name() {
        let state = state();
        let snapshot = serde_json::to_string(&crew().view()).unwrap();
        assert!(matches!(
            CrewFrame::parse("snapshot", &snapshot),
            Some(CrewFrame::Snapshot(_))
        ));
        let members = serde_json::to_string(&state.members).unwrap();
        assert_eq!(
            CrewFrame::parse("members", &members),
            Some(CrewFrame::Members(state.members.clone()))
        );
        assert_eq!(
            CrewFrame::parse("delta", r#"{"member":"child","text":"he"}"#),
            Some(delta("child", "he"))
        );
        assert_eq!(
            CrewFrame::parse("question", "null"),
            Some(CrewFrame::Question(None))
        );
        assert_eq!(CrewFrame::parse("ended", "{}"), Some(CrewFrame::Ended));
        assert_eq!(CrewFrame::parse("later", "{}"), None, "an unknown frame");
        assert_eq!(
            CrewFrame::parse("item", "{}"),
            None,
            "a body that does not parse"
        );
    }

    #[test]
    fn a_snapshot_replaces_everything_and_drops_the_live_paragraphs() {
        let mut state = state();
        state.apply(delta("child", "half a thought"));
        state.apply(CrewFrame::File(file("a.rs", "child")));

        let mut fresh = crew();
        fresh.apply(7, "root", &text(Role::User, "start again"));
        state.apply(CrewFrame::Snapshot(fresh.view()));

        assert_eq!(state, CrewState::from(fresh.view()));
        assert!(state.live.is_empty());
    }

    #[test]
    fn an_item_is_added_or_replaced_by_its_id() {
        let mut state = state();
        let ids = |state: &CrewState| -> Vec<String> {
            state.items.iter().map(|item| item.id.clone()).collect()
        };
        assert_eq!(ids(&state), ["1", "2"]);

        state.apply(CrewFrame::Item(item("3", "root", ItemBody::Rejected)));
        assert_eq!(ids(&state), ["1", "2", "3"]);

        let changed = item(
            "1",
            "root",
            ItemBody::Text {
                text: "build it twice".into(),
            },
        );
        state.apply(CrewFrame::Item(changed.clone()));
        assert_eq!(
            ids(&state),
            ["1", "2", "3"],
            "a changed item keeps its place"
        );
        assert_eq!(state.items[0], changed);
    }

    #[test]
    fn the_items_keep_the_newest_when_full() {
        let mut state = CrewState::default();
        for n in 0..=MAX_CHAT_ENTRIES {
            state.apply(CrewFrame::Item(item(
                &n.to_string(),
                "root",
                ItemBody::Rejected,
            )));
        }
        assert_eq!(state.items.len(), MAX_CHAT_ENTRIES);
        assert_eq!(state.items[0].id, "1", "the oldest is dropped");
    }

    #[test]
    fn a_text_item_clears_its_authors_live_paragraph() {
        let mut state = state();
        state.apply(delta("child", "buil"));
        state.apply(delta("child", "ding"));
        state.apply(delta("root", "thinking"));
        assert_eq!(state.live["child"], "building");

        state.apply(CrewFrame::Item(item("3", "child", ItemBody::Rejected)));
        assert_eq!(
            state.live["child"], "building",
            "only a text item clears it"
        );

        let built = ItemBody::Text {
            text: "building".into(),
        };
        state.apply(CrewFrame::Item(item("4", "child", built)));
        assert!(!state.live.contains_key("child"));
        assert_eq!(state.live["root"], "thinking", "another member's stays");
    }

    #[test]
    fn a_member_that_stops_working_loses_its_live_paragraph() {
        let mut state = state();
        state.apply(delta("child", "half"));
        state.apply(delta("root", "still going"));
        let mut members = state.members.clone();
        let child = members
            .iter_mut()
            .find(|member| member.id == "child")
            .unwrap();
        child.status.state = MemberState::Idle;
        state.apply(CrewFrame::Members(members.clone()));

        assert_eq!(state.members, members);
        assert!(!state.live.contains_key("child"));
        assert_eq!(state.live["root"], "still going");

        let without_root: Vec<Member> = members.into_iter().filter(|m| m.id != "root").collect();
        state.apply(CrewFrame::Members(without_root));
        assert!(state.live.is_empty(), "a member that left loses it too");
    }

    #[test]
    fn a_delta_before_the_member_shows_working_keeps_its_paragraph() {
        let mut state = state();
        let idle = |state: &CrewState| -> Vec<Member> {
            let mut members = state.members.clone();
            for member in &mut members {
                member.status.state = MemberState::Idle;
            }
            members
        };
        let members = idle(&state);
        state.apply(CrewFrame::Members(members.clone()));
        state.apply(delta("child", "early"));
        state.apply(CrewFrame::Members(members));
        assert_eq!(
            state.live["child"], "early",
            "the frame that shows it working has not come yet"
        );
    }

    #[test]
    fn a_file_is_added_or_replaced_by_its_path_newest_first() {
        let mut state = state();
        state.apply(CrewFrame::File(file("a.rs", "child")));
        state.apply(CrewFrame::File(file("b.rs", "child")));
        state.apply(CrewFrame::File(file("a.rs", "root")));
        let files: Vec<(&str, &str)> = state
            .files
            .iter()
            .map(|file| (file.path.as_str(), file.by.as_str()))
            .collect();
        assert_eq!(files, [("a.rs", "root"), ("b.rs", "child")]);

        for n in 0..MAX_FILES {
            state.apply(CrewFrame::File(file(&format!("{n}.rs"), "child")));
        }
        assert_eq!(state.files.len(), MAX_FILES);
        assert_eq!(state.files[0].path, format!("{}.rs", MAX_FILES - 1));
    }

    #[test]
    fn tasks_now_and_the_question_are_replaced() {
        let mut state = state();
        let tasks: Vec<TodoItem> =
            serde_json::from_value(json!([{"content": "test it", "status": "todo"}])).unwrap();
        state.apply(CrewFrame::Tasks(tasks.clone()));
        assert_eq!(state.tasks, tasks);

        let now: NowEdit = serde_json::from_value(
            json!({"by": "child", "path": "a.rs", "tail": ["fn main() {}"], "finished": false}),
        )
        .unwrap();
        state.apply(CrewFrame::Now(Some(now.clone())));
        assert_eq!(state.now, Some(now));
        state.apply(CrewFrame::Now(None));
        assert_eq!(state.now, None);

        let question = CrewQuestion {
            item_id: "2".into(),
            origin: "root".into(),
            path: vec!["root".into()],
            caption: "ship it?".into(),
        };
        state.apply(CrewFrame::Question(Some(question.clone())));
        assert_eq!(state.question, Some(question));
        state.apply(CrewFrame::Question(None));
        assert_eq!(state.question, None);
    }
}
