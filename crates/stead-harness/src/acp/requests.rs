//! What an agent asks the user: permission requests and forms.

use agent_client_protocol::v2::schema as acp;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::event::{Event, NativeSessionId, ToolCallId};
use crate::request::{
    AnswerError, OptionId, Question, QuestionAnswer, QuestionDefault, QuestionId, QuestionOption,
    RequestId,
};
use crate::time;

const YES: &str = "yes";
const NO: &str = "no";

/// A request of the agent's that waits for the user's answer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Pending {
    pub(super) id: RequestId,
    /// The agent's own id for it.
    pub(super) rpc_id: acp::RequestId,
    /// The event that opened it.
    pub(super) asked: Event,
    pub(super) kind: PendingKind,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum PendingKind {
    Permission {
        /// The terminal it is about, if the agent says so.
        terminal_id: Option<String>,
    },
    Form {
        fields: Vec<Field>,
    },
}

impl PendingKind {
    /// The answer that says that the request was cancelled.
    pub(super) fn cancelled(&self) -> Value {
        match self {
            Self::Permission { .. } => permission_answer(None),
            Self::Form { .. } => json!({"action": "cancel"}),
        }
    }
}

/// The answer to a permission request, which is the same in both versions of ACP. Without an
/// option, it was cancelled.
pub(super) fn permission_answer(option: Option<&OptionId>) -> Value {
    match option {
        Some(id) => json!({"outcome": {"outcome": "selected", "optionId": id}}),
        None => json!({"outcome": {"outcome": "cancelled"}}),
    }
}

/// The answer that says that the user didn't want to fill in a form.
pub(super) fn form_declined() -> Value {
    json!({"action": "decline"})
}

/// How a form's fields map onto [`Question`]s.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum FormFlavor {
    #[default]
    Generic,
    /// Antigravity pairs each `q<N>` with its `q<N>_other` text field and orders them by `N`.
    Agy,
}

/// A field of a form. Its name is also the id of its question.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Field {
    name: String,
    kind: FieldKind,
    /// Companion free-text field (such as agy's `q1_other`) folded into this question.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    other_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum FieldKind {
    Text {
        min_length: Option<u32>,
        max_length: Option<u32>,
        format: Option<TextFormat>,
    },
    Number {
        minimum: Option<f64>,
        maximum: Option<f64>,
    },
    Integer {
        minimum: Option<i64>,
        maximum: Option<i64>,
    },
    Boolean,
    /// One of these values. The id of an option is its number, from 1.
    Choice {
        values: Vec<String>,
    },
    /// Any of these values.
    Choices {
        values: Vec<String>,
        /// Whether the form needs a list even when the user selects nothing.
        is_required: bool,
    },
}

/// What a text has to be.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum TextFormat {
    Email,
    Uri,
    Date,
    DateTime,
}

impl TextFormat {
    fn read(format: acp::StringFormat) -> Result<Self, String> {
        match format {
            acp::StringFormat::Email => Ok(Self::Email),
            acp::StringFormat::Uri => Ok(Self::Uri),
            acp::StringFormat::Date => Ok(Self::Date),
            acp::StringFormat::DateTime => Ok(Self::DateTime),
            acp::StringFormat::Other(other) => Err(format!("an unknown format (\"{other}\")")),
            _ => Err("an unknown format".to_owned()),
        }
    }

    /// Checks for what can't be right. The agent checks the rest again.
    fn check(self, text: &str) -> Result<(), String> {
        let has_spaces = text.contains(|c: char| c.is_whitespace() || c.is_control());
        let (is_right, what) = match self {
            Self::Email => {
                let parts = text.rsplit_once('@');
                let is_right = parts.is_some_and(|(name, host)| {
                    !name.is_empty() && !host.is_empty() && !host.starts_with('.')
                });
                (is_right && !has_spaces, "an email address")
            }
            Self::Uri => {
                let scheme = text.split_once(':').map_or("", |(scheme, _)| scheme);
                let is_scheme = scheme.starts_with(|c: char| c.is_ascii_alphabetic())
                    && scheme
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c));
                (
                    is_scheme && !has_spaces,
                    "a URI, such as https://example.com",
                )
            }
            Self::Date => (time::is_date(text), "a date, such as 2026-12-31"),
            Self::DateTime => (
                time::is_date_time(text),
                "a date and time, such as 2026-12-31T18:00:00Z",
            ),
        };
        is_right
            .then_some(())
            .ok_or_else(|| format!("it isn't {what}"))
    }
}

