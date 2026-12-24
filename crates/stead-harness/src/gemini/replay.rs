//! Replaying the records of a log into the conversation that was held.
//!
//! A log holds what was said, and what became of the history that Gemini CLI sends the model. It
//! rewrites that history in many ways: it compresses it, shortens what tools returned, merges
//! messages, or leaves some out when it resumes a session. Only a rewind or a rollback says that
//! something is no longer part of the conversation. So a [`Chat`] keeps every message as it was
//! first logged, and beside it the history as Gemini CLI has it, which says what each later
//! record is about.

use std::collections::{HashMap, HashSet};
use std::iter;
use std::ops::Range;

use serde_json::{Map, Value, json};

use super::chat::{Lineage, Span, timestamp};
use super::events;
use crate::time::Timestamp;

/// What Gemini CLI writes as the model's answer to the summary of a compressed history.
const SUMMARIZED: &str = "Got it. Thanks for the additional context!";

/// What Gemini CLI writes in place of an image or another file in a message that it rewrites.
const OMITTED_FILE: &str = "[Binary content omitted from previous turn to conserve memory]";

/// Stands for an image or another file in the text of [`Said`].
const FILE: &str = "\u{fffc}";

/// How the message starts that tells the model about the environment. Gemini CLI writes it anew
/// whenever it starts.
const SESSION_CONTEXT: &str = "<session_context>";

/// Whether a logged message is part of the conversation.
#[derive(PartialEq, Eq)]
enum Place {
    /// It is part of it.
    Told,
    /// Gemini CLI wrote it in place of what was said: a summary, or a copy of other messages.
    Own,
    /// Gemini CLI took it back.
    TakenBack,
}

struct Entry {
    /// The message as it was logged. What a `$patch` makes of it is in [`Held`].
    message: Value,
    place: Place,
}

/// One message of the history that Gemini CLI goes on with.
#[derive(Clone)]
struct Held {
    id: String,
    /// The content that a `$patch` gave it, if one did.
    content: Option<Value>,
    /// The logged messages that it stands for, in order. That is itself at first, others for a
    /// copy, several for a merged one, and none for a summary.
    of: Vec<String>,
}

impl Held {
    fn new(id: &str) -> Self {
        Self {
            id: id.to_owned(),
            content: None,
            of: vec![id.to_owned()],
        }
    }
}

/// A session as its log leaves it.
#[derive(Default)]
pub(super) struct Chat {
    /// What the log says about the session, such as `sessionId` and `summary`.
    pub(super) metadata: Map<String, Value>,
    /// The ids of the messages, in order.
    order: Vec<String>,
    entries: HashMap<String, Entry>,
    /// The history as Gemini CLI has it, with the messages it logs only for the user.
    history: Vec<Held>,
    /// The ids of the tool calls that were logged.
    calls: HashSet<String>,
}

impl Chat {
    /// Everything the log says that happened, in order, and whether it was taken back.
    pub(super) fn log(&self) -> impl DoubleEndedIterator<Item = (&Value, bool)> {
        self.order
            .iter()
            .filter_map(|id| self.entries.get(id))
            .filter(|entry| entry.place != Place::Own)
            .map(|entry| (&entry.message, entry.place == Place::TakenBack))
    }

    /// The messages that are part of the conversation, in order.
    pub(super) fn messages(&self) -> impl DoubleEndedIterator<Item = &Value> {
        self.log()
            .filter(|(_, is_taken_back)| !is_taken_back)
            .map(|(message, _)| message)
    }

    pub(super) fn lineage(&self) -> Lineage {
        let mut named = HashSet::new();
        let mut named_by_removed = HashSet::new();
        let mut removed_spans = Vec::new();
        let mut removed_from = None;
        for (message, is_taken_back) in self.log() {
            let calls = message["toolCalls"].as_array().into_iter().flatten();
            let agents = calls.filter_map(|call| Some(call["agentId"].as_str()?.to_owned()));
            let at = timestamp(&message["timestamp"]);
            if is_taken_back {
                named_by_removed.extend(agents);
                if !events::is_for_user_only(message) {
                    removed_from = removed_from.or(at);
                }
                continue;
            }
            named.extend(agents);
            if at.is_some()
                && let Some(from) = removed_from.take()
            {
                removed_spans.push(Span { from, to: at });
            }
        }
        removed_spans.extend(removed_from.map(|from| Span { from, to: None }));
        named_by_removed.retain(|agent| !named.contains(agent));
        Lineage {
            started_at: self.started_at(),
            named,
            named_by_removed,
            removed_spans,
        }
    }

