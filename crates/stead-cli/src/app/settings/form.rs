//! The form that a setting is edited in. It is made from the setting's schema, and gives back
//! values that go by it.
//!
//! What the user edits is a list of [`Cell`]s, one of which has the cursor. A form for one value
//! that is one of a few shows all of them, and moving chooses. Among other fields, such a value is
//! on one line, and Left and Right change it.

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::{Map, Value as Json, json};

use super::schema::{self, choices, is_secret, is_type};
use super::{Base, Purpose};
use crate::app::pages::schema_form::{FormValues, SchemaForm};
use crate::composer::Composer;
use crate::text::one_line;

/// With more choices than this, the user types one instead of looking through them.
const MOST_CHOICES: usize = 20;

/// How many of the choices that match what is typed a field names.
const SUGGESTIONS: usize = 6;

/// An open form.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Form {
    /// Which form it is, for the answer to what it saves.
    pub(super) id: u64,
    pub(crate) title: String,
    /// What it says over its fields.
    pub(crate) help: String,
    /// Its fields. A question has none.
    pub(crate) fields: Vec<Field>,
    /// The cell with the cursor.
    at: usize,
    /// What came of saving it, if that didn't work.
    pub(crate) message: Option<String>,
    /// What saving it does.
    pub(super) purpose: Purpose,
    /// The version of the file that it changes. There is none until the file has been read again.
    pub(super) base: Option<Base>,
    /// Whether it was opened from the settings over the conversation, which it goes back to.
    pub(super) is_over_conversation: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Field {
    /// The setting's name in its table, or nothing if the form is about one value.
    pub(crate) name: String,
    pub(crate) description: String,
    schema: Json,
    is_optional: bool,
    pub(crate) input: Input,
    /// What is wrong with what is in it.
    pub(crate) error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Input {
    /// A text, a number, or anything else as JSON.
    Text(Composer),
    /// A credential, and where it is kept: one of `places`.
    Secret {
        text: Composer,
        places: &'static [Place],
        at: usize,
        /// The variable that it is in now, if it is in one.
        variable: Option<String>,
    },
    /// One of these.
    Choice {
        choices: Vec<Choice>,
        /// The one that is chosen.
        at: usize,
        /// The one that the setting has now, if it is among them.
        now: Option<usize>,
    },
    /// Any number of texts. The last one is empty, for another.
    List(Vec<Composer>),
    /// Any number of names, each with a value. The last one is empty, for another.
    Pairs(Vec<[Composer; 2]>),
}

/// Where a credential is kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Place {
    /// In Steady's secret store.
    Store,
    /// In a variable of Steady's own environment, whose name is what the field has.
    Variable,
    /// In the file itself.
    File,
}

impl Place {
    const ALL: [Self; 3] = [Self::Store, Self::Variable, Self::File];

    pub(crate) fn title(self) -> &'static str {
        match self {
            Self::Store => "in Steady's secret store",
            Self::Variable => "in this variable of Steady's own environment",
            Self::File => "in steady.toml, for anyone to read",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Choice {
    pub(crate) label: String,
    pub(crate) description: String,
    /// The value. Without one, the setting stays unset.
    value: Option<Json>,
}

/// Something in a form that can have the cursor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cell {
    /// The text of this field.
    Text(usize),
    /// The choice of this field, which Left and Right change.
    Cycle(usize),
    /// This choice of this field.
    Choice(usize, usize),
    /// This line of this field.
    Line(usize, usize),
    /// The name or the value of this pair of this field.
    Pair(usize, usize, usize),
}

impl Cell {
    /// The field that it is of.
    pub(crate) fn field(self) -> usize {
        match self {
            Self::Text(field)
            | Self::Cycle(field)
            | Self::Choice(field, _)
            | Self::Line(field, _)
            | Self::Pair(field, ..) => field,
        }
    }
}

/// What a field came to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Answer {
    Value(Json),
    /// This goes to the secret store, and a reference to it in the file.
    Secret(String),
}

fn text(content: &str) -> Composer {
    let mut composer = Composer::default();
    composer.insert(content);
    composer
}

/// How a value shows in a field.
fn written(value: &Json) -> String {
    match value {
        Json::String(text) => text.clone(),
        value => value.to_string(),
    }
}