/// A form that Stead can show.
pub(super) struct Form {
    /// The session that asks, or `None` for a form that belongs to a request of ours.
    pub(super) session_id: Option<NativeSessionId>,
    pub(super) call_id: Option<ToolCallId>,
    pub(super) questions: Vec<Question>,
    pub(super) fields: Vec<Field>,
}

/// Reads a form, whose wire format is the same in both versions of ACP. The error says what
/// about it Stead can't show, to follow "a form with".
///
/// It must be shown exactly or not at all: a rule that Stead left out would let the user send
/// something that the agent can't take.
pub(super) fn form(params: &Value, flavor: FormFlavor) -> Result<Form, String> {
    let mut params = params.clone();
    // It can be left out in v1.
    if let Some(schema) = params["requestedSchema"].as_object_mut() {
        schema.entry("type").or_insert_with(|| "object".into());
    }
    let request = acp::CreateElicitationRequest::deserialize(&params)
        .map_err(|err| format!("contents that make no sense ({err})"))?;
    let (session_id, call_id) = match request.scope() {
        acp::ElicitationScope::Session(scope) => (
            Some(NativeSessionId::new(scope.session_id.to_string())),
            scope.tool_call_id.as_ref().map(ToString::to_string),
        ),
        _ => (None, None),
    };
    let acp::ElicitationMode::Form(form) = request.mode else {
        return Err("a page to open".to_owned());
    };
    let schema = form.requested_schema;
    let raw = &params["requestedSchema"];
    check_keywords(
        raw,
        &["properties", "required", "additionalProperties", "$schema"],
    )?;
    // Stead adds nothing to a form, so it doesn't matter which of the two it is.
    let additional = &raw["additionalProperties"];
    if !additional.is_null() && !additional.is_boolean() {
        return Err("a rule for fields that it doesn't name".to_owned());
    }
    if schema.properties.is_empty() {
        return Err("no fields".to_owned());
    }
    let required = schema.required.unwrap_or_default();
    if let Some(name) = required
        .iter()
        .find(|name| !schema.properties.contains_key(*name))
    {
        return Err(format!("the required field \"{name}\", which it lacks"));
    }
    struct Entry {
        sort_key: Option<(u64, bool)>,
        question: Question,
        field: Field,
    }
    let mut entries: Vec<Entry> = Vec::new();
    let mut other_fields = std::collections::BTreeMap::new();
    let mut parsed = Vec::new();
    for (name, property) in schema.properties {
        let raw = &raw["properties"][&name];
        let is_required = required.contains(&name);
        let (question, kind) = question(&name, property, raw, is_required)
            .map_err(|problem| format!("{problem} in its field \"{name}\""))?;
        if flavor == FormFlavor::Agy
            && let Some(number) = agy_other_index(&name)
            && !is_required
            && question.default.is_none()
            && matches!(
                kind,
                FieldKind::Text {
                    min_length: None,
                    max_length: None,
                    format: None,
                }
            )
        {
            other_fields.insert(number, (name, question, kind));
        } else {
            parsed.push((name, question, kind));
        }
    }
    for (name, mut question, kind) in parsed {
        let mut other_name = None;
        let sort_key = if flavor == FormFlavor::Agy {
            if let Some(number) = agy_question_index(&name) {
                if !question.required
                    && matches!(kind, FieldKind::Choice { .. } | FieldKind::Choices { .. })
                    && let Some((companion, _, _)) = other_fields.remove(&number)
                {
                    question.free_text = true;
                    other_name = Some(companion);
                }
                Some((number, false))
            } else {
                agy_other_index(&name).map(|number| (number, true))
            }
        } else {
            None
        };
        entries.push(Entry {
            sort_key,
            question,
            field: Field {
                name,
                kind,
                other_name,
            },
        });
    }
    // Any `qN_other` without a matching `qN` stays as a standalone field rather than vanishing.
    for (number, (name, question, kind)) in other_fields {
        entries.push(Entry {
            sort_key: Some((number, true)),
            question,
            field: Field {
                name,
                kind,
                other_name: None,
            },
        });
    }
    if flavor == FormFlavor::Agy {
        entries.sort_by_key(|entry| (entry.sort_key.is_none(), entry.sort_key));
    }
    let mut questions = Vec::with_capacity(entries.len());
    let mut fields = Vec::with_capacity(entries.len());
    for mut entry in entries {
        if questions.is_empty() {
            introduce(&mut entry.question, &request.message);
        }
        questions.push(entry.question);
        fields.push(entry.field);
    }
    Ok(Form {
        session_id,
        call_id: call_id.map(ToolCallId::new),
        questions,
        fields,
    })
}