    pub(super) fn started_at(&self) -> Option<Timestamp> {
        self.metadata.get("startTime").and_then(timestamp)
    }

    /// When something was last added to the session.
    pub(super) fn updated_at(&self) -> Option<Timestamp> {
        let noted = self.metadata.get("lastUpdated").and_then(timestamp);
        self.messages()
            .filter_map(|message| timestamp(&message["timestamp"]))
            .max()
            .max(noted)
    }

    /// Whether both logs hold the same messages, as copies of one do. The environment message has
    /// the same id in every log.
    pub(super) fn overlaps(&self, other: &Self) -> bool {
        let mut ids = self.order.iter();
        ids.any(|id| other.entries.contains_key(id) && !self.is_session_context(id))
    }

    /// Puts what `earlier` logged of the same session before all this.
    pub(super) fn prepend(&mut self, mut earlier: Self) {
        earlier
            .order
            .retain(|id| !self.entries.contains_key(id.as_str()));
        for id in &earlier.order {
            if let Some(entry) = earlier.entries.remove(id) {
                self.entries.insert(id.clone(), entry);
            }
        }
        self.order.splice(0..0, earlier.order);
        let started = earlier.metadata.get("startTime").cloned();
        earlier.metadata.append(&mut self.metadata);
        self.metadata = earlier.metadata;
        self.metadata
            .extend(started.map(|started| ("startTime".to_owned(), started)));
    }

    /// Applies one record of the log.
    pub(super) fn apply(&mut self, record: Value) {
        let Value::Object(mut record) = record else {
            return;
        };
        if let Some(id) = record.get("$rewindTo").and_then(Value::as_str) {
            self.rewind_to(id);
        } else if let Some(patch) = record.get("$patch") {
            self.patch(patch);
        } else if record.get("id").is_some_and(Value::is_string) {
            self.upsert(Value::Object(record));
        } else if let Some(Value::Object(update)) = record.get_mut("$set") {
            self.metadata.append(update);
        } else if record.contains_key("sessionId") {
            self.metadata.append(&mut record);
        }
    }

    /// Adds a message, or replaces the one with its id, which keeps its place. One that was taken
    /// back is added again at the end.
    fn upsert(&mut self, mut message: Value) {
        let Some(id) = message["id"].as_str().map(str::to_owned) else {
            return;
        };
        match self.entries.get_mut(&id) {
            Some(entry) if entry.place == Place::Own => {
                self.hand_over_calls(&id, &message);
            }
            Some(entry) if entry.place == Place::Told => {
                let held = self.history.iter().rfind(|held| held.id == id);
                // Gemini CLI logs it again with what a `$patch` made of it.
                if held.is_some_and(|held| held.content.is_some()) {
                    message["content"] = entry.message["content"].take();
                }
                keep_results(&entry.message, &mut message);
                if held.is_none() {
                    self.history.push(Held::new(&id));
                }
                self.calls.extend(call_ids(&message));
                entry.message = message;
            }
            known => {
                if known.is_some() {
                    self.order.retain(|known| *known != id);
                }
                self.calls.extend(call_ids(&message));
                self.order.push(id.clone());
                self.history.push(Held::new(&id));
                let place = Place::Told;
                self.entries.insert(id, Entry { message, place });
            }
        }
    }

    /// Adds the calls that `message` logs for the first time, a slash command's, to the reply that
    /// it was written in place of. `id` is a copy or the answer to a summary, which isn't told.
    fn hand_over_calls(&mut self, id: &str, message: &Value) {
        let calls = message["toolCalls"].as_array().into_iter().flatten();
        let new: Vec<Value> = calls
            .filter(|call| {
                call["id"]
                    .as_str()
                    .is_some_and(|id| !self.calls.contains(id))
            })
            .cloned()
            .collect();
        let held = self.history.iter().find(|held| held.id == id);
        let original = held.and_then(|held| held.of.last());
        let is_told_reply = |id: &&String| {
            let entry = &self.entries[*id];
            entry.place == Place::Told && entry.message["type"] == "gemini"
        };
        let reply = original.or_else(|| self.order.iter().rev().find(is_told_reply));
        if let Some(reply) = reply.cloned() {
            self.add_calls(&reply, new);
        }
    }