impl Field {
    /// The field for a value of `schema`, which is `value` now.
    pub(super) fn new(name: &str, schema: &Json, value: Option<&Json>, is_optional: bool) -> Self {
        let input = input(schema, value, is_optional);
        let mut description = schema::description(schema);
        if let (Input::List(_), Some(choices)) = (&input, choices(&schema["items"])) {
            let choices = choices.iter().map(|(value, _)| written(value));
            let choices: Vec<String> = choices.collect();
            description.push_str(&format!(" Any of {}.", choices.join(", ")));
        }
        Self {
            name: name.to_owned(),
            description,
            schema: schema.clone(),
            is_optional,
            input,
            error: None,
        }
    }

    /// The field for a credential. Where the schema says that the value is one, it can't be kept in
    /// the file.
    pub(super) fn secret(schema: &Json, value: Option<&Json>, is_sensitive: bool) -> Self {
        let variable = value.and_then(|it| it["env"].as_str());
        let literal = value.and_then(Json::as_str);
        // Where the value is a secret, a new one that is typed at once mustn't show.
        let (places, at, content): (&[Place], _, _) = match (is_sensitive, variable, literal) {
            (true, ..) => (&[Place::Store, Place::Variable], 0, ""),
            (false, Some(name), _) => (&Place::ALL, 1, name),
            (false, None, Some(it)) => (&Place::ALL, 2, it),
            (false, None, None) => (&Place::ALL, 0, ""),
        };
        Self {
            name: String::new(),
            description: String::new(),
            schema: schema.clone(),
            is_optional: false,
            input: Input::Secret {
                text: text(content),
                places,
                at,
                variable: variable.map(str::to_owned),
            },
            error: None,
        }
    }

    /// A field for a name of the user's own.
    pub(super) fn name(name: &str, description: &str, value: &str) -> Self {
        let schema = json!({ "type": "string", "description": description });
        let mut field = Self::new(name, &schema, None, false);
        field.input = Input::Text(text(value));
        field
    }

    /// Whether what is typed in it doesn't show.
    pub(crate) fn is_masked(&self) -> bool {
        matches!(&self.input, Input::Secret { places, at, .. } if places[*at] == Place::Store)
    }

    /// The choices that go on from what is typed, where there are too many to list.
    pub(crate) fn suggestions(&self) -> Option<String> {
        let Input::Text(typed) = &self.input else {
            return None;
        };
        let typed = typed.text().trim().to_lowercase();
        let choices = choices(&self.schema)?;
        let mut found = choices
            .iter()
            .map(|(value, _)| written(value))
            .filter(|it| it.contains(&typed));
        let names: Vec<String> = found.by_ref().take(SUGGESTIONS).collect();
        Some(match (names.is_empty(), found.next()) {
            (true, _) => "Nothing is called that.".to_owned(),
            (false, None) => names.join(", "),
            (false, Some(_)) => format!("{}, …", names.join(", ")),
        })
    }

    /// What it comes to, or what is wrong. Nothing at all means unset.
    fn answer(&self, is_alone: bool) -> Result<Option<Answer>, String> {
        let missing = || match self.is_optional {
            true => Ok(None),
            false => Err("is needed".to_owned()),
        };
        let value = match &self.input {
            Input::Secret {
                text, places, at, ..
            } => {
                let content = text.text();
                if content.trim().is_empty() {
                    return missing();
                }
                return Ok(Some(match places[*at] {
                    Place::Store => Answer::Secret(content.to_owned()),
                    Place::Variable if !is_variable(content.trim()) => {
                        return Err("isn't the name of a variable".to_owned());
                    }
                    Place::Variable => Answer::Value(json!({ "env": content.trim() })),
                    Place::File => Answer::Value(content.into()),
                }));
            }
            Input::Choice { choices, at, .. } => match &choices[*at].value {
                Some(value) => value.clone(),
                None => return missing(),
            },
            Input::Text(typed) => {
                let typed = typed.text();
                // An empty text can be what a setting is set to, but among other fields it says
                // that there is nothing to set.
                let may_be_empty = is_alone && is_type(&self.schema, "string");
                if typed.trim().is_empty() && !may_be_empty {
                    return missing();
                }
                parse(&self.schema, typed)?
            }
            Input::List(lines) => {
                let lines = lines.iter().map(|line| line.text().trim());
                let lines = lines.filter(|line| !line.is_empty());
                let items: Vec<Json> = lines
                    .map(|line| {
                        parse(&self.schema["items"], line).map_err(|it| format!("{line} {it}"))
                    })
                    .collect::<Result<_, _>>()?;
                if items.is_empty() && !is_alone {
                    return missing();
                }
                Json::Array(items)
            }
            Input::Pairs(pairs) => {
                let entry = schema::table(&self.schema).and_then(schema::entry);
                let mut table = Map::new();
                for [name, value] in pairs {
                    let (name, value) = (name.text().trim(), value.text().trim());
                    match (name, value) {
                        ("", "") => continue,
                        ("", value) => return Err(format!("{value} has no name")),
                        (name, "") => return Err(format!("{name} has no value")),
                        _ => {}
                    }
                    let value = match value {
                        "true" | "false" if entry.is_some_and(takes_boolean) => {
                            (value == "true").into()
                        }
                        value => value.into(),
                    };
                    if table.insert(name.to_owned(), value).is_some() {
                        return Err(format!("{name} is there twice"));
                    }
                }
                if table.is_empty() && !is_alone {
                    return missing();
                }
                Json::Object(table)
            }
        };
        schema::check(&self.schema, &value)?;
        Ok(Some(Answer::Value(value)))
    }
}

