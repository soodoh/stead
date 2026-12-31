//! Decides which notifications to show and to take away, for every sink. It is pure: what happened,
//! the settings, the Views and the [`Audience`] go in, and [`Action`]s come out.
//!
//! - An [`Event`] whose kind is switched off, or that is about something the user is looking at, is
//!   as if it never happened. Needs you is shown also to a user who is looking.
//! - Each recipient has one live notification per object at most. A new one takes its place.
//! - A live notification is taken away once it is handled: its Needs you item was resolved, or the
//!   user turned to a View of the object.

use std::collections::BTreeMap;

use stead_protocol::Timestamp;
use stead_protocol::notification::NotificationObject;
use stead_protocol::request::ViewedObject;

use super::sink::Recipient;
use crate::settings::sections::{NotificationKind, Notifications};
use crate::view_activity::{ACTIVE_WINDOW, ViewState};

/// The longest title, and the longest line of a body, in characters. A longer one is cut short.
const MAX_LINE_CHARS: usize = 200;

/// Something that happened that the user may want to know of.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Event {
    /// Its kind, which has a switch in the settings.
    pub kind: NotificationKind,
    /// What it is about.
    pub object: NotificationObject,
    /// What the object is called: a Thread's title, or a Workflow's name.
    pub subject: String,
    /// The name of the object's Environment, unless that is this Steady's own.
    pub environment: Option<String>,
    /// What happened, in one line.
    pub reason: String,
    /// The last message of the Thread's agent, if there is one.
    pub last_message: Option<String>,
    /// The id of the Needs you item that it is about, if it is about one.
    pub needs_you_id: Option<String>,
}

/// A notification as the user sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notification {
    /// Its kind.
    pub kind: NotificationKind,
    /// What it is about. It takes the place of the recipient's last one about the same object.
    pub object: NotificationObject,
    /// The title, which is one line.
    pub title: String,
    /// What happened, and on a second line how the agent's last message starts, if there is one.
    pub body: String,
    /// The id of the Needs you item that it is about, if it is about one.
    pub needs_you_id: Option<String>,
}

impl From<&Event> for Notification {
    fn from(event: &Event) -> Self {
        let suffix = match &event.environment {
            Some(environment) => format!(" ({environment})"),
            None => String::new(),
        };
        let left = MAX_LINE_CHARS.saturating_sub(suffix.chars().count());
        let title = first_line(&event.subject, left).unwrap_or_default() + &suffix;
        let lines = [Some(event.reason.as_str()), event.last_message.as_deref()];
        let lines = lines.into_iter().flatten();
        let lines: Vec<String> = lines
            .filter_map(|line| first_line(line, MAX_LINE_CHARS))
            .collect();
        Self {
            kind: event.kind,
            object: event.object.clone(),
            title,
            body: lines.join("\n"),
            needs_you_id: event.needs_you_id.clone(),
        }
    }
}

/// Everybody that one sink can show a notification to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Audience {
    /// Which sink it is, by its place among them.
    pub sink: usize,
    /// Its recipients now.
    pub recipients: Vec<Recipient>,
}

/// One recipient of one sink.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Address {
    /// Which sink it is, by its place among them.
    pub sink: usize,
    /// The recipient's [id](Recipient::id).
    pub recipient: String,
}

/// What a sink is to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Show a recipient this, in place of its last notification about the same object.
    Deliver {
        /// To whom.
        to: Address,
        /// What to show.
        notification: Notification,
    },
    /// Take a recipient's notification about this object away.
    Withdraw {
        /// From whom.
        from: Address,
        /// What it is about.
        object: NotificationObject,
    },
}

/// What an event is judged by.
#[derive(Clone, Copy, Debug)]
pub struct Situation<'a> {
    /// The time.
    pub now: Timestamp,
    /// The Environment's switches.
    pub settings: &'a Notifications,
    /// Every open View of the event's object.
    pub views: &'a [ViewState],
    /// Whom the sinks can show something to.
    pub audiences: &'a [Audience],
}

