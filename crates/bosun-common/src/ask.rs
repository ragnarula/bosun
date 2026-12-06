//! A question an agent asks with the `ask` tool: one or more parts, each with
//! the options the agent offers, and the reader's answer to each part.

use std::fmt;

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde_json::Value;
use thiserror::Error;

/// The most parts one ask may have.
pub const MAX_QUESTIONS: usize = 5;

/// The most options one part may offer.
pub const MAX_OPTIONS: usize = 8;

/// One answer an agent offers for a question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct QuestionOption {
    pub label: String,
    /// Why the option matters: what it costs and what it gives.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// The option the agent would pick. At most one option of a question is
    /// recommended.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub recommended: bool,
}

/// One part of an ask.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Question {
    pub message: String,
    pub options: Vec<QuestionOption>,
}

impl Question {
    /// A question whose options are labels alone.
    pub fn plain(message: impl Into<String>, labels: Vec<String>) -> Self {
        Question {
            message: message.into(),
            options: labels.into_iter().map(plain_option).collect(),
        }
    }
}

/// A question a session asked: the `ask` block of its thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Ask {
    pub questions: Vec<Question>,
    /// The direct child whose question this ask carries: a session that
    /// surfaced a child's question waits with this block at the end of
    /// its thread, and its model reads the name to know which child it
    /// can message to answer, deny, or cancel the question. None for a
    /// question the session asks on its own behalf.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_id: Option<String>,
    /// The answer as the session whose question it is received it.
    pub answer: Option<String>,
    /// The reader's answer to each question, in order, when the reader
    /// answered the questions one by one. Empty otherwise.
    pub answers: Vec<String>,
    /// The session whose own question this is: the asking session for
    /// its own question, or the origin leaf of the pending-ask binding for
    /// one it passes on. The loop stamps it, never the model. None on an
    /// ask stored before the field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
}

impl Ask {
    /// An unanswered ask of `questions`.
    pub fn new(questions: Vec<Question>) -> Self {
        Ask {
            questions,
            child_id: None,
            answer: None,
            answers: Vec::new(),
            origin: None,
        }
    }

    /// The first question's message, for a one-line notice.
    pub fn first_message(&self) -> &str {
        self.questions
            .first()
            .map(|question| question.message.as_str())
            .unwrap_or_default()
    }
}

/// An ask as it is stored. An ask stored before asks had several parts has
/// one `message` with plain `options`, and reads as one question.
#[derive(Deserialize)]
struct StoredAsk {
    #[serde(default)]
    questions: Option<Vec<Question>>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    options: Vec<String>,
    #[serde(default)]
    child_id: Option<String>,
    #[serde(default)]
    answer: Option<String>,
    #[serde(default)]
    answers: Vec<String>,
    #[serde(default)]
    origin: Option<String>,
}

impl<'de> Deserialize<'de> for Ask {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let stored = StoredAsk::deserialize(deserializer)?;
        let questions = match stored.questions {
            Some(questions) => questions,
            None => vec![Question::plain(
                stored.message.unwrap_or_default(),
                stored.options,
            )],
        };
        Ok(Ask {
            questions,
            child_id: stored.child_id,
            answer: stored.answer,
            answers: stored.answers,
            origin: stored.origin,
        })
    }
}

fn plain_option(label: String) -> QuestionOption {
    QuestionOption {
        label,
        detail: None,
        recommended: false,
    }
}

/// Why the `ask` tool refused its arguments. The model reads the message.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum InvalidAsk {
    #[error("give `questions`: at least one question, each with a `message`")]
    NoQuestions,
    #[error("give either `questions` or `message`, not both")]
    BothShapes,
    #[error("ask at most {MAX_QUESTIONS} questions at once")]
    TooManyQuestions,
    #[error("question {question} has no message")]
    EmptyMessage { question: usize },
    #[error("question {question} offers more than {MAX_OPTIONS} options")]
    TooManyOptions { question: usize },
    #[error("an option of question {question} has no label")]
    EmptyLabel { question: usize },
    #[error("question {question} recommends more than one option")]
    SeveralRecommended { question: usize },
    #[error("the arguments do not match the ask tool's schema: {0}")]
    Malformed(String),
}

/// The `ask` tool's arguments, read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AskArgs {
    /// None when the call passes a child's question on without writing its
    /// own: the ask carries the child's questions.
    pub questions: Option<Vec<Question>>,
    pub child_id: Option<String>,
}

/// An option as a model writes it: an object, or a bare label.
#[derive(Deserialize)]
#[serde(untagged)]
enum OptionArg {
    Label(String),
    Option(QuestionOption),
}

