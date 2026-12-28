//! The JSON Schema of the client API: one document that holds every type
//! the client routes take or send, each under its name in `$defs`. A frame
//! type's `event` is the frame's SSE `event:` field and its `data` the
//! frame's JSON body.

use bosun_common::crew::CrewFrame;
use bosun_common::crew::CrewView;
use bosun_common::crew::SessionWithStatus;
use bosun_common::crew::SinceYouLeft;
use bosun_common::crew::TreeCard;
use bosun_common::decision::TreeDecisions;
use bosun_common::edits::BranchPullRequest;
use bosun_common::edits::ChangesQuery;
use bosun_common::edits::DiffQuery;
use bosun_common::edits::EditMessageRequest;
use bosun_common::edits::OpenPullRequestRequest;
use bosun_common::edits::PullRequest;
use bosun_common::edits::PushResult;
use bosun_common::edits::SessionChanges;
use bosun_common::git_state::FileDiff;
use bosun_common::mcp::McpServer;
use bosun_common::secrets::SecretInfo;
use bosun_common::session::Session;
use bosun_common::session::SessionEventsFrame;
use bosun_common::session::SessionView;
use bosun_common::skills::SkillRepo;
use bosun_common::types::CreateSessionRequest;
use bosun_common::types::DirListing;
use bosun_common::types::ErrorBody;
use bosun_common::types::NodeUpdateRequest;
use bosun_store::team_models::ConnectionInfo;
use schemars::generate::SchemaSettings;
use serde_json::Value;
use serde_json::json;