/// Whether an environment variable can be called `name`.
fn is_variable(name: &str) -> bool {
    let is_part = |it: char| it.is_ascii_alphanumeric() || it == '_';
    name.chars().all(is_part) && !name.starts_with(|it: char| it.is_ascii_digit())
}

/// Whether a value of `schema` can be on or off, besides what else it can be.
fn takes_boolean(schema: &Json) -> bool {
    let branches = schema["anyOf"].as_array();
    let mut branches = branches.into_iter().flatten().chain([schema]);
    branches.any(|it| it["type"] == "boolean")
}

/// `typed` as a value of `schema`.
fn parse(schema: &Json, typed: &str) -> Result<Json, String> {
    if let Some(choices) = choices(schema) {
        let mut choices = choices.into_iter().map(|(value, _)| value);
        let chosen = choices.find(|value| written(value) == typed.trim());
        return chosen.ok_or_else(|| "isn't one of the choices".to_owned());
    }
    if is_type(schema, "string") {
        return Ok(typed.into());
    }
    // One value is a form of its own.
    let mut schema = schema.clone();
    if let Some(schema) = schema.as_object_mut() {
        schema.remove("default");
    }
    let values: FormValues = [("$".to_owned(), typed.to_owned())].into();
    SchemaForm::from_schema(&schema)
        .build_payload(&values)
        .map_err(|errors| errors.into_values().collect::<Vec<_>>().join(", "))
}

fn input(schema: &Json, value: Option<&Json>, is_optional: bool) -> Input {
    let unset = Choice {
        label: "not set".to_owned(),
        description: String::new(),
        value: None,
    };
    let unset = is_optional.then_some(unset).into_iter();
    let choice = |choices: Vec<Choice>| {
        let is_now = |it: &Choice| it.value.as_ref() == value;
        let now = choices.iter().position(is_now);
        let at = now.unwrap_or(0);
        Input::Choice { choices, at, now }
    };
    if is_type(schema, "boolean") {
        let is_on = |label: &str, value: bool| Choice {
            label: label.to_owned(),
            description: String::new(),
            value: Some(value.into()),
        };
        return choice(
            unset
                .chain([is_on("on", true), is_on("off", false)])
                .collect(),
        );
    }
    if let Some(choices) = choices(schema).filter(|it| it.len() <= MOST_CHOICES) {
        let choices = choices.into_iter().map(|(value, description)| Choice {
            label: written(&value),
            description,
            value: Some(value),
        });
        return choice(unset.chain(choices).collect());
    }
    let items = &schema["items"];
    if is_type(schema, "array") && is_type(items, "string") {
        let lines = value.and_then(Json::as_array).into_iter().flatten();
        let lines = lines.map(|line| text(&written(line)));
        return Input::List(lines.chain([Composer::default()]).collect());
    }
    if schema::table(schema).and_then(schema::entry).is_some() {
        let pairs = value.and_then(Json::as_object).into_iter().flatten();
        let pairs = pairs.map(|(name, value)| [text(name), text(&written(value))]);
        return Input::Pairs(pairs.chain([Default::default()]).collect());
    }
    Input::Text(text(&value.map(written).unwrap_or_default()))
}

