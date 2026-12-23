# pi session fixtures

`home/` is a pi agent directory with the session files that pi 1.10.0 wrote, and
`get_entries.jsonl` holds what the same processes answered to `get_entries`. They are real
`pi --mode rpc` processes with the Stead pi extension, answered by a scripted model, then put
through the scrubber, which blanks their clocks.

`<session>.events.jsonl` pins the Harness events the reader returns. After a deliberate change to
them, rewrite them with `UPDATE_HARNESS_EVENTS=1` and review the diff.

| Session       | What it shows                                                    |
| ------------- | ---------------------------------------------------------------- |
| `pi-tools`    | Reasoning, two tool calls of which one fails, and a name         |
| `pi-branched` | A Rewind to the first answer, so the second Turn is on no branch |
| `pi-fork`     | A Fork of the whole of `pi-tools`                                |
