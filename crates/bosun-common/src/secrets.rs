//! Secrets by name: the listing a client sees, the rules a name and a value
//! follow, the values a shell command gets as environment variables, and the
//! redaction that replaces a stored value with `[secret NAME]`.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;

/// The longest secret name, in bytes.
pub const MAX_SECRET_NAME_BYTES: usize = 64;

/// The shortest secret value, in characters. Redaction replaces every
/// occurrence of a value, so a short value would replace ordinary text in
/// every tool result.
pub const MIN_SECRET_VALUE_CHARS: usize = 8;

/// The longest secret value, in bytes. It bounds the work the live output
/// redaction does on each chunk.
pub const MAX_SECRET_VALUE_BYTES: usize = 8 * 1024;

/// One stored secret as a client sees it. The value is never part of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SecretInfo {
    pub name: String,
    pub created_at_secs: i64,
    /// When the value was last set.
    pub updated_at_secs: i64,
    /// When a tool call last used the secret, if one has.
    pub last_used_at_secs: Option<i64>,
    /// How many tool calls have used the secret.
    pub uses: i64,
}

/// Whether `name` can name a secret: `[A-Z][A-Z0-9_]*`, at most
/// `MAX_SECRET_NAME_BYTES` long, so it is also a portable environment
/// variable name.
pub fn secret_name_is_valid(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    name.len() <= MAX_SECRET_NAME_BYTES
        && first.is_ascii_uppercase()
        && bytes.all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
}

/// Whether `value` can be stored: between `MIN_SECRET_VALUE_CHARS` and
/// `MAX_SECRET_VALUE_BYTES` long.
pub fn secret_value_is_valid(value: &str) -> bool {
    value.chars().count() >= MIN_SECRET_VALUE_CHARS && value.len() <= MAX_SECRET_VALUE_BYTES
}

/// Environment variables set for one shell command only, from the secrets
/// the call named. `Debug` prints the names only, so a logged operation
/// never carries a value.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SecretEnv(pub BTreeMap<String, String>);

impl SecretEnv {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl std::fmt::Debug for SecretEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_set().entries(self.0.keys()).finish()
    }
}

/// A secret value held in memory, such as an OAuth client secret. `Debug`
/// prints `[redacted]`, so a logged value that holds one never carries it.
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct SecretString(String);

impl SecretString {
    pub fn new(value: String) -> Self {
        Self(value)
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for SecretString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[redacted]")
    }
}

/// Replaces each stored secret value with `[secret NAME]`. It matches exact
/// values only: a value that is encoded, split or changed in any other way
/// is not found.
#[derive(Clone, Default)]
pub struct Redactor {
    /// Each value with its marker, longest value first, so a value that
    /// contains another is replaced whole.
    secrets: Vec<(String, String)>,
}

impl std::fmt::Debug for Redactor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list()
            .entries(self.secrets.iter().map(|(_, marker)| marker))
            .finish()
    }
}

impl Redactor {
    /// Builds a redactor over `(name, value)` pairs. An empty value is
    /// skipped: it would match everywhere.
    pub fn new(secrets: impl IntoIterator<Item = (String, String)>) -> Self {
        let mut secrets: Vec<(String, String)> = secrets
            .into_iter()
            .filter(|(_, value)| !value.is_empty())
            .map(|(name, value)| (value, format!("[secret {name}]")))
            .collect();
        secrets.sort_by_key(|(value, _)| std::cmp::Reverse(value.len()));
        Self { secrets }
    }

    pub fn is_empty(&self) -> bool {
        self.secrets.is_empty()
    }

    pub fn redact_text(&self, text: &str) -> String {
        let mut text = text.to_string();
        for (value, marker) in &self.secrets {
            if text.contains(value.as_str()) {
                text = text.replace(value.as_str(), marker);
            }
        }
        text
    }

    /// Redacts every string in `value`, at any depth. Object keys are left
    /// as they are.
    pub fn redact_value(&self, value: &mut Value) {
        if self.is_empty() {
            return;
        }
        match value {
            Value::String(text) => *text = self.redact_text(text),
            Value::Array(items) => items.iter_mut().for_each(|item| self.redact_value(item)),
            Value::Object(fields) => fields
                .values_mut()
                .for_each(|field| self.redact_value(field)),
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
        }
    }

    /// Where the longest end of `text` that could be the start of a value
    /// begins, or `text.len()` when no end could be.
    fn pending_start(&self, text: &str) -> usize {
        let mut start = text.len();
        for (value, _) in &self.secrets {
            let earliest = text.len().saturating_sub(value.len() - 1);
            for index in earliest..start {
                if text.is_char_boundary(index) && value.starts_with(&text[index..]) {
                    start = index;
                    break;
                }
            }
        }
        start
    }
}

/// Redacts output that arrives in chunks. A value split across two chunks is
/// still found: the end of a chunk that could be the start of a value is held
/// back until the next chunk shows whether it is one.
pub struct StreamRedactor {
    redactor: Redactor,
    held: String,
}

impl StreamRedactor {
    pub fn new(redactor: Redactor) -> Self {
        Self {
            redactor,
            held: String::new(),
        }
    }

    /// Takes the next chunk and returns the text that is safe to send now.
    pub fn push(&mut self, chunk: &str) -> String {
        if self.redactor.is_empty() {
            return chunk.to_string();
        }
        self.held.push_str(chunk);
        let redacted = self.redactor.redact_text(&self.held);
        let start = self.redactor.pending_start(&redacted);
        self.held = redacted[start..].to_string();
        redacted[..start].to_string()
    }

