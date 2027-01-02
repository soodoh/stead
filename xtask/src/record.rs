//! `cargo xtask record-harness [--bin <path>] <harness> <scenario>`: runs a real Harness and commits
//! what it recorded, scrubbed, under `crates/stead-harness/fixtures/<harness>/<version>/`.
//!
//! Claude's `session` scenario commits what it stored instead, for the session reader, under
//! `fixtures/claude-sessions/<version>/home/`.
//!
//! - `claude` is driven through its adapter. The adapter writes everything that goes to the
//!   Harness, so a replay of the transcript must write the same bytes. The format is
//!   described in `crates/stead-harness/tests/replay/mod.rs`.
//! - `codex` and `copilot` are recorded from their session files, in `record_codex.rs` and
//!   `record_copilot.rs`.
//! - `gemini` has no adapter of its own, only a session reader, so the session files it leaves
//!   are kept (see [`gemini`]).
//! - `opencode` is recorded from its database, in `record_opencode.rs`.
//! - `pi` is driven through its adapter against a scripted model, in `record_pi.rs`.
//!
//! Pass `--bin <path>` to run an explicit executable instead of looking the Harness up on `PATH`.
//! Recording Claude spends real tokens, on a cheap model, with the user's own login. Its
//! version must be in `ClaudeAdapter::tested_versions`; any other is refused before anything
//! is recorded. Recording Gemini CLI's `session` scenario spends them too, with the user's API key.

mod gemini;
mod pty;

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command as Process, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::Duration;

use serde_json::{Value, json};
use stead_harness::adapter::{Adapter, AdapterOutput, OutputStream};
use stead_harness::capabilities::{AccessLevel, TestedVersionRange, VersionCheck};
use stead_harness::claude::ClaudeAdapter;
use stead_harness::command::{Command, CommandBody, CommandId, ContentBlock};
use stead_harness::event::{
    BackgroundWork, BackgroundWorkReport, EventKind, NativeSessionId, SubagentScope, TurnOutcome,
};
use stead_harness::launch::HeadlessLaunchRequest;
use stead_harness::model_option::ModelOptionValue;
use stead_harness::request::{OptionId, QuestionAnswer, QuestionId, RequestId};
use uuid::Uuid;

use crate::record_acp::{self, Agent as AcpAgent};
use crate::record_agy;
use crate::record_codex;
use crate::record_copilot;
use crate::record_opencode;
use crate::record_pi;
use crate::scrub::{self, Literal};

struct Scenario {
    name: &'static str,
    /// Files put in the working directory, as name and contents.
    files: &'static [(&'static str, &'static [u8])],
    /// Claude's own tools that it may use.
    tools: &'static str,
    /// Environment variables of its processes, as a profile would set them.
    env: &'static [(&'static str, &'static str)],
    access_level: AccessLevel,
    /// The Turns of each process. The first starts a session and the others resume it.
    processes: &'static [&'static [Turn]],
    /// More flags for this scenario.
    args: &'static [&'static str],
    /// Whether the session's files are the recording, rather than the wire.
    keeps_session: bool,
}

const BASIC: Scenario = Scenario {
    name: "",
    files: &[],
    tools: "Read",
    env: &[],
    access_level: AccessLevel::FullAccess,
    processes: &[],
    args: &[],
    keeps_session: false,
};