/// The numeric index `N` of an agy question field named `q<N>`.
fn agy_question_index(name: &str) -> Option<u64> {
    let digits = name.strip_prefix('q')?;
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| digits.parse().ok())?
}

/// The numeric index `N` of an agy companion text field named `q<N>_other`.
fn agy_other_index(name: &str) -> Option<u64> {
    agy_question_index(name.strip_suffix("_other")?)
}

/// Puts the message of a form above its first question, as nothing else has a place for it.
fn introduce(question: &mut Question, message: &str) {
    let message = message.trim();
    if message.is_empty() || message == question.text {
        return;
    }
    question.text = match &question.header {
        Some(_) => format!("{message}\n\n{}", question.text),
        None => {
            question.header = Some(std::mem::take(&mut question.text));
            message.to_owned()
        }
    };
}

/// Refuses a schema with a keyword that isn't `known`, or one that describes any schema.
fn check_keywords(schema: &Value, known: &[&str]) -> Result<(), String> {
    let any = ["type", "title", "description", "_meta"];
    let keywords = schema.as_object().into_iter().flatten();
    // An omitted keyword and `null` are the same in ACP.
    let mut unknown = keywords.filter(|(keyword, value)| {
        let keyword = keyword.as_str();
        !value.is_null() && !any.contains(&keyword) && !known.contains(&keyword)
    });
    match unknown.next() {
        Some((keyword, _)) => Err(format!("an unknown rule (\"{keyword}\")")),
        None => Ok(()),
    }
}

fn check_choices(choices: &Value) -> Result<(), String> {
    let mut choices = choices.as_array().into_iter().flatten();
    choices.try_for_each(|choice| check_keywords(choice, &["const"]))
}