    fn add_calls(&mut self, id: &str, calls: Vec<Value>) {
        let Some(entry) = self.entries.get_mut(id).filter(|_| !calls.is_empty()) else {
            return;
        };
        let ids = calls.iter().filter_map(|call| call["id"].as_str());
        self.calls.extend(ids.map(str::to_owned));
        match &mut entry.message["toolCalls"] {
            Value::Array(known) => known.extend(calls),
            missing => *missing = calls.into(),
        }
    }

    /// Takes back the message `id` and all after it, or everything where the log holds no such
    /// one.
    fn rewind_to(&mut self, id: &str) {
        if let Some(at) = self.history.iter().position(|held| held.id == id) {
            let gone = self.history.split_off(at);
            self.take_back(&gone, self.order.len());
            return;
        }
        let known = self.entries.get(id);
        let known = known.filter(|entry| entry.place != Place::TakenBack);
        let from = known.and_then(|_| self.position(id));
        self.history.clear();
        self.take_back_range(from.unwrap_or_default()..self.order.len());
    }

    /// Takes back what the messages `gone`, which ended the history, stand for, and all that was
    /// logged after that and before `until`.
    fn take_back(&mut self, gone: &[Held], until: usize) {
        // The first can be what was only shown to the user before the message that goes, or a
        // reply that Gemini CLI left out because it holds nothing.
        let mut said = gone
            .iter()
            .filter(|held| self.is_sent(held) && !self.said(held).is_empty());
        if let Some(from) = said.find_map(|held| self.start_of(held)) {
            self.take_back_range(from..until);
        }
    }

    fn take_back_range(&mut self, range: Range<usize>) {
        for id in self.order.get(range).unwrap_or_default() {
            if let Some(entry) = self.entries.get_mut(id)
                && entry.place == Place::Told
            {
                entry.place = Place::TakenBack;
            }
        }
    }

    /// Where what `held` stands for starts in the log. What a summary stands for stays, so that is
    /// where the summary was written.
    fn start_of(&self, held: &Held) -> Option<usize> {
        if held.of.is_empty() && self.entries[&held.id].place == Place::Own {
            return self.position(&held.id);
        }
        let said = held.of.iter().filter(|id| !self.is_session_context(id));
        said.filter_map(|id| self.position(id)).min()
    }

    fn position(&self, id: &str) -> Option<usize> {
        self.order.iter().position(|known| known == id)
    }

    fn is_session_context(&self, id: &str) -> bool {
        let entry = self.entries.get(id);
        entry.is_some_and(|entry| {
            events::text(&entry.message["content"]).starts_with(SESSION_CONTEXT)
        })
    }

    /// Whether Gemini CLI sends it to the model. The messages it logs only for the user drop out of
    /// the log whenever it writes its history again, which says nothing about them.
    fn is_sent(&self, held: &Held) -> bool {
        !events::is_for_user_only(&self.entries[&held.id].message)
    }

    fn kind(&self, held: &Held) -> &str {
        let message = &self.entries[&held.id].message;
        message["type"].as_str().unwrap_or_default()
    }

    /// What `held` says as Gemini CLI has it.
    fn said(&self, held: &Held) -> Said {
        match &held.content {
            Some(content) => Said::with(self.kind(held), content),
            None => Said::of(&self.entries[&held.id].message),
        }
    }

    /// Applies a `$patch`, with which Gemini CLI logs what it made of its history.
    fn patch(&mut self, patch: &Value) {
        let list = |name: &str| patch[name].as_array().into_iter().flatten();
        let mut contents: HashMap<&str, &Value> = HashMap::new();
        for update in iter::once(patch).chain(list("updates")) {
            if let Some(id) = update["id"].as_str() {
                self.fill_in(id, update);
                contents.extend(update.get("content").map(|content| (id, content)));
            }
        }
        let removed: HashSet<&str> = list("removeIds").filter_map(Value::as_str).collect();
        if !self.compress_in_place(&contents, &removed) {
            self.update(&contents, &removed);
            if !self.write_again(&removed) {
                self.remove(&removed);
            }
        }
        let named: Vec<&str> = list("orderIds").filter_map(Value::as_str).collect();
        if !named.is_empty() {
            self.reorder(&named);
        }
    }