#[derive(Deserialize)]
struct QuestionArg {
    #[serde(default)]
    message: String,
    #[serde(default)]
    options: Vec<OptionArg>,
}

#[derive(Deserialize)]
struct RawAskArgs {
    #[serde(default)]
    questions: Option<Vec<QuestionArg>>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    options: Vec<String>,
    #[serde(default)]
    child_id: Option<String>,
}

/// Reads and checks the `ask` tool's arguments. A single `message` with plain
/// `options` reads as one question. Question numbers in errors start at 1.
pub fn parse_ask_args(args: &Value) -> Result<AskArgs, InvalidAsk> {
    let raw: RawAskArgs = serde_json::from_value(args.clone())
        .map_err(|error| InvalidAsk::Malformed(error.to_string()))?;
    let questions = match (raw.questions, raw.message) {
        (Some(_), Some(_)) => return Err(InvalidAsk::BothShapes),
        (Some(questions), None) => questions
            .into_iter()
            .map(|question| Question {
                message: question.message,
                options: question
                    .options
                    .into_iter()
                    .map(|option| match option {
                        OptionArg::Label(label) => plain_option(label),
                        OptionArg::Option(option) => option,
                    })
                    .collect(),
            })
            .collect(),
        (None, Some(message)) => vec![Question::plain(message, raw.options)],
        (None, None) if raw.child_id.is_some() => {
            return Ok(AskArgs {
                questions: None,
                child_id: raw.child_id,
            });
        }
        (None, None) => return Err(InvalidAsk::NoQuestions),
    };
    check_questions(&questions)?;
    Ok(AskArgs {
        questions: Some(questions),
        child_id: raw.child_id,
    })
}

fn check_questions(questions: &[Question]) -> Result<(), InvalidAsk> {
    if questions.is_empty() {
        return Err(InvalidAsk::NoQuestions);
    }
    if questions.len() > MAX_QUESTIONS {
        return Err(InvalidAsk::TooManyQuestions);
    }
    for (index, question) in questions.iter().enumerate() {
        let number = index + 1;
        if question.message.trim().is_empty() {
            return Err(InvalidAsk::EmptyMessage { question: number });
        }
        if question.options.len() > MAX_OPTIONS {
            return Err(InvalidAsk::TooManyOptions { question: number });
        }
        if question
            .options
            .iter()
            .any(|option| option.label.trim().is_empty())
        {
            return Err(InvalidAsk::EmptyLabel { question: number });
        }
        if question
            .options
            .iter()
            .filter(|option| option.recommended)
            .count()
            > 1
        {
            return Err(InvalidAsk::SeveralRecommended { question: number });
        }
    }
    Ok(())
}

/// The questions as one text for a model to read: each question with its
/// options, the recommended one marked. One question with no options is its
/// message alone.
pub fn render_questions(questions: &[Question]) -> String {
    let numbered = questions.len() > 1;
    questions
        .iter()
        .enumerate()
        .map(|(index, question)| {
            let mut text = if numbered {
                format!("{}. {}", index + 1, question.message)
            } else {
                question.message.clone()
            };
            for option in &question.options {
                text.push_str("\n- ");
                text.push_str(&option.label);
                if option.recommended {
                    text.push_str(" (recommended)");
                }
                if let Some(detail) = &option.detail {
                    text.push_str(": ");
                    text.push_str(detail);
                }
            }
            text
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// The reader's answer to one question: an option of the question by its
/// index, or the reader's own words.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ReaderAnswer {
    /// The question's index, from 0.
    pub question: usize,
    /// The chosen option's index, from 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option: Option<usize>,
    /// The reader's own words, instead of an option.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

// Lengths, not text, so a log line cannot hold what the reader wrote.
impl fmt::Debug for ReaderAnswer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReaderAnswer")
            .field("question", &self.question)
            .field("option", &self.option)
            .field("text_len", &self.text.as_ref().map(String::len))
            .finish()
    }
}

/// Why the reader's answers do not answer an ask. Question and option
/// numbers are the indexes the reader sent.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum InvalidAnswers {
    #[error("question {question} has no answer")]
    Missing { question: usize },
    #[error("the question has no part {question}")]
    UnknownQuestion { question: usize },
    #[error("question {question} is answered twice")]
    Duplicate { question: usize },
    #[error("question {question} has no option {option}")]
    UnknownOption { question: usize, option: usize },
    #[error("the answer to question {question} gives both an option and a text")]
    OptionAndText { question: usize },
}