/// The fields for what `table` has, which is `value` now. A credential in it gets a form of its own
/// later, since that goes to the secret store.
pub(super) fn fields_of(table: &Json, value: Option<&Json>) -> Vec<Field> {
    let required = table["required"].as_array();
    let required: Vec<&str> = required
        .into_iter()
        .flatten()
        .filter_map(Json::as_str)
        .collect();
    let holds_secrets = |it: &Json| {
        let entry = schema::table(it).and_then(schema::entry);
        is_secret(it) || entry.is_some_and(is_secret)
    };
    schema::properties(table)
        .filter(|(_, schema)| !holds_secrets(schema))
        .map(|(name, schema)| {
            let value = value.and_then(|it| it.get(name));
            Field::new(name, schema, value, !required.contains(&name.as_str()))
        })
        .collect()
}

impl Form {
    pub(super) fn new(title: String, fields: Vec<Field>, purpose: Purpose, base: Base) -> Self {
        let mut form = Self {
            id: 0,
            title,
            help: String::new(),
            fields,
            at: 0,
            message: None,
            purpose,
            base: Some(base),
            is_over_conversation: false,
        };
        // The value there is now is where the user starts.
        if let [
            Field {
                input: Input::Choice { at, .. },
                ..
            },
        ] = &form.fields[..]
        {
            form.at = *at;
        }
        form
    }

    /// Whether its one field is a choice, all of which shows.
    pub(crate) fn is_choice(&self) -> bool {
        matches!(
            &self.fields[..],
            [Field {
                input: Input::Choice { .. },
                ..
            }]
        )
    }

    /// Everything that can have the cursor, from the top.
    pub(crate) fn cells(&self) -> Vec<Cell> {
        let mut cells = Vec::new();
        for (field, it) in self.fields.iter().enumerate() {
            match &it.input {
                Input::Text(_) => cells.push(Cell::Text(field)),
                Input::Secret { .. } => cells.extend([Cell::Text(field), Cell::Cycle(field)]),
                Input::Choice { choices, .. } if self.is_choice() => {
                    cells.extend((0..choices.len()).map(|at| Cell::Choice(field, at)));
                }
                Input::Choice { .. } => cells.push(Cell::Cycle(field)),
                Input::List(lines) => {
                    cells.extend((0..lines.len()).map(|line| Cell::Line(field, line)));
                }
                Input::Pairs(pairs) => cells.extend(
                    (0..pairs.len())
                        .flat_map(|pair| [Cell::Pair(field, pair, 0), Cell::Pair(field, pair, 1)]),
                ),
            }
        }
        cells
    }

    /// The cell with the cursor. A question has none.
    pub(crate) fn focused(&self) -> Option<Cell> {
        self.cells().get(self.at).copied()
    }

    /// Puts the cursor in `cell`. Returns whether it was there already.
    pub(super) fn focus(&mut self, cell: Cell) -> bool {
        let at = self.cells().iter().position(|it| *it == cell);
        let was_there = at == Some(self.at);
        self.go_to(at.unwrap_or(self.at));
        was_there
    }

    pub(in crate::app) fn move_by(&mut self, by: isize) {
        let last = self.cells().len().saturating_sub(1);
        self.go_to(self.at.saturating_add_signed(by).min(last));
    }

    fn go_to(&mut self, at: usize) {
        self.at = at;
        if let Some(Cell::Choice(field, choice)) = self.focused()
            && let Input::Choice { at, .. } = &mut self.fields[field].input
        {
            *at = choice;
        }
    }

    /// The text that is edited in `cell`, if it has one.
    pub(crate) fn text_of(&self, cell: Cell) -> Option<&Composer> {
        let input = |field: usize| &self.fields[field].input;
        match cell {
            Cell::Text(field) => match input(field) {
                Input::Text(text) | Input::Secret { text, .. } => Some(text),
                _ => None,
            },
            Cell::Line(field, line) => match input(field) {
                Input::List(lines) => lines.get(line),
                _ => None,
            },
            Cell::Pair(field, pair, side) => match input(field) {
                Input::Pairs(pairs) => pairs.get(pair).map(|pair| &pair[side]),
                _ => None,
            },
            Cell::Cycle(_) | Cell::Choice(..) => None,
        }
    }