/// The decisions so far, as far as they matter for the next: which notifications are live.
#[derive(Clone, Debug, Default)]
pub struct Decisions {
    /// The Needs you item of each live notification, if it is about one.
    live: BTreeMap<(Address, NotificationObject), Option<String>>,
}

impl Decisions {
    /// Something happened.
    pub fn happened(&mut self, event: &Event, situation: Situation<'_>) -> Vec<Action> {
        let addresses = situation.audiences.iter().flat_map(|audience| {
            let recipients = audience.recipients.iter();
            recipients.map(|recipient| (address(audience.sink, recipient), recipient))
        });
        // A recipient that has gone, such as a revoked Device, has no notifications any more.
        let present: BTreeMap<Address, &Recipient> = addresses.collect();
        self.live
            .retain(|(address, _), _| present.contains_key(address));

        if !situation.settings.is_on(event.kind) || is_seen(event, situation) {
            return Vec::new();
        }
        let notification = Notification::from(event);
        let mut actions = Vec::new();
        for (to, recipient) in present {
            if !recipient.kinds.contains(&event.kind) {
                continue;
            }
            self.live.insert(
                (to.clone(), event.object.clone()),
                event.needs_you_id.clone(),
            );
            actions.push(Action::Deliver {
                to,
                notification: notification.clone(),
            });
        }
        actions
    }

    /// The Needs you item with this id no longer waits, whoever resolved it.
    pub fn resolved(&mut self, id: &str) -> Vec<Action> {
        self.withdraw(|_, item| item == Some(id))
    }

    /// The user turned to a View of this.
    pub fn looked_at(&mut self, viewed: &ViewedObject) -> Vec<Action> {
        self.withdraw(|object, _| view_of(object).as_ref() == Some(viewed))
    }

    /// The object was deleted.
    pub fn deleted(&mut self, deleted: &NotificationObject) -> Vec<Action> {
        self.withdraw(|object, _| object == deleted)
    }

    /// Takes away every live notification that `is_over`, given its object and Needs you item.
    fn withdraw(
        &mut self,
        is_over: impl Fn(&NotificationObject, Option<&str>) -> bool,
    ) -> Vec<Action> {
        self.live
            .extract_if(.., |(_, object), item| is_over(object, item.as_deref()))
            .map(|((from, object), _)| Action::Withdraw { from, object })
            .collect()
    }
}

/// Whether the user doesn't need to be told, because they are looking at the object.
fn is_seen(event: &Event, situation: Situation<'_>) -> bool {
    event.kind != NotificationKind::NeedsYou
        && situation
            .views
            .iter()
            .any(|view| view.is_focused_and_active(situation.now, ACTIVE_WINDOW))
}

/// The View of an object, if clients have one that they report.
pub fn view_of(object: &NotificationObject) -> Option<ViewedObject> {
    match object {
        NotificationObject::Thread { thread_id } => Some(ViewedObject::Thread {
            thread_id: thread_id.clone(),
        }),
        NotificationObject::NeedsYou { .. } => Some(ViewedObject::NeedsYou),
        _ => None,
    }
}

fn address(sink: usize, recipient: &Recipient) -> Address {
    Address {
        sink,
        recipient: recipient.id.clone(),
    }
}