    /// Adds what was never logged of the message `id`: calls, and what they returned. All else that
    /// an update says is what Gemini CLI made of it, such as a shortened result.
    fn fill_in(&mut self, id: &str, update: &Value) {
        let Some(entry) = self.entries.get_mut(id) else {
            return;
        };
        let message = &mut entry.message;
        let changed = update["toolCalls"].as_array().into_iter().flatten();
        for changed in changed {
            let mut calls = message["toolCalls"].as_array_mut().into_iter().flatten();
            if let Some(result) = changed.get("result")
                && let Some(call) = calls.find(|call| call["id"] == changed["id"])
                && call["result"].is_null()
            {
                call["result"] = result.clone();
            }
        }
        if message["type"] == "gemini" {
            let mut calls = events::calls(&json!({ "content": update["content"] }));
            calls.retain(|call| {
                call["id"]
                    .as_str()
                    .is_some_and(|id| !self.calls.contains(id))
            });
            self.add_calls(id, calls);
        }
    }

    /// Follows a Subagent's compression, if this is one. It writes the summary, its answer and the
    /// latest messages over the first messages of the history, and removes the others.
    fn compress_in_place(
        &mut self,
        contents: &HashMap<&str, &Value>,
        removed: &HashSet<&str>,
    ) -> bool {
        let updated = |held: &Held| {
            let content = contents.get(held.id.as_str())?;
            Some(Said::with(self.kind(held), content))
        };
        let mut kept = self
            .history
            .iter()
            .filter(|held| self.is_sent(held) && !removed.contains(held.id.as_str()));
        let (Some(summary), Some(answer)) = (kept.next(), kept.next()) else {
            return false;
        };
        let is_compressed = if self.said(answer).is_summary_answer() {
            // It was compressed before, and only the summary changes.
            summary.of.is_empty() && updated(summary).is_some_and(|said| said != self.said(summary))
        } else {
            updated(answer).is_some_and(|said| said.is_summary_answer())
        };
        if !is_compressed {
            return false;
        }
        let answer = answer.id.clone();
        let mut originals =
            Originals::new(self, self.history.iter().filter(|held| self.is_sent(held)));
        let mut next = self.history.clone();
        next.retain(|held| !removed.contains(held.id.as_str()));
        let mut is_copy = true;
        for held in next.iter_mut().rev() {
            if let Some(content) = contents.get(held.id.as_str()) {
                held.content = Some((*content).clone());
            }
            is_copy &= held.id != answer;
            let copy = is_copy.then(|| originals.take(&self.said(held))).flatten();
            held.of = copy.map(|(of, _)| of).unwrap_or_default();
        }
        self.history = next;
        true
    }

    /// Gives the messages of the history the contents that a `$patch` has for them.
    ///
    /// Gemini CLI merges messages of one side that follow each other into the first of them, and
    /// removes the others. The first can be the environment message, which it writes anew later
    /// without what it merged.
    fn update(&mut self, contents: &HashMap<&str, &Value>, removed: &HashSet<&str>) {
        let mut merged: HashSet<String> = HashSet::new();
        for at in 0..self.history.len() {
            let held = &self.history[at];
            let Some(content) = contents.get(held.id.as_str()) else {
                continue;
            };
            let kind = self.kind(held);
            let said = Said::with(kind, content);
            let followers: Vec<(&Held, Said)> = self.history[at + 1..]
                .iter()
                .filter(|it| self.is_sent(it))
                .take_while(|it| removed.contains(it.id.as_str()))
                .map(|it| (it, self.said(it)))
                .filter(|(_, said)| !said.is_empty())
                .take_while(|(_, said)| said.kind == kind)
                .collect();
            let mut rest = said.clone();
            let mut of = held.of.clone();
            if !followers.is_empty() && followers.iter().rev().all(|(_, it)| rest.cut_end(it)) {
                for (follower, _) in followers {
                    of.extend_from_slice(&follower.of);
                    merged.insert(follower.id.clone());
                }
            } else if let [_, .., last] = &of[..]
                && !said.clone().cut_end(&Said::of(&self.entries[last].message))
            {
                of.truncate(1);
            }
            let held = &mut self.history[at];
            held.of = of;
            held.content = Some((*content).clone());
        }
        self.history.retain(|held| !merged.contains(&held.id));
    }