/// The question that asks for a field, and what the answer has to be turned into.
fn question(
    name: &str,
    property: acp::ElicitationPropertySchema,
    raw: &Value,
    is_required: bool,
) -> Result<(Question, FieldKind), String> {
    let text_default = |text: Option<String>| text.map(|text| QuestionDefault::Text { text });
    match property {
        acp::ElicitationPropertySchema::String(field) => {
            let question = open_question(name, field.title, field.description, is_required);
            let options = match (field.enum_values, field.one_of) {
                (Some(_), Some(_)) => return Err("two lists of choices".to_owned()),
                (Some(values), None) => untitled(values),
                (None, Some(options)) => options,
                (None, None) => {
                    check_keywords(raw, &["default", "minLength", "maxLength", "format"])?;
                    let format = field.format.map(TextFormat::read).transpose()?;
                    let kind = FieldKind::Text {
                        min_length: field.min_length,
                        max_length: field.max_length,
                        format,
                    };
                    let default = text_default(field.default);
                    return Ok((
                        Question {
                            default,
                            ..question
                        },
                        kind,
                    ));
                }
            };
            check_keywords(raw, &["default", "enum", "oneOf"])?;
            check_choices(&raw["oneOf"])?;
            let default = field.default.into_iter().collect();
            let (question, values) = offer(question, options, default)?;
            Ok((question, FieldKind::Choice { values }))
        }
        acp::ElicitationPropertySchema::Number(field) => {
            check_keywords(raw, &["default", "minimum", "maximum"])?;
            let question = open_question(name, field.title, field.description, is_required);
            let default = text_default(field.default.map(|number| number.to_string()));
            let kind = FieldKind::Number {
                minimum: field.minimum,
                maximum: field.maximum,
            };
            Ok((
                Question {
                    default,
                    ..question
                },
                kind,
            ))
        }
        acp::ElicitationPropertySchema::Integer(field) => {
            check_keywords(raw, &["default", "minimum", "maximum"])?;
            let question = open_question(name, field.title, field.description, is_required);
            let default = text_default(field.default.map(|number| number.to_string()));
            let kind = FieldKind::Integer {
                minimum: field.minimum,
                maximum: field.maximum,
            };
            Ok((
                Question {
                    default,
                    ..question
                },
                kind,
            ))
        }
        acp::ElicitationPropertySchema::Boolean(field) => {
            check_keywords(raw, &["default"])?;
            let question = open_question(name, field.title, field.description, is_required);
            let selected = |yes| vec![OptionId::new(if yes { YES } else { NO })];
            let question = Question {
                options: vec![option(YES, "Yes".to_owned()), option(NO, "No".to_owned())],
                free_text: false,
                default: field.default.map(|yes| QuestionDefault::Options {
                    selected: selected(yes),
                }),
                ..question
            };
            Ok((question, FieldKind::Boolean))
        }
        acp::ElicitationPropertySchema::Array(field) => {
            check_keywords(
                raw,
                &["default", "items", "minItems", "maxItems", "uniqueItems"],
            )?;
            // No option can be selected twice.
            let unique = &raw["uniqueItems"];
            if !unique.is_null() && *unique != true {
                return Err("an unknown rule (\"uniqueItems\")".to_owned());
            }
            let items = &raw["items"];
            let options = match field.items {
                acp::MultiSelectItems::String(field) => {
                    check_keywords(items, &["enum"])?;
                    untitled(field.values)
                }
                acp::MultiSelectItems::Titled(field) => {
                    check_keywords(items, &["anyOf"])?;
                    check_choices(&items["anyOf"])?;
                    field.options
                }
                _ => return Err("an unknown kind of choice".to_owned()),
            };
            let limit = |limit: Option<u64>| limit.map(|it| u32::try_from(it).unwrap_or(u32::MAX));
            let min_selected = limit(field.min_items).filter(|min| *min > 0);
            // Selecting nothing counts as skipping a question, so one that takes an empty list
            // can't be required.
            let needs_any = is_required && min_selected.is_some();
            let question = open_question(name, field.title, field.description, needs_any);
            let default = field.default.unwrap_or_default();
            let (question, values) = offer(question, options, default)?;
            let question = Question {
                multi_select: true,
                min_selected,
                max_selected: limit(field.max_items),
                ..question
            };
            Ok((
                question,
                FieldKind::Choices {
                    values,
                    is_required,
                },
            ))
        }
        _ => Err("an unknown kind of value".to_owned()),
    }
}

/// A question that takes text.
fn open_question(
    name: &str,
    title: Option<String>,
    description: Option<String>,
    required: bool,
) -> Question {
    let label = title.filter(|title| !title.is_empty());
    let label = label.unwrap_or_else(|| name.to_owned());
    let (header, text) = match description.filter(|text| !text.is_empty()) {
        Some(description) => (Some(label), description),
        None => (None, label),
    };
    Question {
        id: QuestionId::new(name),
        header,
        text,
        options: Vec::new(),
        multi_select: false,
        free_text: true,
        required,
        default: None,
        min_selected: None,
        max_selected: None,
    }
}

fn untitled(values: Vec<String>) -> Vec<acp::EnumOption> {
    let options = values.into_iter();
    options
        .map(|value| acp::EnumOption::new(value.clone(), value))
        .collect()
}

fn option(id: impl Into<String>, label: String) -> QuestionOption {
    QuestionOption {
        id: OptionId::new(id),
        label,
        description: None,
        preview: None,
    }
}

/// Makes a question take only these options, and returns the values they stand for.
fn offer(
    question: Question,
    offered: Vec<acp::EnumOption>,
    default: Vec<String>,
) -> Result<(Question, Vec<String>), String> {
    if offered.is_empty() {
        return Err("nothing to choose from".to_owned());
    }
    let mut options = Vec::new();
    let mut values = Vec::new();
    for offered in offered {
        values.push(offered.value);
        let description = offered.description.filter(|text| !text.is_empty());
        options.push(QuestionOption {
            description,
            ..option(values.len().to_string(), offered.title)
        });
    }
    let selected: Vec<OptionId> = default
        .iter()
        .filter_map(|default| values.iter().position(|value| value == default))
        .map(|index| OptionId::new((index + 1).to_string()))
        .collect();
    let question = Question {
        options,
        free_text: false,
        default: (!selected.is_empty()).then_some(QuestionDefault::Options { selected }),
        ..question
    };
    Ok((question, values))
}