/// The first line of `text` that has something on it, cut to `max_chars` with an ellipsis.
fn first_line(text: &str, max_chars: usize) -> Option<String> {
    let line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    if line.chars().count() <= max_chars {
        return Some(line.to_owned());
    }
    let start: String = line.chars().take(max_chars.saturating_sub(1)).collect();
    Some(format!("{}…", start.trim_end()))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use stead_protocol::thread::RunId;
    use stead_protocol::thread_log::ThreadId;

    use super::*;

    const NOW: i64 = 1_000_000;

    fn at(secs: i64) -> Timestamp {
        Timestamp::from_unix_millis(secs * 1_000).unwrap()
    }

    fn thread(id: &str) -> NotificationObject {
        NotificationObject::Thread {
            thread_id: ThreadId::new(id),
        }
    }

    fn event(kind: NotificationKind, object: NotificationObject) -> Event {
        Event {
            kind,
            object,
            subject: "Fix the login".to_owned(),
            environment: None,
            reason: "Turn finished".to_owned(),
            last_message: None,
            needs_you_id: None,
        }
    }

    fn asks(object: NotificationObject, item: &str) -> Event {
        Event {
            needs_you_id: Some(item.to_owned()),
            ..event(NotificationKind::NeedsYou, object)
        }
    }

    fn view(focused: bool, active_at: i64) -> ViewState {
        ViewState {
            focused,
            last_input: at(active_at),
            active_at: at(active_at),
        }
    }

    fn everyone() -> Vec<Audience> {
        vec![Audience {
            sink: 0,
            recipients: vec![Recipient::local()],
        }]
    }

    /// The decisions of one test, whose situation it can change between events.
    struct Decider {
        decisions: Decisions,
        settings: Notifications,
        views: Vec<ViewState>,
        audiences: Vec<Audience>,
    }

    impl Decider {
        fn new() -> Self {
            Self {
                decisions: Decisions::default(),
                settings: Notifications {
                    resumed_at_reset: true,
                    run_finished: true,
                    ..Notifications::default()
                },
                views: Vec::new(),
                audiences: everyone(),
            }
        }

        fn happened(&mut self, event: &Event) -> Vec<String> {
            let situation = Situation {
                now: at(NOW),
                settings: &self.settings,
                views: &self.views,
                audiences: &self.audiences,
            };
            golden(&self.decisions.happened(event, situation))
        }
    }

    /// Each action in one line: what it does, for whom, and about what.
    fn golden(actions: &[Action]) -> Vec<String> {
        let about = |object: &NotificationObject| match object {
            NotificationObject::Thread { thread_id } => thread_id.to_string(),
            NotificationObject::Run { run_id } => run_id.to_string(),
            NotificationObject::NeedsYou { item_id } => item_id.clone(),
            other => format!("{other:?}"),
        };
        let line = |action: &Action| match action {
            Action::Deliver { to, notification } => {
                let (kind, object) = (notification.kind, about(&notification.object));
                format!("deliver {}/{} {object} {kind:?}", to.sink, to.recipient)
            }
            Action::Withdraw { from, object } => {
                format!(
                    "withdraw {}/{} {}",
                    from.sink,
                    from.recipient,
                    about(object)
                )
            }
        };
        actions.iter().map(line).collect()
    }

    #[test]
    fn each_kind_has_a_switch_with_the_documented_default() {
        let mut decider = Decider::new();
        decider.settings = Notifications::default();
        let shown: Vec<NotificationKind> = NotificationKind::ALL
            .iter()
            .copied()
            .filter(|&kind| !decider.happened(&event(kind, thread("t"))).is_empty())
            .collect();
        assert_eq!(
            shown,
            [
                NotificationKind::NeedsYou,
                NotificationKind::TurnFinished,
                NotificationKind::ThreadFailed,
                NotificationKind::RunFailed,
            ]
        );

        decider.settings = Notifications {
            needs_you: false,
            turn_finished: false,
            thread_failed: false,
            resumed_at_reset: true,
            run_failed: false,
            run_finished: true,
            webhook: None,
        };
        let shown: Vec<NotificationKind> = NotificationKind::ALL
            .iter()
            .copied()
            .filter(|&kind| !decider.happened(&event(kind, thread("t"))).is_empty())
            .collect();
        assert_eq!(
            shown,
            [
                NotificationKind::ResumedAtReset,
                NotificationKind::RunFinished,
            ]
        );
    }

    #[test]
    fn a_view_that_the_user_is_looking_at_suppresses_all_but_needs_you() {
        let finished = event(NotificationKind::TurnFinished, thread("t"));
        let shown = ["deliver 0/local t TurnFinished"];
        for (views, expected) in [
            (vec![view(true, NOW)], &[][..]),
            (vec![view(true, NOW - 120)], &[]),
            (vec![view(true, NOW - 121)], &shown),
            (vec![view(false, NOW)], &shown),
            (vec![view(false, NOW), view(true, NOW - 5)], &[]),
        ] {
            let mut decider = Decider::new();
            decider.views = views;
            assert_eq!(decider.happened(&finished), expected, "{:?}", decider.views);
        }

        let mut decider = Decider::new();
        decider.views = vec![view(true, NOW)];
        for &kind in NotificationKind::ALL {
            let expected: &[&str] = match kind {
                NotificationKind::NeedsYou => &["deliver 0/local t NeedsYou"],
                _ => &[],
            };
            assert_eq!(decider.happened(&event(kind, thread("t"))), expected);
        }
    }

    #[test]
    fn an_object_has_one_live_notification_which_the_next_one_replaces() {
        let mut decider = Decider::new();
        decider.happened(&asks(thread("t"), "item-1"));
        decider.happened(&asks(thread("other"), "item-2"));
        decider.happened(&event(NotificationKind::TurnFinished, thread("t")));

        // The question's notification is no longer there to take away.
        assert_eq!(golden(&decider.decisions.resolved("item-1")), [""; 0]);
        let looked = |id| ViewedObject::Thread {
            thread_id: ThreadId::new(id),
        };
        assert_eq!(
            golden(&decider.decisions.looked_at(&looked("t"))),
            ["withdraw 0/local t"]
        );
        // Once it is gone, there is nothing more to take away.
        assert_eq!(golden(&decider.decisions.looked_at(&looked("t"))), [""; 0]);
        assert_eq!(
            golden(&decider.decisions.resolved("item-2")),
            ["withdraw 0/local other"]
        );
    }

    #[test]
    fn a_resolved_item_takes_only_its_own_notification_away() {
        let mut decider = Decider::new();
        decider.happened(&asks(thread("t"), "first"));
        decider.happened(&asks(thread("t"), "second"));
        assert_eq!(golden(&decider.decisions.resolved("first")), [""; 0]);
        assert_eq!(
            golden(&decider.decisions.resolved("second")),
            ["withdraw 0/local t"]
        );

        let settings_error = NotificationObject::NeedsYou {
            item_id: "settings_error".to_owned(),
        };
        decider.happened(&asks(settings_error, "settings_error"));
        assert_eq!(
            golden(&decider.decisions.resolved("settings_error")),
            ["withdraw 0/local settings_error"]
        );
    }

    #[test]
    fn a_suppressed_event_leaves_the_live_notification_alone() {
        let mut decider = Decider::new();
        decider.happened(&asks(thread("t"), "item"));
        decider.views = vec![view(true, NOW)];
        assert_eq!(
            decider.happened(&event(NotificationKind::TurnFinished, thread("t"))),
            [""; 0]
        );
        decider.views.clear();
        decider.settings.turn_finished = false;
        assert_eq!(
            decider.happened(&event(NotificationKind::TurnFinished, thread("t"))),
            [""; 0]
        );
        assert_eq!(
            golden(&decider.decisions.resolved("item")),
            ["withdraw 0/local t"]
        );
    }

    #[test]
    fn deleting_the_object_takes_its_notification_away() {
        let mut decider = Decider::new();
        let run = NotificationObject::Run {
            run_id: RunId::new("r"),
        };
        decider.happened(&event(NotificationKind::ThreadFailed, thread("t")));
        decider.happened(&event(NotificationKind::RunFailed, run.clone()));
        assert_eq!(
            golden(&decider.decisions.deleted(&thread("t"))),
            ["withdraw 0/local t"]
        );
        assert_eq!(
            golden(&decider.decisions.deleted(&run)),
            ["withdraw 0/local r"]
        );
    }

    #[test]
    fn each_recipient_gets_the_kinds_that_it_wants_and_the_environment_allows() {
        let browser = |id: &str, kinds: &[NotificationKind]| Recipient {
            id: id.to_owned(),
            kinds: BTreeSet::from_iter(kinds.iter().copied()),
        };
        let mut decider = Decider::new();
        decider.audiences.push(Audience {
            sink: 1,
            recipients: vec![
                browser("laptop", NotificationKind::ALL),
                browser("phone", &[NotificationKind::NeedsYou]),
            ],
        });

        assert_eq!(
            decider.happened(&asks(thread("t"), "item")),
            [
                "deliver 0/local t NeedsYou",
                "deliver 1/laptop t NeedsYou",
                "deliver 1/phone t NeedsYou",
            ]
        );
        assert_eq!(
            decider.happened(&event(NotificationKind::TurnFinished, thread("t"))),
            [
                "deliver 0/local t TurnFinished",
                "deliver 1/laptop t TurnFinished",
            ]
        );
        // The phone still shows the question, which nothing took the place of there.
        assert_eq!(
            golden(&decider.decisions.resolved("item")),
            ["withdraw 1/phone t"]
        );

        // The Environment's switch counts for everyone.
        decider.settings.needs_you = false;
        assert_eq!(decider.happened(&asks(thread("u"), "other")), [""; 0]);

        // A Device that is gone gets nothing, not even a withdrawal.
        decider.audiences[1].recipients.remove(0);
        decider.happened(&event(NotificationKind::ThreadFailed, thread("u")));
        assert_eq!(
            golden(&decider.decisions.deleted(&thread("t"))),
            ["withdraw 0/local t"]
        );
    }

    #[test]
    fn a_notification_says_what_happened_and_how_the_last_message_starts() {
        let mut finished = event(NotificationKind::TurnFinished, thread("t"));
        let text = |event: &Event| {
            let Notification { title, body, .. } = event.into();
            (title, body)
        };
        assert_eq!(
            text(&finished),
            ("Fix the login".to_owned(), "Turn finished".to_owned())
        );

        finished.environment = Some("docker-host".to_owned());
        finished.last_message = Some("\n\n  The login works again. \nI changed two files.".into());
        assert_eq!(
            text(&finished),
            (
                "Fix the login (docker-host)".to_owned(),
                "Turn finished\nThe login works again.".to_owned()
            )
        );

        finished.last_message = Some("é".repeat(201));
        let cut = format!("Turn finished\n{}…", "é".repeat(199));
        assert_eq!(text(&finished).1, cut);
        finished.last_message = Some("é".repeat(200));
        assert_eq!(
            text(&finished).1,
            format!("Turn finished\n{}", "é".repeat(200))
        );
        finished.subject = "é".repeat(200);
        assert_eq!(
            text(&finished).0,
            format!("{}… (docker-host)", "é".repeat(185))
        );
        finished.last_message = Some(" \n ".to_owned());
        assert_eq!(text(&finished).1, "Turn finished");
    }

    #[test]
    fn viewing_needs_you_withdraws_environment_items_without_suppressing_new_ones() {
        let mut decider = Decider::new();
        let settings_error = NotificationObject::NeedsYou {
            item_id: "settings_error".to_owned(),
        };
        assert_eq!(view_of(&settings_error), Some(ViewedObject::NeedsYou));
        decider.happened(&asks(settings_error.clone(), "settings_error"));
        assert_eq!(
            golden(&decider.decisions.looked_at(&ViewedObject::NeedsYou)),
            ["withdraw 0/local settings_error"]
        );

        // Even while actively looking at Needs you, Needs you notifications are still delivered.
        decider.views = vec![view(true, NOW)];
        assert_eq!(
            decider.happened(&asks(settings_error, "settings_error")),
            ["deliver 0/local settings_error NeedsYou"]
        );
    }
}