    /// Follows Gemini CLI writing its history again under new ids, if it did, in place of the
    /// messages `removed`.
    ///
    /// - A compression writes a summary, its answer and copies of the latest messages. What it
    ///   summarized stays part of the conversation.
    /// - Gemini CLI also writes copies of the whole history, to shorten what tools returned.
    /// - Loading a checkpoint writes the history that it holds. What was said since is taken back,
    ///   and so is everything if the checkpoint is of another conversation.
    fn write_again(&mut self, removed: &HashSet<&str>) -> bool {
        let is_removed = |held: &Held| removed.contains(held.id.as_str());
        let last = self
            .history
            .iter()
            .rposition(|held| self.is_sent(held) && is_removed(held));
        let (old, new) = self.history.split_at(last.map_or(0, |last| last + 1));
        let old: Vec<&Held> = old.iter().filter(|held| self.is_sent(held)).collect();
        let new: Vec<&Held> = new.iter().filter(|held| self.is_sent(held)).collect();
        if old.is_empty() || new.is_empty() {
            return false;
        }
        let copies: Vec<Said> = new.iter().map(|held| self.said(held)).collect();
        let mut originals = Originals::new(self, old.iter().copied());
        // A copy of a history that was compressed before has an answer too. It isn't a compression
        // when its summary is the old one and something follows.
        let is_old = |summary: usize| {
            copies[summary + 2..].iter().any(|said| !said.is_empty())
                && originals.find(&copies[summary]).is_some()
        };
        let answer = (1..new.len()).find(|&at| {
            copies[at].is_summary_answer() && new[at].of == [new[at].id.as_str()] && !is_old(at - 1)
        });
        // What Gemini CLI removes on its own is what it leaves out when it resumes a session.
        let is_replaced = |said: &Said| !said.is_empty() && !said.is_left_out_on_resume();
        let is_all_gone =
            old.iter().all(|held| is_removed(held)) && originals.said.iter().any(is_replaced);
        if answer.is_none() && !is_all_gone {
            return false;
        }
        if answer.is_none()
            && let Some(copy) = copies.iter().rfind(|said| !said.is_empty())
            && originals.find(copy).is_none()
        {
            // A checkpoint can be older than a compression, which removed what it holds.
            let ids: HashSet<&str> = new.iter().map(|held| held.id.as_str()).collect();
            let is_told =
                |id: &&String| self.entries[*id].place == Place::Told && !ids.contains(id.as_str());
            let told = self.order.iter().filter(is_told);
            let told: Vec<Held> = told.map(|id| Held::new(id)).collect();
            let told = Originals::new(self, told.iter());
            if told.find(copy).is_some() {
                originals = told;
            }
        }

        let until = new.iter().filter_map(|held| self.position(&held.id)).min();
        let until = until.unwrap_or(self.order.len());
        // The copies end the history, so their originals are looked up from its end.
        let mut gone = Vec::new();
        let mut is_kept = false;
        let mut written: HashMap<String, Vec<String>> = HashMap::new();
        for (at, held) in new.iter().enumerate().rev() {
            let of = match answer {
                // The summary and its answer.
                Some(answer) if at == answer || at + 1 == answer => Vec::new(),
                Some(answer) if at < answer => continue,
                _ => match originals.take(&copies[at]) {
                    Some((of, after)) => {
                        if !is_kept {
                            gone = after;
                        }
                        is_kept = true;
                        of
                    }
                    // Nothing in this log says it, so the checkpoint is of something else.
                    None if answer.is_none() && !is_kept && !copies[at].is_empty() => continue,
                    None => Vec::new(),
                },
            };
            written.insert(held.id.clone(), of);
        }
        if answer.is_some() {
            gone.clear();
        } else if !is_kept {
            gone = originals.held;
        }

        self.take_back(&gone, until);
        self.history
            .retain(|held| !removed.contains(held.id.as_str()));
        for held in &mut self.history {
            if let Some(of) = written.remove(&held.id)
                && let Some(entry) = self.entries.get_mut(&held.id)
            {
                held.of = of;
                entry.place = Place::Own;
            }
        }
        true
    }