/// Turns the answers to the questions of a form into its contents, or says which one the form
/// doesn't take. A field that the user skipped is left out.
pub(super) fn contents(
    fields: &[Field],
    answers: &[QuestionAnswer],
) -> Result<Map<String, Value>, AnswerError> {
    let mut contents = Map::new();
    for field in fields {
        let mut answers = answers.iter();
        let Some(answer) = answers.find(|answer| answer.question_id.as_str() == field.name) else {
            continue;
        };
        let value = field.kind.value(answer);
        let value = value.map_err(|reason| AnswerError::Refused {
            question_id: answer.question_id.clone(),
            reason,
        })?;
        if let Some(value) = value {
            contents.insert(field.name.clone(), value);
        }
        if let Some(other_name) = &field.other_name
            && let Some(text) = answer.text.as_deref().filter(|text| !text.is_empty())
        {
            contents.insert(other_name.clone(), Value::String(text.to_owned()));
        }
    }
    Ok(contents)
}

/// The answer that submits a form.
pub(super) fn form_accepted(contents: Map<String, Value>) -> Value {
    json!({"action": "accept", "content": contents})
}

impl FieldKind {
    /// What an answer means for the field: its value, nothing if the user skipped it, or why the
    /// field doesn't take it.
    fn value(&self, answer: &QuestionAnswer) -> Result<Option<Value>, String> {
        let text = answer.text.as_deref();
        let selected = || answer.selected.iter().map(OptionId::as_str);
        let value_of = |values: &[String], id: &str| {
            let index = id.parse::<usize>().ok()?.checked_sub(1)?;
            values.get(index).cloned().map(Value::String)
        };
        Ok(match self {
            Self::Text {
                min_length,
                max_length,
                format,
            } => {
                let Some(text) = text else { return Ok(None) };
                let length = Some(text.chars().count() as u64);
                if length < min_length.map(u64::from) {
                    let min = min_length.unwrap_or_default();
                    return Err(format!("it needs at least {min} characters"));
                }
                if let Some(max) = max_length.filter(|max| length > Some(u64::from(*max))) {
                    return Err(format!("it can have at most {max} characters"));
                }
                if let Some(format) = format {
                    format.check(text)?;
                }
                Some(text.into())
            }
            Self::Number { minimum, maximum } => {
                let Some(text) = text else { return Ok(None) };
                let number = text.trim().parse::<f64>().ok();
                let number = number.filter(|number| number.is_finite());
                let number = number.ok_or_else(|| "it isn't a number".to_owned())?;
                check_range(number, *minimum, *maximum)?;
                Some(number.into())
            }
            Self::Integer { minimum, maximum } => {
                let Some(text) = text else { return Ok(None) };
                let number = text.trim().parse::<i64>().ok();
                let number = number.ok_or_else(|| "it isn't a whole number".to_owned())?;
                check_range(number, *minimum, *maximum)?;
                Some(number.into())
            }
            Self::Boolean => selected().next().map(|id| (id == YES).into()),
            Self::Choice { values } => selected().next().and_then(|id| value_of(values, id)),
            Self::Choices {
                values,
                is_required,
            } => {
                let list: Vec<Value> = selected().filter_map(|id| value_of(values, id)).collect();
                (*is_required || !list.is_empty()).then_some(Value::Array(list))
            }
        })
    }
}

fn check_range<N: PartialOrd + std::fmt::Display>(
    number: N,
    minimum: Option<N>,
    maximum: Option<N>,
) -> Result<(), String> {
    if let Some(minimum) = minimum.filter(|minimum| number < *minimum) {
        return Err(format!("it has to be at least {minimum}"));
    }
    if let Some(maximum) = maximum.filter(|maximum| number > *maximum) {
        return Err(format!("it can be at most {maximum}"));
    }
    Ok(())
}