    /// Returns the text still held back once the output has ended. It is not
    /// a whole value, or `push` would have replaced it.
    pub fn finish(self) -> String {
        self.held
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_secret_string_debugs_as_redacted() {
        let secret = SecretString::new("hunter2-value".into());
        assert_eq!(format!("{secret:?}"), "[redacted]");
        assert_eq!(secret.expose(), "hunter2-value");
    }

    fn redactor(secrets: &[(&str, &str)]) -> Redactor {
        Redactor::new(
            secrets
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string())),
        )
    }

    #[test]
    fn a_name_is_an_uppercase_environment_variable_name() {
        for name in ["GITHUB_TOKEN", "A", "X1", "A_B_9", &"A".repeat(64)] {
            assert!(secret_name_is_valid(name), "{name} is a valid name");
        }
        for name in [
            "",
            "github_token",
            "1TOKEN",
            "_TOKEN",
            "GITHUB-TOKEN",
            "GITHUB TOKEN",
            "TOKÉN",
            &"A".repeat(65),
        ] {
            assert!(!secret_name_is_valid(name), "{name} is not a valid name");
        }
    }

    #[test]
    fn a_value_is_at_least_eight_characters_and_at_most_the_byte_limit() {
        assert!(!secret_value_is_valid(""));
        assert!(!secret_value_is_valid("1234567"));
        assert!(secret_value_is_valid("12345678"));
        assert!(secret_value_is_valid(&"x".repeat(MAX_SECRET_VALUE_BYTES)));
        assert!(!secret_value_is_valid(
            &"x".repeat(MAX_SECRET_VALUE_BYTES + 1)
        ));
    }

    #[test]
    fn the_secret_env_debug_names_no_value() {
        let env = SecretEnv(BTreeMap::from([(
            "GITHUB_TOKEN".to_string(),
            "ghp_value123".to_string(),
        )]));
        let printed = format!("{env:?}");
        assert!(printed.contains("GITHUB_TOKEN"));
        assert!(!printed.contains("ghp_value123"));
    }

    #[test]
    fn every_occurrence_of_a_value_becomes_its_marker() {
        let redactor = redactor(&[("GITHUB_TOKEN", "ghp_abcdef123")]);
        assert_eq!(
            redactor.redact_text("token ghp_abcdef123 and ghp_abcdef123."),
            "token [secret GITHUB_TOKEN] and [secret GITHUB_TOKEN]."
        );
        assert_eq!(redactor.redact_text("nothing here"), "nothing here");
    }

    #[test]
    fn a_value_that_contains_another_is_replaced_whole() {
        let redactor = redactor(&[("SHORT", "abcdefgh"), ("LONG", "abcdefgh-ijklmnop")]);
        assert_eq!(
            redactor.redact_text("abcdefgh-ijklmnop abcdefgh"),
            "[secret LONG] [secret SHORT]"
        );
    }

    #[test]
    fn an_empty_value_is_never_matched() {
        let redactor = redactor(&[("EMPTY", "")]);
        assert!(redactor.is_empty());
        assert_eq!(redactor.redact_text("text"), "text");
    }

    #[test]
    fn every_string_in_a_value_is_redacted_and_keys_are_kept() {
        let redactor = redactor(&[("API_KEY", "sk-12345678")]);
        let mut value = json!({
            "output": "key=sk-12345678",
            "nested": [{ "text": "sk-12345678" }, 3, true, null],
            "sk-12345678": "key",
        });
        redactor.redact_value(&mut value);
        assert_eq!(
            value,
            json!({
                "output": "key=[secret API_KEY]",
                "nested": [{ "text": "[secret API_KEY]" }, 3, true, null],
                "sk-12345678": "key",
            })
        );
    }

    fn stream(redactor: Redactor, chunks: &[&str]) -> Vec<String> {
        let mut stream = StreamRedactor::new(redactor);
        let mut out: Vec<String> = chunks.iter().map(|chunk| stream.push(chunk)).collect();
        out.push(stream.finish());
        out
    }

    #[test]
    fn a_value_split_across_chunks_is_redacted() {
        let out = stream(
            redactor(&[("GITHUB_TOKEN", "ghp_abcdef123")]),
            &["token=ghp_ab", "cdef", "123 done\n"],
        );
        assert_eq!(out.concat(), "token=[secret GITHUB_TOKEN] done\n");
        assert_eq!(out[0], "token=", "the possible start of the value is held");
    }

    #[test]
    fn held_text_that_is_not_a_value_is_sent_with_the_next_chunk_or_at_the_end() {
        let out = stream(
            redactor(&[("GITHUB_TOKEN", "ghp_abcdef123")]),
            &["see ghp_", "x and ghp_ab"],
        );
        assert_eq!(out, ["see ", "ghp_x and ", "ghp_ab"]);
    }

    #[test]
    fn a_stream_without_secrets_passes_through() {
        let out = stream(Redactor::default(), &["a", "b"]);
        assert_eq!(out, ["a", "b", ""]);
    }

    #[test]
    fn a_held_end_stops_at_a_character_boundary() {
        let out = stream(redactor(&[("WORD", "éclair-1234")]), &["xé", "clair-1234!"]);
        assert_eq!(out.concat(), "x[secret WORD]!");
    }
}
