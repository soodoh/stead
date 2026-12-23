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