    fn write(&mut self, write: impl FnOnce(&mut Composer)) {
        let Some(cell) = self.focused() else {
            return;
        };
        let field = cell.field();
        self.fields[field].error = None;
        match (cell, &mut self.fields[field].input) {
            (Cell::Text(_), Input::Text(text) | Input::Secret { text, .. }) => write(text),
            (Cell::Line(_, line), Input::List(lines)) => {
                write(&mut lines[line]);
                if lines.last().is_none_or(|last| !last.text().is_empty()) {
                    lines.push(Composer::default());
                }
            }
            (Cell::Pair(_, pair, side), Input::Pairs(pairs)) => {
                write(&mut pairs[pair][side]);
                let is_used = |pair: &[Composer; 2]| pair.iter().any(|it| !it.text().is_empty());
                if pairs.last().is_none_or(is_used) {
                    pairs.push(Default::default());
                }
            }
            _ => {}
        }
    }

    /// Writes `typed` at the cursor.
    pub(super) fn insert(&mut self, typed: &str) {
        self.write(|text| text.insert(typed));
    }

    /// Changes the choice at the cursor by one, around the ends.
    fn cycle(&mut self, by: isize) {
        let Some(Cell::Cycle(field)) = self.focused() else {
            return;
        };
        let step = |at: usize, count: usize| {
            let to = at.checked_add_signed(by).unwrap_or(count - 1);
            if to < count { to } else { 0 }
        };
        match &mut self.fields[field].input {
            Input::Choice { choices, at, .. } => *at = step(*at, choices.len()),
            Input::Secret {
                text,
                places,
                at,
                variable,
            } => {
                *at = step(*at, places.len());
                // What was typed for one place is nothing for another. A secret would show there.
                text.take();
                if places[*at] == Place::Variable {
                    text.insert(variable.as_deref().unwrap_or_default());
                }
            }
            _ => {}
        }
    }

    /// Takes a key that isn't bound.
    pub(in crate::app) fn key(&mut self, key: KeyEvent) {
        let on_text = self.focused().is_some_and(|it| self.text_of(it).is_some());
        match (key.code, key.modifiers) {
            (KeyCode::Tab, _) => self.move_by(1),
            (KeyCode::BackTab, _) => self.move_by(-1),
            (KeyCode::Left, _) if !on_text => self.cycle(-1),
            (KeyCode::Right | KeyCode::Char(' '), _) if !on_text => self.cycle(1),
            (KeyCode::Char('j'), KeyModifiers::NONE) if !on_text => self.move_by(1),
            (KeyCode::Char('k'), KeyModifiers::NONE) if !on_text => self.move_by(-1),
            (KeyCode::Char('u'), KeyModifiers::CONTROL) => self.write(|text| {
                text.take();
            }),
            (KeyCode::Char(typed), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                self.insert(typed.encode_utf8(&mut [0; 4]));
            }
            (KeyCode::Backspace, _) => self.write(Composer::backspace),
            (KeyCode::Delete, _) => self.write(Composer::delete),
            (KeyCode::Left, _) => self.write(Composer::left),
            (KeyCode::Right, _) => self.write(Composer::right),
            (KeyCode::Home, _) => self.write(Composer::home),
            (KeyCode::End, _) => self.write(Composer::end),
            _ => {}
        }
    }

    pub(in crate::app) fn paste(&mut self, pasted: &str) {
        self.insert(one_line(pasted).trim());
    }

    /// What each field came to, unless something is wrong, which the fields say then.
    pub(super) fn answers(&mut self) -> Option<Vec<Option<Answer>>> {
        self.message = None;
        let is_alone = matches!(&self.fields[..], [field] if field.name.is_empty());
        let mut answers = Vec::new();
        for field in &mut self.fields {
            match field.answer(is_alone) {
                Ok(answer) => {
                    field.error = None;
                    answers.push(answer);
                }
                Err(error) => field.error = Some(error),
            }
        }
        if let Some(at) = self.fields.iter().position(|it| it.error.is_some()) {
            let of_field = |cell: &Cell| cell.field() == at;
            // The first thing to mend.
            let cell = self.cells().iter().position(of_field);
            self.go_to(cell.unwrap_or(self.at));
            return None;
        }
        Some(answers)
    }
}