struct Turn {
    /// What is changed before the prompt.
    settings: &'static [Setting],
    prompt: &'static str,
    /// A command sent instead of a prompt.
    command: Option<Control>,
    /// What is done to a Subagent once it calls a tool.
    subagent: Option<SubagentControl>,
    /// Files that go into the prompt itself, as media type and contents.
    attachments: &'static [(&'static str, &'static [u8])],
    /// Whether to interrupt as soon as the reply starts.
    interrupt: bool,
    /// A second message, sent mid-Turn once a tool call starts.
    follow_up: Option<FollowUp>,
    /// Steers that are sent together, and which message is withdrawn.
    withdrawal: Option<Withdrawal>,
    /// The answers to what Claude asks, in order.
    answers: &'static [Answer],
    /// What becomes of the Background work that the Turn starts.
    background: Option<Background>,
    /// Whether to wait after the Turn ends for a `prompt_suggestion`.
    waits_for_suggestion: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Background {
    /// It finishes, and so do the Turns that Claude then starts.
    Finish,
    /// It goes on while the scenario does. If the Turn is interrupted, it runs by then.
    Leave,
    /// It is stopped once the Turn is over, and the Turn that Claude may then start finishes.
    Stop,
}

enum Control {
    /// Only applies the Turn's settings, without sending a prompt or command.
    None,
    Compact(&'static str),
    /// Takes no Turn.
    Rename(&'static str),
    FreshSession,
}

#[derive(Clone, Copy)]
enum SubagentControl {
    Background,
    Stop,
}

enum FollowUp {
    Prompt(&'static str),
    Steer(&'static str),
}

enum Withdrawal {
    /// Withdraws the prompt right behind it. There is no Turn then.
    OfPrompt,
    /// Sends these once a tool call starts, and withdraws the one at this place right behind them.
    OfSteer(&'static [&'static str], usize),
    /// Sends these once the reply starts, where Claude has nothing to stop at. It withdraws the
    /// last one as the Turn ends, when Claude has just taken them for the next Turn.
    TooLate(&'static [&'static str]),
}

enum Setting {
    AccessLevel(AccessLevel),
    PlanMode(bool),
    Model(&'static str),
    Effort(&'static str),
    ModelOption(&'static str, bool),
}

enum Answer {
    /// The option of an approval request, and a message with it.
    Approval(&'static str, Option<&'static str>),
    /// For each question, the positions of the selected options and the user's own text.
    Question(&'static [(&'static [&'static str], Option<&'static str>)]),
    /// Dismisses the question and sends this message instead.
    Message(&'static str),
    /// Interrupts the Turn instead of answering.
    Interrupt,
}

const fn turn(prompt: &'static str) -> Turn {
    Turn {
        settings: &[],
        prompt,
        command: None,
        subagent: None,
        attachments: &[],
        interrupt: false,
        follow_up: None,
        withdrawal: None,
        answers: &[],
        background: None,
        waits_for_suggestion: false,
    }
}

/// A red square of 32 by 32 pixels.
pub(crate) const RED_PNG: &[u8] =
    b"\x89PNG\x0d\x0a\x1a\x0a\x00\x00\x00\x0dIHDR\x00\x00\x00 \x00\x00\x00 \x08\x02\x00\
    \x00\x00\xfc\x18\xed\xa3\x00\x00\x00'IDATx\xda\xed\xcd\xb1\x09\x00\x00\x08\xc0\xb0\
    \xfe\xff\xb4^\xe1 \x04\xb2\xa7\xa9S\x09\x04\x02\x81@ \x10\x08\x04\x82/\xc1\x022\xc3\
    \xfc.p\xfd#=\x00\x00\x00\x00IEND\xaeB`\x82";

/// A page that says "The word is heron".
const HERON_PDF: &[u8] = b"%PDF-1.4
1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj
2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj
3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 300 200]/Contents 4 0 R\
/Resources<</Font<</F1 5 0 R>>>>>>endobj
4 0 obj<</Length 48>>stream
BT /F1 24 Tf 40 100 Td (The word is heron) Tj ET
endstream endobj
5 0 obj<</Type/Font/Subtype/Type1/BaseFont/Helvetica>>endobj
trailer<</Size 6/Root 1 0 R>>
%%EOF";

/// A turn that sends `command` instead of a prompt.
const fn command(command: Control) -> Turn {
    Turn {
        command: Some(command),
        ..turn("")
    }
}

/// Asks for a Subagent that is still running its command when it is controlled.
const SLOW_SUBAGENT: &str = "Use the Agent tool once, in the foreground (run_in_background \
     false), with the description 'slow wait'. Tell the subagent to run the bash command \
     `sleep 25` and then reply with the word: done. When it returns, reply with the word: ok. If \
     it was stopped, don't start another one.";

/// Asks for a command that is still running once the Turn is over.
const SLOW_COMMAND: &str = "Run the bash command `sleep 60` with run_in_background true, with the \
     description 'slow wait'. Then reply at once with the single word: started";

const SCENARIOS: &[Scenario] = &[
    // Visible reasoning, a tool call and streamed text.
    Scenario {
        name: "streaming",
        files: &[("notes.txt", b"12\n7\n30\n")],
        processes: &[&[turn(
            "Read notes.txt. It lists three numbers. Think carefully: which way of adding, \
             subtracting and multiplying them, using each operation at most once, gets closest \
             to 100? Then answer in two sentences.",
        )]],
        ..BASIC
    },
    // An interrupted Turn, and one more to show the session still works.
    Scenario {
        name: "interrupt",
        processes: &[&[
            Turn {
                interrupt: true,
                ..turn("Count from 1 to 400 in words, one number per line, without using tools.")
            },
            turn("Reply with the single word: ok"),
        ]],
        ..BASIC
    },
    // A second process that resumes the session and knows what the first was told.
    Scenario {
        name: "resume",
        processes: &[
            &[turn(
                "Remember this word for later: heron. Reply with the single word: ok",
            )],
            &[turn(
                "Which word did I ask you to remember? Reply with that word only.",
            )],
        ],
        ..BASIC
    },
    // A message sent while the agent works.
    Scenario {
        name: "steer",
        files: &[("notes.txt", b"12\n7\n30\n")],
        processes: &[&[Turn {
            follow_up: Some(FollowUp::Prompt("Also end your reply with the word: heron")),
            ..turn("Read notes.txt, then reply with the sum of its numbers.")
        }]],
        ..BASIC
    },
    // The same with a message that asks to be taken at the next step.
    Scenario {
        name: "steer_priority",
        files: &[("notes.txt", b"12\n7\n30\n")],
        processes: &[&[Turn {
            follow_up: Some(FollowUp::Steer("Also end your reply with the word: heron")),
            ..turn("Read notes.txt, then reply with the sum of its numbers.")
        }]],
        ..BASIC
    },
    // One of three waiting steers, withdrawn in time.
    Scenario {
        name: "withdraw_steer",
        tools: "Bash",
        processes: &[&[Turn {
            withdrawal: Some(Withdrawal::OfSteer(
                &["Word: heron", "Word: kumquat", "Word: maple"],
                1,
            )),
            ..turn("Run the bash command `sleep 4`, then reply with every word I gave you.")
        }]],
        ..BASIC
    },
    // Two steers that start the next Turn together, the last of which is withdrawn too late.
    Scenario {
        name: "withdraw_too_late",
        processes: &[&[Turn {
            withdrawal: Some(Withdrawal::TooLate(&[
                "Word: heron",
                "Word: maple. Reply with every word I gave you.",
            ])),
            ..turn("Count from 1 to 40 in words, one number per line, without using tools.")
        }]],
        ..BASIC
    },
    // A prompt withdrawn as soon as it is sent, and one more to show the session still works.
    Scenario {
        name: "withdraw_prompt",
        processes: &[&[
            Turn {
                withdrawal: Some(Withdrawal::OfPrompt),
                ..turn("Reply with the single word: heron")
            },
            turn("Reply with the single word: ok"),
        ]],
        ..BASIC
    },
    // Three approval requests: allowed once, always allowed and denied with a message.
    Scenario {
        name: "approvals",
        tools: "Bash",
        access_level: AccessLevel::Supervised,
        processes: &[&[Turn {
            answers: &[
                Answer::Approval("allow", None),
                Answer::Approval("allow_always", None),
                Answer::Approval("deny", Some("Skip this one.")),
            ],
            ..turn(
                "Run these bash commands, one call at a time and each exactly as written: \
                 `touch one.txt`, then `touch two.txt`, then `touch three.txt`. If one is \
                 rejected, don't try it again. Then reply with the single word: done",
            )
        }]],
        ..BASIC
    },
    // An approval request that Claude takes back because the user interrupts the Turn.
    Scenario {
        name: "withdrawn",
        tools: "Bash",
        access_level: AccessLevel::Supervised,
        processes: &[&[
            Turn {
                answers: &[Answer::Interrupt],
                ..turn("Run the bash command `touch one.txt`.")
            },
            turn("Reply with the single word: ok"),
        ]],
        ..BASIC
    },
    // Two questions answered with options and text, and one that the user answers with a message.
    Scenario {
        name: "questions",
        tools: "AskUserQuestion",
        processes: &[&[
            Turn {
                answers: &[Answer::Question(&[
                    (&["2"], None),
                    (&["1"], Some("kumquat")),
                ])],
                ..turn(
                    "Ask me two questions in one call of your question tool: which color I \
                     want (Red or Blue, one answer), and which fruits (Apple, Pear or Fig, \
                     several answers). Then reply with my answers and nothing else.",
                )
            },
            Turn {
                answers: &[Answer::Message(
                    "Never mind the size. Reply with the word: heron",
                )],
                ..turn("Now ask me with the question tool which size I want: Small or Large.")
            },
        ]],
        ..BASIC
    },
    // A question whose options have previews, in the format that the launch asks for.
    Scenario {
        name: "question_previews",
        tools: "AskUserQuestion",
        processes: &[&[
            // The model could give previews unasked, so this shows that it was told about them.
            turn(
                "Does the description of your question tool say in which format the content of a \
                 preview is rendered? Reply with the name of that format only, or with the word \
                 unstated.",
            ),
            Turn {
                answers: &[Answer::Question(&[(&["2"], None)])],
                ..turn(
                    "Ask me with your question tool how to print a greeting: Python or Rust, one \
                     answer. Give each option a preview: a short code snippet that does it. Then \
                     reply with my answer and nothing else.",
                )
            },
        ]],
        ..BASIC
    },
    // A plan that is sent back once and then approved, at a level set while planning.
    Scenario {
        name: "plan_mode",
        tools: "Write,Edit,ExitPlanMode",
        access_level: AccessLevel::AutoAcceptEdits,
        processes: &[&[Turn {
            settings: &[
                Setting::PlanMode(true),
                Setting::AccessLevel(AccessLevel::Supervised),
            ],
            answers: &[
                Answer::Approval("deny", Some("Name the file heron.txt instead.")),
                Answer::Approval("allow", None),
                Answer::Approval("allow", None),
            ],
            ..turn(
                "Plan how to create hello.txt, containing the word hi. Don't explore and don't \
                 ask questions: write a plan of one line and hand it over for approval at once. \
                 After the approval, create the file and reply with the single word: done",
            )
        }]],
        ..BASIC
    },
    // Another access level, effort and model for the second Turn, and an unknown effort, which
    // Claude ignores.
    Scenario {
        name: "settings",
        processes: &[&[
            turn("Reply with the single word: ok"),
            Turn {
                settings: &[
                    Setting::AccessLevel(AccessLevel::Supervised),
                    Setting::Effort("low"),
                    Setting::Effort("enormous"),
                    Setting::Model("sonnet"),
                ],
                ..turn("Reply with the single word: ok")
            },
        ]],
        ..BASIC
    },
    // Setting ultracode without a prompt, keeping it across an effort change, switching to
    // Haiku 4.5 (which lacks it), and switching back.
    Scenario {
        name: "ultracode",
        processes: &[&[Turn {
            settings: &[
                Setting::ModelOption("ultracode", true),
                Setting::Effort("low"),
                Setting::Model("claude-haiku-4-5"),
                Setting::Model("haiku"),
            ],
            ..command(Control::None)
        }]],
        ..BASIC
    },
    // Switching models and toggling fast mode without a prompt (never spends fast-mode tokens),
    // covering `initialize`, `list_models`, and the settings answers including Opus 4.8.
    Scenario {
        name: "fast_mode",
        processes: &[&[Turn {
            settings: &[
                Setting::Model("claude-opus-5-5"),
                Setting::ModelOption("fast", true),
                Setting::Model("fable"),
                Setting::ModelOption("fast", false),
                Setting::Model("claude-opus-4-8"),
            ],
            ..command(Control::None)
        }]],
        ..BASIC
    },
    // An image and a PDF inside the prompt.
    Scenario {
        name: "attachments",
        processes: &[&[Turn {
            attachments: &[("image/png", RED_PNG), ("application/pdf", HERON_PDF)],
            ..turn(
                "Which color is the image, and which word does the PDF name? Reply with those \
                 two words only.",
            )
        }]],
        ..BASIC
    },
    // An image that a tool returns to Claude, and then to a Subagent.
    Scenario {
        name: "tool_images",
        files: &[("red.png", RED_PNG)],
        tools: "Agent,Read",
        processes: &[&[turn(
            "Read red.png with the Read tool. Then use the Agent tool once, in the foreground \
             (run_in_background false), with the description 'name the color'. Tell the subagent \
             to read red.png with the Read tool and to reply with the color of the image only. \
             Then reply with the color only.",
        )]],
        ..BASIC
    },
    // A conversation compacted with instructions, which still knows what it was told.
    Scenario {
        name: "compact",
        processes: &[&[
            turn("Remember this word for later: heron. Reply with the single word: ok"),
            command(Control::Compact("Keep the word I asked you to remember.")),
            turn("Which word did I ask you to remember? Reply with that word only."),
        ]],
        ..BASIC
    },
    // A Subagent that reports back, and is then started again with a message.
    Scenario {
        name: "subagent",
        files: &[("notes.txt", b"12\n7\n30\n")],
        tools: "Agent,Read,SendMessage",
        processes: &[&[
            turn(
                "Use the Agent tool once, in the foreground (run_in_background false), with the \
                 description 'count'. Tell the subagent to read notes.txt and reply with the sum \
                 of its numbers. Then reply with that sum only.",
            ),
            turn(
                "Use SendMessage to tell that same agent to reply with the word: heron. Wait for \
                 its reply, then reply with it.",
            ),
        ]],
        ..BASIC
    },
    // A Subagent moved to the background, and one that is stopped.
    Scenario {
        name: "subagent_controls",
        tools: "Agent,Bash",
        processes: &[&[
            Turn {
                subagent: Some(SubagentControl::Background),
                ..turn(SLOW_SUBAGENT)
            },
            Turn {
                subagent: Some(SubagentControl::Stop),
                ..turn(SLOW_SUBAGENT)
            },
        ]],
        ..BASIC
    },
    // The task tools, which Claude keeps one list with.
    Scenario {
        name: "todos",
        tools: "TaskCreate,TaskUpdate,TaskList",
        env: &[("CLAUDE_CODE_ENABLE_TODO_TOOLS", "1")],
        processes: &[&[turn(
            "Create a task named 'alpha' and then one named 'beta'. Mark alpha in_progress, then \
             completed. Delete beta. List the tasks. Then reply with the single word: done",
        )]],
        ..BASIC
    },
    // The tool that writes the whole todo list, which Claude has where tasks are turned off.
    Scenario {
        name: "todo_write",
        tools: "TodoWrite",
        env: &[
            ("CLAUDE_CODE_ENABLE_TODO_TOOLS", "1"),
            ("CLAUDE_CODE_ENABLE_TASKS", "0"),
        ],
        processes: &[&[turn(
            "Write a todo list with the items 'alpha' and 'beta', both pending. Then write it \
             again with alpha completed. Then reply with the single word: done",
        )]],
        ..BASIC
    },
    // A renamed session that is then left for a Fresh session, and a resume of the new one,
    // whose cost so far the second process starts from.
    Scenario {
        name: "fresh_session",
        processes: &[
            &[
                turn("Remember this word for later: heron. Reply with the single word: ok"),
                command(Control::Rename("Heron notes")),
                command(Control::FreshSession),
                turn("Reply with the single word: ok"),
            ],
            &[turn("Reply with the single word: ok")],
        ],
        ..BASIC
    },
    // A command that outlives its Turn and starts one when it ends.
    Scenario {
        name: "background_command",
        tools: "Bash",
        processes: &[&[Turn {
            background: Some(Background::Finish),
            ..turn(
                "Run the bash command `sleep 5` with run_in_background true, with the description \
                 'short wait'. Then reply at once with the single word: started. When you are told \
                 that it finished, reply with the single word: noticed",
            )
        }]],
        ..BASIC
    },
    // Three commands that end while Claude starts the Turn for the first of them.
    Scenario {
        name: "background_several",
        tools: "Bash",
        processes: &[&[Turn {
            background: Some(Background::Finish),
            ..turn(
                "In one message, make three Bash calls, each with run_in_background true: `sleep \
                 7; echo a`, `sleep 7; echo b` and `sleep 7; echo c`, with the descriptions 'a', \
                 'b' and 'c'. Then reply at once with the single word: started. When you are told \
                 that they finished, reply with the single word: noticed",
            )
        }]],
        ..BASIC
    },
    // An interrupted Turn whose command goes on, and starts a Turn when it ends.
    Scenario {
        name: "background_interrupt",
        tools: "Bash",
        processes: &[&[
            Turn {
                interrupt: true,
                background: Some(Background::Leave),
                ..turn(
                    "Run the bash command `sleep 20` with run_in_background true, with the \
                     description 'slow wait'. Don't wait for it: right after starting it, count \
                     from 1 to 400 in words, one number per line, without using tools.",
                )
            },
            Turn {
                background: Some(Background::Finish),
                ..turn("Never mind the counting. Reply with the single word: ok")
            },
        ]],
        ..BASIC
    },
    // An interrupted Turn whose Subagent goes on, and starts a Turn when it ends.
    Scenario {
        name: "background_interrupt_agent",
        tools: "Agent,Bash",
        processes: &[&[
            Turn {
                interrupt: true,
                background: Some(Background::Leave),
                ..turn(
                    "Use the Agent tool once with run_in_background true and the description \
                     'slow agent'. Tell the subagent to run the bash command `sleep 20` and then \
                     reply with the word: done. Don't wait for it: right after launching it, count \
                     from 1 to 400 in words, one number per line, without using tools.",
                )
            },
            Turn {
                background: Some(Background::Finish),
                ..turn("Never mind the counting. Reply with the single word: ok")
            },
        ]],
        ..BASIC
    },
    // A command stopped between Turns, which starts none, and a Subagent, which does.
    Scenario {
        name: "background_stop",
        tools: "Agent,Bash",
        processes: &[&[
            Turn {
                background: Some(Background::Stop),
                ..turn(SLOW_COMMAND)
            },
            Turn {
                background: Some(Background::Stop),
                ..turn(
                    "Use the Agent tool once with run_in_background true and the description \
                     'slow agent'. Tell the subagent to run the bash command `sleep 60` and then \
                     reply with the word: done. After launching it, reply at once with the single \
                     word: started. If it is stopped, don't start another one.",
                )
            },
        ]],
        ..BASIC
    },
    // A command that a Fresh session leaves running, and that can still be stopped there.
    Scenario {
        name: "background_clear",
        tools: "Bash",
        processes: &[&[
            Turn {
                background: Some(Background::Leave),
                ..turn(SLOW_COMMAND)
            },
            Turn {
                background: Some(Background::Leave),
                ..command(Control::FreshSession)
            },
            Turn {
                background: Some(Background::Stop),
                ..turn("Reply with the single word: ok")
            },
        ]],
        ..BASIC
    },
    // A background Subagent that asks for approval once its parent has replied.
    Scenario {
        name: "background_approval",
        tools: "Agent,Bash",
        access_level: AccessLevel::Supervised,
        processes: &[&[Turn {
            background: Some(Background::Finish),
            answers: &[Answer::Approval("allow", None)],
            ..turn(
                "Use the Agent tool once with run_in_background true and the description 'make \
                 file'. Tell the subagent to run the bash command `sleep 5`, then the bash command \
                 `touch one.txt`, and then to reply with the word: done. After launching it, reply \
                 at once with the single word: started. When you are told that it finished, reply \
                 with the single word: noticed",
            )
        }]],
        ..BASIC
    },
    // A monitor, which starts a Turn for what it sees and one when it ends.
    Scenario {
        name: "background_monitor",
        tools: "Bash,Monitor",
        processes: &[&[Turn {
            background: Some(Background::Finish),
            ..turn(
                "Use the Monitor tool once to watch the command `sleep 4; echo tick; sleep 4`, not \
                 persistent, with the description 'ticks'. Then reply at once with the single \
                 word: watching. Reply to every notification with the single word: noticed",
            )
        }]],
        ..BASIC
    },
    // A goal, which Claude works towards in the same Turn.
    Scenario {
        name: "goal",
        files: &[("notes.txt", b"12\n7\n30\n")],
        processes: &[&[turn(
            "/goal The sum of the numbers in notes.txt has been stated in the conversation",
        )]],
        ..BASIC
    },
    // A slash command that Claude Code answers itself, and then a prompt for the model.
    Scenario {
        name: "slash_command",
        processes: &[&[turn("/context"), turn("Reply with the single word: ok")]],
        ..BASIC
    },
    // A second Turn followed by a Suggested reply (`prompt_suggestion`).
    Scenario {
        name: "prompt_suggestion",
        processes: &[&[
            turn("Reply with the single word: ok"),
            Turn {
                waits_for_suggestion: true,
                ..turn("Now reply with the single word: done")
            },
        ]],
        ..BASIC
    },
    // A session with reasoning, tool calls, a Subagent and a resume, as Claude stores it.
    Scenario {
        name: "session",
        files: &[("notes.txt", b"12\n7\n30\n")],
        tools: "Read,Agent",
        processes: &[
            &[turn(
                "Use the Agent tool once to have a general-purpose subagent read notes.txt and \
                 report the sum of its numbers. Run it in the foreground. Then reply with that \
                 sum only.",
            )],
            &[turn("Reply with the single word: ok")],
        ],
        // Claude generates no title of its own in print mode.
        args: &["--name", "Sum of the notes"],
        keeps_session: true,
        ..BASIC
    },
];

/// Keeps the recording cheap, and keeps what is set up on this machine off the wire.
const CLAUDE_ARGS: &[&str] = &[
    "--model",
    "haiku",
    // Without it a small model rarely shows any reasoning.
    "--effort",
    "high",
    "--safe-mode",
    "--strict-mcp-config",
    // The model's own window. Otherwise one saved in user settings shows up in `/context`.
    "--autocompact",
    "1m",
    // Safe mode still loads plugin directories that user settings name. Plans would be left
    // behind in the user's configuration directory.
    "--settings",
    r#"{"env":{"CLAUDE_CODE_PLUGIN_DIRS":""},"plansDirectory":"plans"}"#,
    "--system-prompt",
    "You are a concise assistant. Work only in the current directory.",
];

/// How long a recording waits before it is abandoned: for Claude's and Codex's next line, and
/// for each whole Copilot process or answer.
pub(crate) const SILENCE_LIMIT: Duration = Duration::from_secs(180);

/// How long Claude must be silent between Turns to show that it starts none by itself.
const IDLE_LIMIT: Duration = Duration::from_secs(8);

pub fn run(root: &Path, harness: &str, scenario: &str, bin: Option<&Path>) -> Result<(), String> {
    let bin = bin.map(resolve_bin).transpose()?;
    let bin = bin.as_deref();
    match harness {
        "agy" => record_agy::run(root, scenario, bin),
        "claude" => run_claude(root, scenario, bin),
        "codex" => record_codex::run(root, scenario, bin),
        "copilot" => record_copilot::run(root, scenario, bin),
        "gemini" => gemini::run(root, scenario, bin),
        "opencode" => record_opencode::run(root, scenario, bin),
        "pi" => record_pi::run(root, scenario, bin),
        "pi-acp" => record_acp::run(root, AcpAgent::PiAcp, scenario, bin),
        "claude-agent-acp" => record_acp::run(root, AcpAgent::ClaudeAgentAcp, scenario, bin),
        _ => Err(format!(
            "unknown harness {harness:?}; known: agy, claude, claude-agent-acp, codex, copilot, gemini, opencode, pi, pi-acp"
        )),
    }
}

/// Resolves a relative path that contains a directory separator against the caller's working
/// directory so launches that run under a scratch `cwd` still find it. Bare names keep `PATH`
/// lookup semantics.
fn resolve_bin(path: &Path) -> Result<PathBuf, String> {
    if path.is_absolute() || path.components().count() <= 1 {
        return Ok(path.to_owned());
    }
    std::path::absolute(path).map_err(|err| format!("{}: {err}", path.display()))
}

/// A new directory for one recording, resolved because Harnesses report resolved paths, which
/// differ where the temporary directory is a link.
pub(crate) fn scratch_dir() -> Result<PathBuf, String> {
    let scratch = std::env::temp_dir().join(format!("stead-record-{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&scratch)
        .and_then(|()| scratch.canonicalize())
        .map_err(|err| format!("{}: {err}", scratch.display()))
}

fn run_claude(root: &Path, scenario: &str, bin: Option<&Path>) -> Result<(), String> {
    let known = || SCENARIOS.iter().map(|known| known.name);
    let scenario = SCENARIOS
        .iter()
        .find(|known| known.name == scenario)
        .ok_or_else(|| {
            let known: Vec<&str> = known().collect();
            format!("unknown scenario {scenario:?}; known: {}", known.join(", "))
        })?;
    let version = harness_version(bin.unwrap_or_else(|| Path::new("claude")))?;
    let tested = ClaudeAdapter::new(NativeSessionId::new("unused")).tested_versions();
    check_claude_version(&version, &tested, scenario.name)?;

    let scratch = scratch_dir()?;
    let work = scratch.join("work");
    let io = |err: std::io::Error| format!("{}: {err}", work.display());
    std::fs::create_dir_all(&work).map_err(io)?;
    for (name, contents) in scenario.files {
        std::fs::write(work.join(name), contents).map_err(io)?;
    }
    let recorded = record(scenario, &work, bin);
    let session = scenario.keeps_session.then(|| session_files(&work));
    forget_sessions(&work);
    // Best effort: a leftover temporary directory is harmless.
    let _ = std::fs::remove_dir_all(&scratch);
    // The default one is under the home directory, which is replaced anyway.
    let config = std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from);
    let literals = literals(
        &work,
        std::env::home_dir().as_deref(),
        config.as_deref(),
        environment(),
    );
    let recorded = recorded?;
    if let Some(files) = session {
        let files = scrub::session_files(&files?, &literals)?;
        return pin_session(root, &version, &files);
    }
    let transcript = scrub::transcript(&recorded, &literals)?;

    let dir = root
        .join("crates/stead-harness/fixtures/claude")
        .join(&version);
    let path = dir.join(format!("{}.jsonl", scenario.name));
    let io = |err: std::io::Error| format!("{}: {err}", path.display());
    std::fs::create_dir_all(&dir).map_err(io)?;
    std::fs::write(&path, transcript).map_err(io)?;
    println!("Wrote {}", path.display());
    pin_events(
        root,
        "claude_replay",
        "recorded_events_and_wire_bytes_match",
        &format!("{version}/{}", scenario.name),
    )
}

/// Records that only describe the API requests and the account, which readers have no use for.
fn is_about_the_machine(record: &Value) -> bool {
    record["type"]
        .as_str()
        .is_some_and(|kind| kind.starts_with("api-request") || kind == "session-owner")
}

/// The files Claude kept about the recording's session, by their path in its home. What they
/// hold of the system prompt and the machine is left out.
fn session_files(work: &Path) -> Result<Vec<(String, String)>, String> {
    let config = claude_config_dir().ok_or("there is no Claude home")?;
    let work = work.to_str().ok_or("the working directory is not UTF-8")?;
    let project = config.join("projects").join(project_dir_name(work));
    let mut files = Vec::new();
    let mut dirs = vec![project];
    while let Some(dir) = dirs.pop() {
        let io = |err: std::io::Error| format!("{}: {err}", dir.display());
        for entry in std::fs::read_dir(&dir).map_err(io)? {
            let path = entry.map_err(io)?.path();
            if path.is_dir() {
                dirs.push(path);
                continue;
            }
            let relative = path.strip_prefix(&config).map_err(|err| err.to_string())?;
            let relative = relative.to_str().ok_or("a file name is not UTF-8")?;
            let mut contents = std::fs::read_to_string(&path).map_err(io)?;
            if relative.ends_with(".jsonl") {
                contents = without_the_machine(&contents)?;
            }
            files.push((relative.to_owned(), contents));
        }
    }
    Ok(files)
}

/// Drops the records about the machine, and empties attachments, which hold the system prompt
/// and descriptions of the environment.
fn without_the_machine(transcript: &str) -> Result<String, String> {
    let mut kept = String::new();
    for line in transcript.lines() {
        let mut record: Value = serde_json::from_str(line).map_err(|err| err.to_string())?;
        if is_about_the_machine(&record) {
            continue;
        }
        if record["type"] == "attachment" {
            record["attachment"] = json!({"type": record["attachment"]["type"]});
            if let Some(members) = record.as_object_mut() {
                members.remove("rendered");
            }
            kept.push_str(&record.to_string());
        } else {
            kept.push_str(line);
        }
        kept.push('\n');
    }
    Ok(kept)
}

/// Writes the scrubbed session files, and the events the reader gives for them.
fn pin_session(root: &Path, version: &str, files: &[(String, String)]) -> Result<(), String> {
    let home = root
        .join("crates/stead-harness/fixtures/claude-sessions")
        .join(version)
        .join("home");
    // Every recording names its Subagents anew, so the old files would stay beside them.
    if home.exists() {
        std::fs::remove_dir_all(&home).map_err(|err| format!("{}: {err}", home.display()))?;
    }
    for (relative, contents) in files {
        let path = home.join(relative);
        let io = |err: std::io::Error| format!("{}: {err}", path.display());
        std::fs::create_dir_all(path.parent().expect("under the home")).map_err(io)?;
        std::fs::write(&path, contents).map_err(io)?;
        println!("Wrote {}", path.display());
    }
    let test = "recorded::the_recorded_session_reads_as_its_pinned_events";
    pin_events(root, "claude_reader", test, version)
}

/// The version `<binary> --version` reports, such as `2.1.348`.
pub(crate) fn harness_version(binary: &Path) -> Result<String, String> {
    let output = Process::new(binary)
        .arg("--version")
        .output()
        .map_err(|err| format!("{} --version: {err}", binary.display()))?;
    let printed = String::from_utf8_lossy(&output.stdout);
    printed
        .split_whitespace()
        .next()
        .filter(|version| version.starts_with(|first: char| first.is_ascii_digit()))
        .map(str::to_owned)
        .ok_or_else(|| format!("{} --version printed {printed:?}", binary.display()))
}

/// Refuses to record with a Claude version outside `ClaudeAdapter`'s tested range.
fn check_claude_version(
    version: &str,
    tested: &TestedVersionRange,
    scenario: &str,
) -> Result<(), String> {
    if tested.check_str(version) == VersionCheck::Tested {
        return Ok(());
    }
    let mut message =
        format!("claude {version} is not in ClaudeAdapter's tested versions ({tested}).");
    if let TestedVersionRange::Range { min, max } = tested {
        let target = max.as_ref().unwrap_or(min);
        message.push_str(&format!(
            "\nRun with a tested version: \
             cargo xtask record-harness \
             --bin \"$(mise where aqua:anthropics/claude-code@{target})/claude\" \
             claude {scenario}\
             \nIf it is missing, install it with: \
             mise install aqua:anthropics/claude-code@{target}"
        ));
    }
    message.push_str(
        "\nTo move to a new version, update ClaudeAdapter::tested_versions \
         and re-record every scenario.",
    );
    Err(message)
}

/// Runs the scenario's processes and returns the unscrubbed transcript.
fn record(scenario: &Scenario, work: &Path, bin: Option<&Path>) -> Result<String, String> {
    let mut session_id = NativeSessionId::new(Uuid::new_v4().to_string());
    let mut transcript = String::new();
    let mut commands = 0;
    for (number, turns) in scenario.processes.iter().enumerate() {
        let resume = number > 0;
        let mut process =
            Recording::start(scenario, work, bin, &session_id, resume, &mut transcript)?;
        for turn in *turns {
            process.turn(turn, &mut commands)?;
        }
        // A Fresh session moved to another one, which the next process resumes.
        if let Some(switched) = process.finish()? {
            session_id = switched;
        }
    }
    Ok(transcript)
}

/// One running Claude process and the adapter that drives it.
struct Recording<'a> {
    adapter: ClaudeAdapter,
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: Receiver<std::io::Result<String>>,
    transcript: &'a mut String,
    /// The session Claude moved to.
    switched: Option<NativeSessionId>,
    /// The Subagents that are running.
    running: usize,
    /// A Subagent that has called a tool.
    working: Option<SubagentScope>,
    /// What runs in the background.
    background: Vec<BackgroundWork>,
}

impl<'a> Recording<'a> {
    fn start(
        scenario: &Scenario,
        work: &Path,
        bin: Option<&Path>,
        session_id: &NativeSessionId,
        resume: bool,
        transcript: &'a mut String,
    ) -> Result<Self, String> {
        let adapter = ClaudeAdapter::new(session_id.clone());
        let mut request = if resume {
            HeadlessLaunchRequest::resume(work, session_id.clone())
        } else {
            HeadlessLaunchRequest::new_session(work)
        };
        request.access_level = scenario.access_level;
        let tools = ["--tools", scenario.tools];
        for (name, value) in scenario.env {
            request
                .profile
                .env
                .insert((*name).to_owned(), (*value).to_owned());
        }
        request.profile.extra_args = CLAUDE_ARGS
            .iter()
            .chain(&tools)
            .chain(scenario.args)
            .map(ToString::to_string)
            .collect();
        let spec = adapter
            .headless_launch_spec(&request)
            .map_err(|err| err.to_string())?;

        let binary = bin.unwrap_or(&spec.binary);
        let mut command = Process::new(binary);
        // A Claude session this runs inside of must not leak into the recorded one. This comes
        // first, because the launch sets such variables too.
        for (name, _) in std::env::vars_os() {
            if name.to_str().is_some_and(is_from_a_parent_session) {
                command.env_remove(name);
            }
        }
        command
            .args(&spec.args)
            .envs(&spec.env)
            .current_dir(&spec.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let mut child = command
            .spawn()
            .map_err(|err| format!("{}: {err}", binary.display()))?;
        let stdin = child.stdin.take();
        let output = child.stdout.take().expect("stdout is piped");
        let (sender, stdout) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(output).lines() {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });

        let launch = json!({"session_id": session_id, "resume": resume});
        push(transcript, "launch", &launch.to_string());
        let mut recording = Self {
            adapter,
            child,
            stdin,
            stdout,
            transcript,
            switched: None,
            running: 0,
            working: None,
            background: Vec::new(),
        };
        recording.drain()?;
        Ok(recording)
    }

    fn send(&mut self, command: Command) -> Result<Vec<EventKind>, String> {
        let recorded = serde_json::to_string(&command).map_err(|err| err.to_string())?;
        push(self.transcript, "command", &recorded);
        self.adapter.handle_command(command);
        self.drain()
    }

    /// Changes a setting and reads until Claude reports what applies now.
    fn set(&mut self, id: CommandId, setting: &Setting) -> Result<(), String> {
        let body = match *setting {
            Setting::AccessLevel(level) => CommandBody::SetAccessLevel { level },
            Setting::PlanMode(enabled) => CommandBody::SetPlanMode { enabled },
            Setting::Model(model) => CommandBody::SetModel {
                model: model.to_owned(),
            },
            Setting::Effort(effort) => CommandBody::SetEffort {
                effort: effort.to_owned(),
            },
            Setting::ModelOption(option, on) => CommandBody::SetModelOption {
                option: option.to_owned(),
                value: ModelOptionValue::Switch(on),
            },
        };
        let is_model_option = matches!(setting, Setting::ModelOption(..));
        let mut events = self.send(Command::new(id.clone(), body))?;
        let mut was_released = !self.adapter.held_commands().contains(&id);
        let is_report = |event: &EventKind| {
            if is_model_option {
                matches!(event, EventKind::ModelOptionsChanged { .. })
            } else {
                matches!(
                    event,
                    EventKind::ModeChanged { .. } | EventKind::ModelChanged { .. }
                )
            }
        };
        loop {
            if was_released && events.iter().any(is_report) {
                return Ok(());
            }
            if let Some(notice) = events
                .iter()
                .find(|event| matches!(event, EventKind::Notice { .. }))
            {
                return Err(format!("a setting was refused: {notice:?}"));
            }
            was_released = !self.adapter.held_commands().contains(&id);
            events = self
                .read()?
                .ok_or("claude's output ended while a setting changed")?;
        }
    }

    /// Writes what the adapter wants written, and returns its events.
    fn drain(&mut self) -> Result<Vec<EventKind>, String> {
        let mut events = Vec::new();
        for output in self.adapter.drain_outputs() {
            match output {
                AdapterOutput::Event { event } => {
                    match &event.kind {
                        EventKind::SessionSwitched { to, .. } => self.switched = Some(to.clone()),
                        EventKind::SubagentStarted { .. } => self.running += 1,
                        EventKind::SubagentFinished { .. } => self.running -= 1,
                        EventKind::BackgroundWorkChanged {
                            report: BackgroundWorkReport::Reported { entries },
                        } => self.background.clone_from(entries),
                        EventKind::ToolCallStarted { .. } if event.scope.is_some() => {
                            self.working = event.scope;
                        }
                        _ => {}
                    }
                    events.push(event.kind);
                }
                AdapterOutput::WriteBytes(write) => {
                    let stdin = self.stdin.as_mut().expect("open until the process ends");
                    stdin
                        .write_all(&write.bytes)
                        .and_then(|()| stdin.flush())
                        .map_err(|err| format!("writing to claude: {err}"))?;
                    let line = String::from_utf8_lossy(&write.bytes);
                    push(self.transcript, "stdin", line.trim_end());
                }
                other => return Err(format!("unexpected adapter output {other:?}")),
            }
        }
        Ok(events)
    }

    /// Feeds the next stdout line to the adapter, or returns `None` at the end of output.
    fn read(&mut self) -> Result<Option<Vec<EventKind>>, String> {
        let line = self.stdout.recv_timeout(SILENCE_LIMIT);
        if let Err(RecvTimeoutError::Timeout) = line {
            return Err(format!("claude was silent for {SILENCE_LIMIT:?}"));
        }
        self.feed(line)
    }

    /// Feeds what Claude writes until it has been idle for [`IDLE_LIMIT`], through the Turns it
    /// starts by itself.
    fn read_until_idle(&mut self) -> Result<(), String> {
        let mut in_turn = false;
        loop {
            let events = if in_turn {
                self.read()?
            } else {
                match self.stdout.recv_timeout(IDLE_LIMIT) {
                    Err(RecvTimeoutError::Timeout) => return Ok(()),
                    line => self.feed(line)?,
                }
            };
            for event in events.ok_or("claude's output ended between Turns")? {
                match event {
                    EventKind::TurnStarted { .. } => in_turn = true,
                    EventKind::TurnFinished {
                        outcome: TurnOutcome::Completed,
                    } => in_turn = false,
                    EventKind::TurnFinished { outcome } => {
                        return Err(format!("a Turn that claude started ended {outcome:?}"));
                    }
                    EventKind::Notice { text, .. } => return Err(format!("a notice: {text}")),
                    _ => {}
                }
            }
        }
    }

    /// Waits up to [`IDLE_LIMIT`] for Claude to emit a `prompt_suggestion`.
    fn wait_for_suggestion(&mut self) -> Result<(), String> {
        let deadline = std::time::Instant::now() + IDLE_LIMIT;
        loop {
            let remaining = deadline
                .checked_duration_since(std::time::Instant::now())
                .ok_or("claude did not emit a prompt_suggestion before going idle")?;
            let events = match self.stdout.recv_timeout(remaining) {
                Err(RecvTimeoutError::Timeout) => {
                    return Err("claude did not emit a prompt_suggestion before going idle".into());
                }
                line => self
                    .feed(line)?
                    .ok_or("claude's output ended while waiting for a prompt_suggestion")?,
            };
            for event in events {
                match event {
                    EventKind::SuggestedReply { .. } => return Ok(()),
                    EventKind::Notice { text, .. } => return Err(format!("a notice: {text}")),
                    _ => {}
                }
            }
        }
    }

    fn feed(
        &mut self,
        line: Result<std::io::Result<String>, RecvTimeoutError>,
    ) -> Result<Option<Vec<EventKind>>, String> {
        let Ok(line) = line else { return Ok(None) };
        let line = line.map_err(|err| format!("reading from claude: {err}"))?;
        push(self.transcript, "stdout", &line);
        self.adapter
            .feed_output(OutputStream::Stdout, format!("{line}\n").as_bytes());
        self.drain().map(Some)
    }

    /// Sends one prompt and reads until its Turn finishes as the scenario expects.
    fn turn(&mut self, turn: &Turn, commands: &mut u32) -> Result<(), String> {
        let mut next_id = || {
            *commands += 1;
            CommandId::new(format!("cmd-{commands}"))
        };
        for setting in turn.settings {
            self.set(next_id(), setting)?;
        }
        match turn.command {
            None => {
                let mut content = vec![ContentBlock::text(turn.prompt)];
                for (media_type, contents) in turn.attachments {
                    let attachment = self
                        .adapter
                        .native_attachment(media_type, contents)
                        .ok_or_else(|| format!("the adapter takes no {media_type} natively"))?;
                    content.push(ContentBlock::attachment(attachment));
                }
                let prompt = next_id();
                self.send(Command::prompt(prompt.clone(), content))?;
                if let Some(Withdrawal::OfPrompt) = turn.withdrawal {
                    let mut events = self.send(withdraw(next_id(), prompt))?;
                    let is_outcome = |event: &EventKind| {
                        matches!(event, EventKind::SteerWithdrawalFinished { .. })
                    };
                    while !events.iter().any(is_outcome) {
                        events = self
                            .read()?
                            .ok_or("claude's output ended during a withdrawal")?;
                    }
                    return Ok(());
                }
            }
            Some(Control::None) => return Ok(()),
            Some(Control::Compact(instructions)) => {
                let instructions = Some(instructions.to_owned());
                let body = CommandBody::Compact { instructions };
                self.send(Command::new(next_id(), body))?;
            }
            Some(Control::FreshSession) => {
                self.send(Command::new(next_id(), CommandBody::FreshSession))?;
            }
            Some(Control::Rename(title)) => {
                let title = title.to_owned();
                let mut events =
                    self.send(Command::new(next_id(), CommandBody::Rename { title }))?;
                while !events
                    .iter()
                    .any(|event| matches!(event, EventKind::TitleChanged { .. }))
                {
                    events = self
                        .read()?
                        .ok_or("claude's output ended during a rename")?;
                }
                return Ok(());
            }
        }
        let mut control = turn.subagent;
        self.working = None;
        let mut steers: Vec<CommandId> = Vec::new();
        let mut too_late = false;
        let mut interrupted = false;
        let mut follow_up = turn.follow_up.as_ref();
        let mut answers = turn.answers.iter();
        loop {
            let events = self.read()?.ok_or("claude's output ended during a Turn")?;
            if let Some(subagent) = self.working.clone()
                && let Some(control) = control.take()
            {
                let body = match control {
                    SubagentControl::Background => CommandBody::BackgroundSubagent { subagent },
                    SubagentControl::Stop => CommandBody::StopSubagent { subagent },
                };
                self.send(Command::new(next_id(), body))?;
            }
            for event in events {
                match (&turn.withdrawal, &event) {
                    (Some(Withdrawal::OfSteer(texts, at)), EventKind::ToolCallStarted { .. })
                        if steers.is_empty() =>
                    {
                        steers = self.send_steers(texts, &mut next_id)?;
                        self.send(withdraw(next_id(), steers[*at].clone()))?;
                    }
                    (Some(Withdrawal::TooLate(texts)), EventKind::AssistantTextDelta { .. })
                        if steers.is_empty() =>
                    {
                        steers = self.send_steers(texts, &mut next_id)?;
                    }
                    (Some(Withdrawal::TooLate(_)), EventKind::TurnFinished { .. }) if !too_late => {
                        too_late = true;
                        let last = steers.last().ok_or("the Turn had no text to steer at")?;
                        self.send(withdraw(next_id(), last.clone()))?;
                        // The steers start another Turn.
                        continue;
                    }
                    _ => {}
                }
                match event {
                    EventKind::AssistantTextDelta { .. }
                        if turn.interrupt
                            && !interrupted
                            && (turn.background.is_none() || !self.background.is_empty()) =>
                    {
                        interrupted = true;
                        self.send(Command::interrupt(next_id()))?;
                    }
                    EventKind::ToolCallStarted { .. } => {
                        let body = match follow_up.take() {
                            Some(FollowUp::Prompt(text)) => CommandBody::Prompt {
                                content: vec![ContentBlock::text(*text)],
                            },
                            Some(FollowUp::Steer(text)) => steer(text),
                            None => continue,
                        };
                        self.send(Command::new(next_id(), body))?;
                    }
                    EventKind::ApprovalRequested { request_id, .. }
                    | EventKind::QuestionAsked { request_id, .. } => {
                        let answer = answers.next().ok_or("claude asked once too often")?;
                        for body in answer.commands(&request_id) {
                            self.send(Command::new(next_id(), body))?;
                        }
                    }
                    EventKind::Notice { text, .. } => return Err(format!("a notice: {text}")),
                    EventKind::TurnFinished { outcome } => {
                        let gave_up = matches!(turn.answers.last(), Some(Answer::Interrupt));
                        let expected = if turn.interrupt || gave_up {
                            TurnOutcome::Interrupted
                        } else {
                            TurnOutcome::Completed
                        };
                        // Claude starts another Turn when a Subagent left running reports, or
                        // when other Background work ends.
                        let awaited = match turn.background {
                            None => self.running > 0,
                            Some(Background::Finish) => !self.background.is_empty(),
                            Some(Background::Leave | Background::Stop) => false,
                        };
                        if awaited && outcome == expected {
                            continue;
                        }
                        if control.is_some() {
                            return Err("no Subagent called a tool".to_owned());
                        }
                        if follow_up.is_some() {
                            return Err("the Turn ended without a tool call to steer at".to_owned());
                        }
                        if answers.next().is_some() {
                            return Err("the Turn ended before claude asked everything".to_owned());
                        }
                        // An error from the API could name the account, so it isn't kept.
                        if outcome != expected {
                            return Err(format!("the Turn ended {outcome:?}, not {expected:?}"));
                        }
                        self.settle_background(turn.background, &mut next_id)?;
                        if turn.waits_for_suggestion {
                            self.wait_for_suggestion()?;
                        }
                        return Ok(());
                    }
                    _ => {}
                }
            }
        }
    }

    /// Does with the Background work what the scenario wants after a Turn.
    fn settle_background(
        &mut self,
        background: Option<Background>,
        next_id: &mut impl FnMut() -> CommandId,
    ) -> Result<(), String> {
        match background {
            None => return Ok(()),
            Some(Background::Finish) => {}
            Some(_) if self.background.is_empty() => {
                return Err("nothing ran in the background after the Turn".to_owned());
            }
            Some(Background::Leave) => return Ok(()),
            Some(Background::Stop) => {
                for work in self.background.clone() {
                    let body = CommandBody::StopBackgroundWork { work: work.id };
                    self.send(Command::new(next_id(), body))?;
                }
            }
        }
        self.read_until_idle()?;
        if self.background.is_empty() {
            Ok(())
        } else {
            Err("claude went idle with work in the background".to_owned())
        }
    }

    /// Sends these steers behind each other and returns their commands.
    fn send_steers(
        &mut self,
        texts: &[&str],
        next_id: &mut impl FnMut() -> CommandId,
    ) -> Result<Vec<CommandId>, String> {
        let mut ids = Vec::new();
        for text in texts {
            let id = next_id();
            self.send(Command::new(id.clone(), steer(text)))?;
            ids.push(id);
        }
        Ok(ids)
    }

    /// Closes stdin, records what Claude still writes, and waits for it to exit.
    fn finish(mut self) -> Result<Option<NativeSessionId>, String> {
        self.stdin = None;
        while self.read()?.is_some() {}
        push(self.transcript, "eof", "true");
        self.adapter.finish_output(OutputStream::Stdout);
        self.drain()?;
        let status = self.child.wait().map_err(|err| err.to_string())?;
        if status.success() {
            Ok(self.switched.take())
        } else {
            Err(format!("claude exited with {status}"))
        }
    }
}

impl Drop for Recording<'_> {
    /// Ends a Claude process left running by an abandoned recording.
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn steer(text: &str) -> CommandBody {
    CommandBody::Steer {
        content: vec![ContentBlock::text(text)],
    }
}

fn withdraw(id: CommandId, steer: CommandId) -> Command {
    Command::new(id, CommandBody::WithdrawSteer { steer })
}

impl Answer {
    /// The commands that answer a request this way.
    fn commands(&self, request_id: &RequestId) -> Vec<CommandBody> {
        let request_id = request_id.clone();
        match *self {
            Self::Approval(option, message) => vec![CommandBody::AnswerApproval {
                request_id,
                option_id: OptionId::new(option),
                message: message.map(str::to_owned),
            }],
            Self::Question(answers) => vec![CommandBody::AnswerQuestion {
                request_id,
                answers: answers
                    .iter()
                    .enumerate()
                    .map(|(index, (selected, text))| QuestionAnswer {
                        question_id: QuestionId::new((index + 1).to_string()),
                        selected: selected.iter().copied().map(OptionId::new).collect(),
                        text: text.map(str::to_owned),
                    })
                    .collect(),
            }],
            Self::Message(text) => {
                vec![CommandBody::DismissQuestion { request_id }, steer(text)]
            }
            Self::Interrupt => vec![CommandBody::Interrupt],
        }
    }
}

pub(crate) fn push(transcript: &mut String, kind: &str, value: &str) {
    transcript.push_str(&format!("{{\"{kind}\":{value}}}\n"));
}

/// Whether an environment variable describes a Claude session, rather than the user's login
/// or configuration.
fn is_from_a_parent_session(name: &str) -> bool {
    const KEPT: &[&str] = &[
        "CLAUDE_CONFIG_DIR",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
    ];
    name.starts_with("CLAUDE") && !KEPT.contains(&name)
}

/// The directory name Claude keeps a working directory's sessions under.
fn project_dir_name(path: &str) -> String {
    path.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

fn claude_config_dir() -> Option<PathBuf> {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|home| home.join(".claude")))
}

/// Deletes the sessions the recording left in Claude's storage.
fn forget_sessions(work: &Path) {
    if let (Some(config), Some(work)) = (claude_config_dir(), work.to_str()) {
        // The working directory's name is unique to this recording, and so is this one.
        let _ = std::fs::remove_dir_all(config.join("projects").join(project_dir_name(work)));
    }
}

/// The environment variables that could appear on the wire, which is JSON: the UTF-8 ones.
pub(crate) fn environment() -> impl Iterator<Item = (String, String)> {
    std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
}

/// What this machine would put on the wire: the working directory, the user's home and
/// configuration directories, and the secrets in `environment`.
pub fn literals(
    work: &Path,
    home: Option<&Path>,
    config: Option<&Path>,
    environment: impl IntoIterator<Item = (String, String)>,
) -> Vec<Literal> {
    let mut literals = Vec::new();
    let mut add = |private: String, placeholder: &str, is_path: bool| {
        literals.push(Literal {
            private,
            placeholder: placeholder.to_owned(),
            is_path,
        });
    };
    let paths = [
        (Some(work), "/work"),
        (home, "/home/user"),
        (config, "/home/user/.claude"),
    ];
    for (path, placeholder) in paths {
        let Some(path) = path.and_then(Path::to_str) else {
            continue;
        };
        add(path.to_owned(), placeholder, true);
        // The dashed name of a top-level directory such as `/root` is an everyday word.
        if path.matches('/').count() > 1 {
            let placeholder = project_dir_name(placeholder);
            add(project_dir_name(path), &placeholder, true);
        }
    }
    for (name, value) in environment {
        let secret = name
            .split('_')
            .any(|word| ["APIKEY", "KEY", "PASSWORD", "SECRET", "TOKEN"].contains(&word));
        if secret && value.len() >= 8 {
            add(value, "<secret>", false);
        } else if ["ANTHROPIC_BASE_URL", "GOOGLE_GEMINI_BASE_URL"].contains(&name.as_str())
            && !value.is_empty()
        {
            add(value, "https://api.example.com", false);
        }
    }
    literals
}

/// Writes the Harness events of the new recording beside it, through `name`, the test in
/// `tests/<test>.rs` that pins them.
pub fn pin_events(root: &Path, test: &str, name: &str, recording: &str) -> Result<(), String> {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    let status = Process::new(cargo)
        .args(["test", "--locked", "-p", "stead-harness", "--test", test])
        .args(["--", "--exact", name])
        .env("UPDATE_HARNESS_EVENTS", recording)
        .current_dir(root)
        .status()
        .map_err(|err| format!("cargo test: {err}"))?;
    if !status.success() {
        return Err(format!("reading back {recording} failed"));
    }
    println!("Review the diff of the recording and its events before committing.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use stead_harness::capabilities::{HarnessVersion, TestedVersionRange};

    use super::{check_claude_version, literals};
    use crate::scrub::transcript;

    fn scrubbed(text: &str, environment: &[(&str, &str)]) -> String {
        let environment = environment
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()));
        let literals = literals(
            Path::new("/tmp/rec-1/work"),
            Some(Path::new("/root")),
            Some(Path::new("/srv/acme/ann/claude")),
            environment,
        );
        let line = format!("{{\"stdout\":\"{text}\"}}\n");
        let scrubbed = transcript(&line, &literals).unwrap();
        scrubbed["{\"stdout\":\"".len()..scrubbed.len() - "\"}\n".len()].to_owned()
    }

    #[test]
    fn a_custom_config_directory_is_replaced() {
        assert_eq!(
            scrubbed(
                "/srv/acme/ann/claude/output-styles -srv-acme-ann-claude",
                &[]
            ),
            "/home/user/.claude/output-styles -home-user--claude"
        );
    }

    #[test]
    fn a_top_level_home_leaves_words_that_hold_its_name_alone() {
        assert_eq!(
            scrubbed("sudo-rootless /rootfs chroot-root /root/x", &[]),
            "sudo-rootless /rootfs chroot-root /home/user/x"
        );
    }

    #[test]
    fn only_variables_named_as_secrets_are_redacted() {
        let environment = [
            ("MONKEY", "assistant"),
            ("KEYBOARD_LAYOUT", "colemak-dh"),
            ("GITLAB_TOKEN", "opaque-value"),
        ];
        assert_eq!(
            scrubbed("assistant colemak-dh opaque-value", &environment),
            "assistant colemak-dh <secret>"
        );
    }

    #[test]
    fn claude_version_outside_the_tested_range_is_refused() {
        let tested =
            TestedVersionRange::bounded(HarnessVersion::new(1, 0, 1), HarnessVersion::new(1, 0, 3))
                .unwrap();

        for inside in ["1.0.1", "1.0.2", "1.0.3"] {
            assert_eq!(check_claude_version(inside, &tested, "streaming"), Ok(()));
        }

        for outside in ["1.0.0", "1.0.4"] {
            let err = check_claude_version(outside, &tested, "streaming").unwrap_err();
            assert!(err.contains(outside), "{err}");
            assert!(err.contains("1.0.1 to 1.0.3"), "{err}");
            assert!(
                err.contains(
                    "cargo xtask record-harness \
                     --bin \"$(mise where aqua:anthropics/claude-code@1.0.3)/claude\" \
                     claude streaming"
                ),
                "{err}"
            );
            assert!(!err.contains("PATH="), "{err}");
            assert!(
                err.contains("mise install aqua:anthropics/claude-code@1.0.3"),
                "{err}"
            );
            assert!(err.contains("tested_versions"), "{err}");
            assert!(err.contains("re-record every scenario"), "{err}");
        }
    }

    #[test]
    fn harness_version_invokes_an_explicit_path_even_when_path_holds_another_binary() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("stead-xtask-ver-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        // `sh` is already on PATH and does not report 2.1.348 for `--version`.
        let fake_sh = dir.join("sh");
        std::fs::write(
            &fake_sh,
            "#!/bin/sh\n[ \"$1\" = \"--version\" ] && echo \"2.1.348 (Claude Code)\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_sh, std::fs::Permissions::from_mode(0o755)).unwrap();

        let version = super::harness_version(&fake_sh);
        let missing = dir.join("missing");
        let missing_err = super::harness_version(&missing).unwrap_err();
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(version, Ok("2.1.348".to_owned()));
        assert!(
            missing_err.contains(&missing.display().to_string()),
            "{missing_err}"
        );
    }

    #[test]
    fn resolve_bin_anchors_relative_paths_with_separators_only() {
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(
            super::resolve_bin(Path::new("claude")).unwrap(),
            Path::new("claude")
        );
        assert_eq!(
            super::resolve_bin(Path::new("/opt/claude/bin/claude")).unwrap(),
            Path::new("/opt/claude/bin/claude")
        );
        assert_eq!(
            super::resolve_bin(Path::new("./bin/claude")).unwrap(),
            cwd.join("bin/claude")
        );
    }
}