use crate::api::AddMcpServerRequest;
use crate::api::AddMessageRequest;
use crate::api::AddSkillRepoRequest;
use crate::api::ChangeDecisionRequest;
use crate::api::DecisionMessageRequest;
use crate::api::DirsQuery;
use crate::api::EventsQuery;
use crate::api::HistoryPage;
use crate::api::HistoryQuery;
use crate::api::McpAuthorization;
use crate::api::ModelCallSummary;
use crate::api::NodeEnrolment;
use crate::api::PatchSkillRepoRequest;
use crate::api::PersonaSummary;
use crate::api::PushEndpoint;
use crate::api::PushPublicKey;
use crate::api::Reader;
use crate::api::SetConnectionRequest;
use crate::api::SetSecretRequest;
use crate::api::SetTeamModelRequest;
use crate::api::TeamModelSlot;
use crate::api::TreesQuery;
use crate::api::UpdateDecisionRequest;
use crate::api::UpdateMcpServerRequest;
use crate::api::UpdateSessionRequest;
use crate::api_tokens::ApiTokenSummary;
use crate::api_tokens::CreateApiTokenRequest;
use crate::api_tokens::NewApiToken;
use crate::identity::IdentityProviderSummary;
use crate::push::SubscriptionBody;
use crate::registry::NodeHealth;
use crate::sandboxes::SandboxWithJobs;
use crate::sandboxes::SaveTemplateRequest;
use crate::sandboxes::TemplateSummary;
use crate::sandboxes::TemplateVersions;
use crate::sign_in::InvitationStatus;
use crate::sign_in::Me;
use crate::sign_in::SignInStartQuery;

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
    generator.subschema_for::<SetSecretRequest>();
    generator.subschema_for::<SetConnectionRequest>();
    generator.subschema_for::<SetTeamModelRequest>();
    generator.subschema_for::<SubscriptionBody>();
    generator.subschema_for::<PushEndpoint>();
    generator.subschema_for::<DirsQuery>();
    generator.subschema_for::<HistoryQuery>();
    generator.subschema_for::<EventsQuery>();
    generator.subschema_for::<TreesQuery>();
    generator.subschema_for::<SignInStartQuery>();
    generator.subschema_for::<Reader>();
    generator.subschema_for::<UpdateDecisionRequest>();
    generator.subschema_for::<ChangeDecisionRequest>();
    generator.subschema_for::<DecisionMessageRequest>();
    generator.subschema_for::<ChangesQuery>();
    generator.subschema_for::<DiffQuery>();
    generator.subschema_for::<EditMessageRequest>();
    generator.subschema_for::<OpenPullRequestRequest>();
    generator.subschema_for::<SaveTemplateRequest>();
    generator.subschema_for::<CreateApiTokenRequest>();

    generator.subschema_for::<SessionWithStatus>();
    generator.subschema_for::<SessionView>();
    generator.subschema_for::<Session>();
    generator.subschema_for::<ModelCallSummary>();
    generator.subschema_for::<HistoryPage>();
    generator.subschema_for::<CrewView>();
    generator.subschema_for::<TreeCard>();
    generator.subschema_for::<SinceYouLeft>();
    generator.subschema_for::<TreeDecisions>();
    generator.subschema_for::<SessionChanges>();
    generator.subschema_for::<FileDiff>();
    generator.subschema_for::<BranchPullRequest>();
    generator.subschema_for::<PullRequest>();
    generator.subschema_for::<PushResult>();
    generator.subschema_for::<NodeHealth>();
    generator.subschema_for::<NodeEnrolment>();
    generator.subschema_for::<ApiTokenSummary>();
    generator.subschema_for::<NewApiToken>();
    generator.subschema_for::<DirListing>();
    generator.subschema_for::<PersonaSummary>();
    generator.subschema_for::<IdentityProviderSummary>();
    generator.subschema_for::<InvitationStatus>();
    generator.subschema_for::<Me>();
    generator.subschema_for::<SkillRepo>();
    generator.subschema_for::<McpServer>();
    generator.subschema_for::<McpAuthorization>();
    generator.subschema_for::<SecretInfo>();
    generator.subschema_for::<ConnectionInfo>();
    generator.subschema_for::<TeamModelSlot>();
    generator.subschema_for::<bosun_store::sandboxes::SandboxTemplate>();
    generator.subschema_for::<TemplateVersions>();
    generator.subschema_for::<TemplateSummary>();
    generator.subschema_for::<SandboxWithJobs>();
    generator.subschema_for::<bosun_common::types::ConversationPlaceView>();
    generator.subschema_for::<bosun_common::edits::CloneQuery>();
    generator.subschema_for::<PushPublicKey>();
    generator.subschema_for::<ErrorBody>();

    generator.subschema_for::<CrewFrame<'static>>();
    generator.subschema_for::<SessionEventsFrame>();

    json!({
        "$schema": meta_schema,
        "title": "Bosun client API",
        "description": "Every type the client routes under /api/v1 take or send, each under its name in $defs. A frame type (CrewFrame, SessionEventsFrame) describes one Server-Sent Events frame as {event, data}: event is the frame's SSE event: field, not a JSON field, and data is the frame's JSON body, the whole of the SSE data: field.",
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
                "snapshot",
                "members",
                "cost",
                "item",
                "tasks",
                "file",
                "now",
                "question",
                "decisions",
                "delta",
                "ended"
            ]
        );
        assert_eq!(
            frame_names(&schema, "SessionEventsFrame"),
            ["event", "delta", "history"]
        );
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
        ] {
            assert!(schema["$defs"][body].is_object(), "{body} is not named");
        }
    }

    /// `EventSource` fires its own `open` and `error` events, so a frame of
    /// either name would reach the client's connection handlers instead.
    #[test]
    fn no_frame_takes_a_name_event_source_uses() {
        let schema = client_api_schema();
        for frame_type in ["CrewFrame", "SessionEventsFrame"] {
            let names = frame_names(&schema, frame_type);
            for reserved in ["open", "error", "message"] {
                assert!(
                    !names.iter().any(|name| name == reserved),
                    "{frame_type} names a frame {reserved}"
                );
            }
        }
    }

    #[test]
    fn the_schema_names_no_avatar() {
        let schema = client_api_schema();
        for name in ["Avatar", "ShuffledAvatar", "PersonaLook"] {
            assert!(schema["$defs"].get(name).is_none(), "{name} is named");
        }
        assert!(!schema.to_string().contains("avatar"));
    }

    #[test]
    fn every_type_is_under_its_own_name() {
        let schema = client_api_schema();
        let defs = schema["$defs"].as_object().unwrap();
        assert!(defs.contains_key("ErrorBody"));
        assert!(defs.contains_key("CreateSessionRequest"));
        for gone in ["ProjectView", "ProjectFrame", "ProjectSummary"] {
            assert!(!defs.contains_key(gone), "{gone} is still named");
        }
        // schemars gives a second type of a name taken already a numbered
        // name, which a client cannot tell from the type's own.
        let numbered: Vec<&String> = defs
            .keys()
            .filter(|name| name.ends_with(|c: char| c.is_ascii_digit()))
            .collect();
        assert!(numbered.is_empty(), "{numbered:?}");
    }

    /// The front end generates its API types from this file, so a type that
    /// changes here must change there in the same commit.
    #[test]
    fn the_front_end_schema_file_is_current() {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web/src/api/schema.json");
        let mut current = serde_json::to_string_pretty(&client_api_schema()).unwrap();
        current.push('\n');
        if std::env::var_os("BOSUN_WRITE_SCHEMA").is_some_and(|value| value == "1") {
            std::fs::write(&path, &current).unwrap();
            return;
        }
        let committed = std::fs::read_to_string(&path).unwrap_or_default();
        assert!(
            committed == current,
            "{} differs from client_api_schema(); update it with \
             `BOSUN_SKIP_WEB_BUILD=1 BOSUN_WRITE_SCHEMA=1 cargo test -p bosun-control \
             the_front_end_schema_file_is_current`",
            path.display()
        );
    }
}