/// Each question's answer text, in order: the chosen option's label or the
/// reader's own words. Every question needs exactly one answer.
pub fn answer_texts(
    questions: &[Question],
    answers: &[ReaderAnswer],
) -> Result<Vec<String>, InvalidAnswers> {
    let mut texts: Vec<Option<String>> = vec![None; questions.len()];
    for answer in answers {
        let index = answer.question;
        let Some(question) = questions.get(index) else {
            return Err(InvalidAnswers::UnknownQuestion { question: index });
        };
        let own_words = answer
            .text
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty());
        let text = match (answer.option, own_words) {
            (Some(_), Some(_)) => return Err(InvalidAnswers::OptionAndText { question: index }),
            (Some(option), None) => match question.options.get(option) {
                Some(chosen) => chosen.label.clone(),
                None => {
                    return Err(InvalidAnswers::UnknownOption {
                        question: index,
                        option,
                    });
                }
            },
            (None, Some(text)) => text.to_string(),
            (None, None) => return Err(InvalidAnswers::Missing { question: index }),
        };
        if texts[index].replace(text).is_some() {
            return Err(InvalidAnswers::Duplicate { question: index });
        }
    }
    texts
        .into_iter()
        .enumerate()
        .map(|(index, text)| text.ok_or(InvalidAnswers::Missing { question: index }))
        .collect()
}