    /// Removes the messages `ids` from the history. Gemini CLI takes messages back from the end of
    /// it only. What it removes before others that stay is what it doesn't send again, such as the
    /// context of an earlier start or a prompt that looks like a command.
    fn remove(&mut self, ids: &HashSet<&str>) {
        let is_removed = |held: &Held| ids.contains(held.id.as_str());
        let kept = self
            .history
            .iter()
            .rposition(|held| self.is_sent(held) && !is_removed(held));
        let end = &self.history[kept.map_or(0, |kept| kept + 1)..];
        let gone: Vec<Held> = end.iter().filter(|it| is_removed(it)).cloned().collect();
        self.take_back(&gone, self.order.len());
        self.history.retain(|held| !is_removed(held));
    }

    /// Moves the messages `ids` to the end, in this order. What Gemini CLI doesn't know keeps
    /// its place among the others.
    fn reorder(&mut self, ids: &[&str]) {
        let is_named: HashSet<&str> = ids.iter().copied().collect();
        let mut named: HashMap<String, Held> = HashMap::new();
        let mut history = Vec::new();
        for held in std::mem::take(&mut self.history) {
            if is_named.contains(held.id.as_str()) {
                named.insert(held.id.clone(), held);
            } else {
                history.push(held);
            }
        }
        history.extend(ids.iter().filter_map(|id| named.remove(*id)));
        self.history = history;

        let is_itself = |held: &&Held| held.of.first() == Some(&held.id);
        let known = self.history.iter().filter(is_itself);
        let ordered: Vec<&String> = known.map(|held| &held.id).collect();
        let known: HashSet<&String> = ordered.iter().copied().collect();
        let places: Vec<usize> = (0..self.order.len())
            .filter(|&at| known.contains(&self.order[at]))
            .collect();
        for (at, id) in places.into_iter().zip(ordered) {
            self.order[at].clone_from(id);
        }
    }
}

/// Keeps what the calls of `logged` returned where `message`, which replaces it, has the same calls
/// with another result.
fn keep_results(logged: &Value, message: &mut Value) {
    let logged = logged["toolCalls"].as_array().into_iter().flatten();
    for logged in logged.filter(|call| !call["result"].is_null()) {
        let mut calls = message["toolCalls"].as_array_mut().into_iter().flatten();
        let is_same =
            |call: &&mut Value| call["id"] == logged["id"] && call["status"] == logged["status"];
        if let Some(call) = calls.find(is_same) {
            call["result"] = logged["result"].clone();
        }
    }
}

fn call_ids(message: &Value) -> Vec<String> {
    let calls = events::calls(message);
    let ids = calls.iter().filter_map(|call| call["id"].as_str());
    ids.map(str::to_owned).collect()
}

/// What a message is compared by to find what Gemini CLI rebuilt it from.
#[derive(Clone, PartialEq)]
struct Said {
    kind: String,
    /// The text without what Gemini CLI changes when it logs or copies it.
    text: String,
    /// The ids of the tool calls it makes or answers.
    calls: Vec<Value>,
}

impl Said {
    fn of(message: &Value) -> Self {
        let kind = message["type"].as_str().unwrap_or_default();
        // The model never saw the calls of slash commands.
        let is_sent = |call: &Value| !events::is_by_slash_command(call);
        let calls = events::calls(message).into_iter().filter(is_sent);
        Self::new(kind, &message["content"], calls)
    }

    /// What a message with the content that Gemini CLI has for it says.
    fn with(kind: &str, content: &Value) -> Self {
        let calls = events::calls(&json!({ "content": content }));
        Self::new(kind, content, calls)
    }

    fn new(kind: &str, content: &Value, calls: impl IntoIterator<Item = Value>) -> Self {
        let responses = events::responses(content);
        let calls = calls.into_iter().chain(responses);
        Self {
            kind: kind.to_owned(),
            text: bare_text(kind, content),
            calls: calls.map(|mut call| call["id"].take()).collect(),
        }
    }

    /// Whether it holds nothing but thoughts, or nothing at all.
    fn is_empty(&self) -> bool {
        self.text.is_empty() && self.calls.is_empty()
    }

