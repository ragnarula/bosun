//! The JSON Schema of the client API: one document that holds every type
//! the client routes take or send, each under its name in `$defs`. A frame
//! type's `event` is the frame's SSE `event:` field and its `data` the
//! frame's JSON body.

use bosun_common::crew::CrewFrame;
use bosun_common::crew::CrewView;
use bosun_common::crew::SessionWithStatus;
use bosun_common::crew::TreeCard;
use bosun_common::mcp::McpServer;
use bosun_common::project::ProjectFrame;
use bosun_common::project::ProjectSummary;
use bosun_common::project::ProjectView;
use bosun_common::session::Session;
use bosun_common::session::SessionEventsFrame;
use bosun_common::session::SessionView;
use bosun_common::skills::SkillRepo;
use bosun_common::types::CreateSessionRequest;
use bosun_common::types::DirListing;
use bosun_common::types::ErrorBody;
use bosun_common::types::NodeUpdateRequest;
use schemars::generate::SchemaSettings;
use serde_json::Value;
use serde_json::json;

use crate::api::AddMcpServerRequest;
use crate::api::AddMessageRequest;
use crate::api::AddSkillRepoRequest;
use crate::api::DirsQuery;
use crate::api::EventsQuery;
use crate::api::HistoryPage;
use crate::api::HistoryQuery;
use crate::api::McpAuthorization;
use crate::api::ModelCallSummary;
use crate::api::PatchSkillRepoRequest;
use crate::api::PersonaSummary;
use crate::api::PushEndpoint;
use crate::api::PushPublicKey;
use crate::api::ShuffledAvatar;
use crate::api::UpdateMcpServerRequest;
use crate::api::UpdateSessionRequest;
use crate::push::SubscriptionBody;
use crate::registry::NodeHealth;
use crate::ui::ViewportReport;

pub fn client_api_schema() -> Value {
    let settings = SchemaSettings::draft2020_12();
    let meta_schema = settings.meta_schema.clone();
    let mut generator = settings.into_generator();

    generator.subschema_for::<CreateSessionRequest>();
    generator.subschema_for::<UpdateSessionRequest>();
    generator.subschema_for::<AddMessageRequest>();
    generator.subschema_for::<NodeUpdateRequest>();
    generator.subschema_for::<AddSkillRepoRequest>();
    generator.subschema_for::<PatchSkillRepoRequest>();
    generator.subschema_for::<AddMcpServerRequest>();
    generator.subschema_for::<UpdateMcpServerRequest>();
    generator.subschema_for::<SubscriptionBody>();
    generator.subschema_for::<PushEndpoint>();
    generator.subschema_for::<ViewportReport>();
    generator.subschema_for::<DirsQuery>();
    generator.subschema_for::<HistoryQuery>();
    generator.subschema_for::<EventsQuery>();

    generator.subschema_for::<SessionWithStatus>();
    generator.subschema_for::<SessionView>();
    generator.subschema_for::<Session>();
    generator.subschema_for::<ModelCallSummary>();
    generator.subschema_for::<HistoryPage>();
    generator.subschema_for::<CrewView>();
    generator.subschema_for::<TreeCard>();
    generator.subschema_for::<NodeHealth>();
    generator.subschema_for::<DirListing>();
    generator.subschema_for::<PersonaSummary>();
    generator.subschema_for::<ShuffledAvatar>();
    generator.subschema_for::<ProjectSummary>();
    generator.subschema_for::<ProjectView>();
    generator.subschema_for::<SkillRepo>();
    generator.subschema_for::<McpServer>();
    generator.subschema_for::<McpAuthorization>();
    generator.subschema_for::<PushPublicKey>();
    generator.subschema_for::<ErrorBody>();

    generator.subschema_for::<CrewFrame<'static>>();
    generator.subschema_for::<SessionEventsFrame>();
    generator.subschema_for::<ProjectFrame>();

    json!({
        "$schema": meta_schema,
        "title": "Bosun client API",
        "description": "Every type the client routes under /api/v1 take or send, each under its name in $defs. A frame type (CrewFrame, SessionEventsFrame, ProjectFrame) describes one Server-Sent Events frame as {event, data}: event is the frame's SSE event: field, not a JSON field, and data is the frame's JSON body, the whole of the SSE data: field.",
        "$defs": generator.take_definitions(true),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The `event` names a frame type's schema lists.
    fn frame_names(schema: &Value, frame_type: &str) -> Vec<String> {
        let variants = schema["$defs"][frame_type]["oneOf"]
            .as_array()
            .unwrap_or_else(|| panic!("{frame_type} has no variants"));
        variants
            .iter()
            .map(|variant| {
                variant["properties"]["event"]["const"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect()
    }

    #[test]
    fn the_schema_names_every_frame_of_every_stream() {
        let schema = client_api_schema();
        assert_eq!(
            frame_names(&schema, "CrewFrame"),
            [
                "snapshot", "members", "item", "tasks", "file", "now", "question", "delta", "ended"
            ]
        );
        assert_eq!(
            frame_names(&schema, "SessionEventsFrame"),
            ["event", "delta", "history"]
        );
        assert_eq!(frame_names(&schema, "ProjectFrame"), ["project", "gone"]);
        assert!(
            schema["description"]
                .as_str()
                .unwrap()
                .contains("SSE event")
        );
        for body in [
            "CrewView",
            "Member",
            "Item",
            "TodoItem",
            "FileChange",
            "NowEdit",
            "CrewQuestion",
            "CrewDelta",
            "CrewEnded",
            "EventFrame",
            "Event",
            "LiveDelta",
            "HistoryMarker",
            "ProjectView",
            "ProjectGone",
        ] {
            assert!(schema["$defs"][body].is_object(), "{body} is not named");
        }
    }

    #[test]
    fn every_type_is_under_its_own_name() {
        let schema = client_api_schema();
        let defs = schema["$defs"].as_object().unwrap();
        assert!(defs.contains_key("ErrorBody"));
        assert!(defs.contains_key("CreateSessionRequest"));
        // schemars gives a second type of a name taken already a numbered
        // name, which a client cannot tell from the type's own.
        let numbered: Vec<&String> = defs
            .keys()
            .filter(|name| name.ends_with(|c: char| c.is_ascii_digit()))
            .collect();
        assert!(numbered.is_empty(), "{numbered:?}");
    }
}
