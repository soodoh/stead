# agy session fixtures

`<version>/home/` is an agy data directory (`~/.gemini/antigravity-cli`) as that version leaves
it. The conversations are made up, but their layout, record fields, message wording and database
schemas are copied from real ones.

- `brain/<id>/.system_generated/logs/transcript_full.jsonl` is used as it is.
- `<name>.sql` holds what agy keeps in `<name>.db`. The tests build the databases in WAL mode.

`<version>/<conversation>.events.jsonl` pins the Harness events the reader returns.

| Conversation | What it shows                                                                                        |
| ------------ | ---------------------------------------------------------------------------------------------------- |
| `…0001`      | A background task, a Subagent, a step missing from the transcript, a failed and a canceled tool call |
| `…0002`      | The Subagent that `…0001` started                                                                    |
| `…0003`      | A Fork of `…0001` at step 9                                                                          |
| `…0004`      | A conversation without a transcript                                                                  |

# agy ACP wire fixtures

`1.6.4/` holds scrubbed `agy acp` JSON-RPC transcripts recorded offline against a local fake Gemini
SSE server with no account or credentials. `1.6.4/<scenario>.events.jsonl` pins the events
[`AgyAdapter`](../../src/agy/adapter.rs) emits when replaying each transcript.

| Scenario    | What it shows                                                                                                    |
| ----------- | ---------------------------------------------------------------------------------------------------------------- |
| `approvals` | Supervised `run_command` calls: first allowed once, second denied                                                |
| `fork`      | Latest-Turn `session/fork` in a second process                                                                   |
| `questions` | 11-question `ask_question` `elicitation/create` form with lexically ordered `qN`/`qN_other` fields               |
| `steer`     | Second `session/prompt` sent during a running command, returning early `end_turn` for the first prompt           |
| `streaming` | Two Turns with reasoning, text, `run_command` approval, and per-Turn `turnUsage` counts                          |
| `subagents` | Starting, messaging and stopping Subagents, one of them after it was killed                                      |
| `wake`      | Promptless wake after a daemon finishes, emitting `agent_thought_chunk`/`agent_message_chunk` and `usage_update` |

`1.6.4/home/` holds the transcript that agy wrote for the session of `subagents`. Its ids are numbered
on their own, because the scrubber numbers each file by itself.

`1.6.4/models.txt` holds the piped stdout of `agy models` from `agy` 1.6.4, used by the model-list
probe parser tests.