/// The answer the asking session receives: one question's answer alone, or
/// each question followed by its answer.
pub fn delivered_text(questions: &[Question], answers: &[String]) -> String {
    if let [answer] = answers {
        return answer.clone();
    }
    questions
        .iter()
        .zip(answers)
        .enumerate()
        .map(|(index, (question, answer))| {
            format!("{}. {}\nAnswer: {answer}", index + 1, question.message)
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn option(label: &str) -> QuestionOption {
        plain_option(label.into())
    }

    fn two_questions() -> Vec<Question> {
        vec![
            Question {
                message: "Which database?".into(),
                options: vec![
                    QuestionOption {
                        label: "Postgres".into(),
                        detail: Some("Runs beside the app".into()),
                        recommended: true,
                    },
                    option("SQLite"),
                ],
            },
            Question {
                message: "Ship today?".into(),
                options: vec![option("Yes"), option("No")],
            },
        ]
    }

    #[test]
    fn several_questions_with_options_are_read() {
        let args = parse_ask_args(&json!({
            "questions": [
                {"message": "Which database?", "options": [
                    {"label": "Postgres", "detail": "Runs beside the app", "recommended": true},
                    {"label": "SQLite"},
                ]},
                {"message": "Ship today?", "options": ["Yes", "No"]},
            ]
        }))
        .unwrap();
        assert_eq!(args.questions, Some(two_questions()));
        assert_eq!(args.child_id, None);
    }

    #[test]
    fn the_old_shape_is_read_as_one_question() {
        let args = parse_ask_args(&json!({
            "message": "continue?",
            "options": ["yes", "no"],
            "child_id": "child-1",
        }))
        .unwrap();
        assert_eq!(
            args.questions,
            Some(vec![Question {
                message: "continue?".into(),
                options: vec![option("yes"), option("no")],
            }])
        );
        assert_eq!(args.child_id.as_deref(), Some("child-1"));
    }

    #[test]
    fn a_pass_up_without_questions_carries_none() {
        let args = parse_ask_args(&json!({"child_id": "child-1"})).unwrap();
        assert_eq!(args.questions, None);
        assert_eq!(args.child_id.as_deref(), Some("child-1"));
    }

    #[test]
    fn invalid_asks_are_refused() {
        let question =
            |message: &str, options: Value| json!({"message": message, "options": options});
        let cases = [
            (json!({}), InvalidAsk::NoQuestions),
            (json!({"questions": []}), InvalidAsk::NoQuestions),
            (
                json!({"questions": [question("a", json!([]))], "message": "b"}),
                InvalidAsk::BothShapes,
            ),
            (
                json!({"questions": vec![question("a", json!([])); MAX_QUESTIONS + 1]}),
                InvalidAsk::TooManyQuestions,
            ),
            (
                json!({"questions": [question("a", json!([])), question("  ", json!([]))]}),
                InvalidAsk::EmptyMessage { question: 2 },
            ),
            (
                json!({"message": ""}),
                InvalidAsk::EmptyMessage { question: 1 },
            ),
            (
                json!({"questions": [question("a", json!(vec!["x"; MAX_OPTIONS + 1]))]}),
                InvalidAsk::TooManyOptions { question: 1 },
            ),
            (
                json!({"questions": [question("a", json!([{"label": ""}]))]}),
                InvalidAsk::EmptyLabel { question: 1 },
            ),
            (
                json!({"questions": [question("a", json!([
                    {"label": "x", "recommended": true},
                    {"label": "y", "recommended": true},
                ]))]}),
                InvalidAsk::SeveralRecommended { question: 1 },
            ),
        ];
        for (args, expected) in cases {
            assert_eq!(parse_ask_args(&args), Err(expected), "{args}");
        }
        assert!(matches!(
            parse_ask_args(&json!({"questions": "a"})),
            Err(InvalidAsk::Malformed(_))
        ));
    }

    #[test]
    fn a_stored_old_ask_reads_as_one_question() {
        let ask: Ask = serde_json::from_value(json!({
            "message": "continue?",
            "options": ["yes", "no"],
            "answer": "yes",
            "child_id": "child-1",
        }))
        .unwrap();
        assert_eq!(
            ask.questions,
            vec![Question {
                message: "continue?".into(),
                options: vec![option("yes"), option("no")],
            }]
        );
        assert_eq!(ask.answer.as_deref(), Some("yes"));
        assert!(ask.answers.is_empty());
        assert_eq!(ask.child_id.as_deref(), Some("child-1"));
        assert_eq!(ask.origin, None);
    }

    #[test]
    fn an_ask_round_trips_with_its_answers() {
        let ask = Ask {
            questions: two_questions(),
            child_id: Some("child-1".into()),
            answer: Some("both".into()),
            answers: vec!["Postgres".into(), "today".into()],
            origin: Some("leaf-1".into()),
        };
        let json = serde_json::to_value(&ask).unwrap();
        assert_eq!(serde_json::from_value::<Ask>(json).unwrap(), ask);
    }

    fn pick(question: usize, option: usize) -> ReaderAnswer {
        ReaderAnswer {
            question,
            option: Some(option),
            text: None,
        }
    }

    fn words(question: usize, text: &str) -> ReaderAnswer {
        ReaderAnswer {
            question,
            option: None,
            text: Some(text.into()),
        }
    }

    #[test]
    fn answers_name_an_option_or_own_words_for_each_question() {
        let texts = answer_texts(&two_questions(), &[words(1, "next week"), pick(0, 1)]).unwrap();
        assert_eq!(texts, vec!["SQLite".to_string(), "next week".to_string()]);
    }

    #[test]
    fn invalid_answers_are_refused() {
        let questions = two_questions();
        let cases = [
            (vec![pick(0, 0)], InvalidAnswers::Missing { question: 1 }),
            (
                vec![pick(0, 0), words(1, "  ")],
                InvalidAnswers::Missing { question: 1 },
            ),
            (
                vec![pick(0, 0), pick(2, 0)],
                InvalidAnswers::UnknownQuestion { question: 2 },
            ),
            (
                vec![pick(0, 0), pick(0, 1), pick(1, 0)],
                InvalidAnswers::Duplicate { question: 0 },
            ),
            (
                vec![pick(0, 2), pick(1, 0)],
                InvalidAnswers::UnknownOption {
                    question: 0,
                    option: 2,
                },
            ),
            (
                vec![
                    ReaderAnswer {
                        question: 0,
                        option: Some(0),
                        text: Some("mine".into()),
                    },
                    pick(1, 0),
                ],
                InvalidAnswers::OptionAndText { question: 0 },
            ),
        ];
        for (answers, expected) in cases {
            assert_eq!(answer_texts(&questions, &answers), Err(expected));
        }
    }

    #[test]
    fn the_delivered_text_lists_each_question_with_its_answer() {
        let text = delivered_text(&two_questions(), &["Postgres".into(), "No".into()]);
        assert_eq!(
            text,
            "1. Which database?\nAnswer: Postgres\n\n2. Ship today?\nAnswer: No"
        );
    }

    #[test]
    fn one_question_delivers_its_answer_alone() {
        let questions = &two_questions()[..1];
        assert_eq!(delivered_text(questions, &["Postgres".into()]), "Postgres");
    }

    #[test]
    fn rendered_questions_carry_options_and_the_recommendation() {
        assert_eq!(
            render_questions(&two_questions()),
            "1. Which database?\n- Postgres (recommended): Runs beside the app\n- SQLite\n\n2. Ship today?\n- Yes\n- No"
        );
        let plain = [Question {
            message: "continue?".into(),
            options: vec![],
        }];
        assert_eq!(render_questions(&plain), "continue?");
    }
}