    /// Whether Gemini CLI leaves it out of the history that it compresses: a notice or error
    /// it showed, or a reply of nothing but thoughts.
    fn is_left_out(&self) -> bool {
        !matches!(self.kind.as_str(), "user" | "gemini") || self.is_empty()
    }

    /// Whether it is a user message that Gemini CLI leaves out of its history when it resumes the
    /// session: context that it adds itself, or a prompt that it takes for a command.
    fn is_left_out_on_resume(&self) -> bool {
        let starts = ["/", "?", SESSION_CONTEXT, "<hook_context>"];
        self.kind == "user" && starts.iter().any(|start| self.text.starts_with(start))
    }

    fn is_summary_answer(&self) -> bool {
        self.kind == "gemini"
            && self.calls.is_empty()
            && self.text == bare_text("gemini", &json!(SUMMARIZED))
    }

    /// Cuts `end` off its end, if it ends so.
    fn cut_end(&mut self, end: &Self) -> bool {
        let is_end = self.text.ends_with(&end.text) && self.calls.ends_with(&end.calls);
        if is_end {
            self.text.truncate(self.text.len() - end.text.len());
            self.calls.truncate(self.calls.len() - end.calls.len());
        }
        is_end
    }
}

/// The text of a content without what differs between a message, its copy and what was logged of it.
/// Gemini CLI logs a reply without the space around it, invisible characters and comments, and
/// rewrites files and empty replies.
fn bare_text(kind: &str, content: &Value) -> String {
    let mut bare = String::new();
    for part in events::parts(content) {
        if part["thought"] == true {
            continue;
        }
        if let Some(text) = part["text"].as_str() {
            let text = text
                .replace(OMITTED_FILE, FILE)
                .replace(events::INTERRUPTED, "");
            let is_invisible =
                |c: char| c.is_whitespace() || matches!(c, '\u{200b}'..='\u{200f}' | '\u{feff}');
            bare.extend(text.chars().filter(|&c| !is_invisible(c)));
        } else if part.get("inlineData").is_some() || part.get("fileData").is_some() {
            bare.push_str(FILE);
        }
    }
    while kind == "gemini"
        && let Some(start) = bare.find("<!--")
        && let Some(length) = bare[start..].find("-->")
    {
        bare.replace_range(start..start + length + "-->".len(), "");
    }
    bare
}

/// The messages that a copy can be of, in order.
struct Originals {
    held: Vec<Held>,
    said: Vec<Said>,
}

impl Originals {
    fn new<'a>(chat: &Chat, held: impl Iterator<Item = &'a Held>) -> Self {
        let held: Vec<Held> = held.cloned().collect();
        let said = held.iter().map(|held| chat.said(held)).collect();
        Self { held, said }
    }

    /// Finds the last messages that `copy` was rebuilt from, and takes them and all after them out.
    /// Returns what they stand for, and those that followed them.
    fn take(&mut self, copy: &Said) -> Option<(Vec<String>, Vec<Held>)> {
        let found = self.find(copy)?;
        let after = self.held.split_off(found.end);
        let held = self.held.split_off(found.start);
        self.said.truncate(found.start);
        Some((held.into_iter().flat_map(|held| held.of).collect(), after))
    }

    /// Where the last messages are that `copy` was rebuilt from.
    ///
    /// Gemini CLI merges consecutive messages of one side into one copy, such as the editor
    /// context it adds and the prompt after it. Tool calls and their results are told apart by the
    /// calls' ids alone, because compression can shorten a result.
    fn find(&self, copy: &Said) -> Option<Range<usize>> {
        if copy.is_empty() {
            return None;
        }
        (0..self.said.len()).rev().find_map(|last| {
            if self.said[last].kind != copy.kind || self.said[last].is_empty() {
                return None;
            }
            let mut rest = copy.clone();
            for (at, original) in self.said[..=last].iter().enumerate().rev() {
                if original.is_left_out() {
                    continue;
                }
                // A file that a tool returned is logged apart from its result.
                if !original.calls.is_empty() {
                    rest.text.clone_from(&original.text);
                }
                if original.kind != copy.kind || !rest.cut_end(original) {
                    return None;
                }
                if rest.is_empty() {
                    return Some(at..last + 1);
                }
            }
            None
        })
    }
}
