//! PROTOTYPE: the scripted Turns the conversation replays (soodoh/stead#445), and their clock.
//! Times are milliseconds on the script's clock; earlier Turns have negative times.

use crate::comp::{parse, Cells};
use std::collections::HashMap;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Tool {
    Run,
    Read,
    Search,
    Edit,
    Mcp,
    Web,
    Shell,
}

#[derive(Clone)]
pub enum K {
    User(Cells),
    Say(&'static str),
    Think(&'static str),
    Call { tool: Tool, arg: &'static str, meta: &'static str, out: Vec<&'static str>, ok: bool },
    Agent { name: &'static str, model: &'static str, result: &'static str, stopped: bool },
    Notice(&'static str),
}

#[derive(Clone)]
pub struct It {
    pub id: u32,
    pub parent: Option<u32>,
    pub s: f64,
    pub e: f64,
    pub k: K,
}

pub struct Turn {
    pub s: f64,
    pub e: f64,
    pub stopped: bool,
}

pub const RATES: [&str; 3] = ["normal", "slow", "bursts"];
/// (chunk in characters, milliseconds between chunks)
const RATE: [(usize, f64); 3] = [(28, 90.0), (6, 130.0), (420, 1300.0)];

#[derive(Default)]
pub struct Sim {
    pub items: Vec<It>,
    pub turns: Vec<Turn>,
    pub cues: Vec<(f64, &'static str)>,
    pub t: f64,
    pub end: f64,
    pub rate: usize,
    pub shown: HashMap<u32, f64>,
    next: u32,
}

struct B<'a> {
    s: &'a mut Sim,
    now: f64,
    parent: Option<u32>,
    last: f64,
}

impl B<'_> {
    fn add(&mut self, s: f64, e: f64, k: K) -> u32 {
        self.s.next += 1;
        self.s.items.push(It { id: self.s.next, parent: self.parent, s, e, k });
        self.last = self.last.max(e);
        self.s.next
    }
    fn user(&mut self, t: &str) {
        self.add(self.now, self.now, K::User(parse(t)));
        self.now += 900.0;
    }
    fn len(&self, t: &str) -> f64 {
        let (n, ms) = RATE[self.s.rate];
        t.chars().count().div_ceil(n) as f64 * ms
    }
    fn say(&mut self, t: &'static str) {
        let e = self.now + self.len(t);
        self.add(self.now, e, K::Say(t));
        self.now = e + 250.0;
    }
    fn think(&mut self, t: &'static str, secs: f64) {
        self.add(self.now, self.now + secs * 1e3, K::Think(t));
        self.now += secs * 1e3 + 100.0;
    }
    fn call(&mut self, tool: Tool, arg: &'static str, meta: &'static str, out: &'static str, ok: bool, secs: f64) {
        let out = if out.is_empty() { vec![] } else { out.split('\n').collect() };
        self.add(self.now, self.now + secs * 1e3, K::Call { tool, arg, meta, out, ok });
        self.now += secs * 1e3 + 120.0;
    }
    fn read(&mut self, p: &'static str) {
        self.call(Tool::Read, p, "", "use std::path::Path;\nuse tokio::sync::watch;\n\npub struct Worktrees {\n    root: PathBuf,\n    live: HashMap<ThreadId, Holder>,\n}", true, 0.35);
    }
    fn shell(&mut self, arg: &'static str, out: &'static str, secs: f64) {
        self.add(self.now, self.now + secs * 1e3, K::Call { tool: Tool::Shell, arg, meta: "", out: out.split('\n').collect(), ok: true });
        self.now += 400.0;
    }
    fn agent(&mut self, name: &'static str, model: &'static str, result: &'static str, f: impl FnOnce(&mut B)) {
        let id = self.add(self.now, self.now, K::Agent { name, model, result, stopped: false });
        let mut b = B { now: self.now + 500.0, last: self.now, parent: Some(id), s: self.s };
        f(&mut b);
        let e = b.now.max(b.last);
        self.s.items.iter_mut().find(|i| i.id == id).unwrap().e = e;
        self.last = self.last.max(e);
        self.now += 350.0;
    }
    fn join(&mut self) {
        self.now = self.now.max(self.last) + 300.0;
    }
    fn turn(&mut self, f: impl FnOnce(&mut B)) {
        let s = self.now;
        f(self);
        self.s.turns.push(Turn { s, e: self.now, stopped: false });
    }
}

const TESTS: &str = "   Compiling stead-holder v0.0.0\n   Compiling stead-daemon v0.0.0\n    Finished `test` profile in 6.12s\n    Starting 48 tests across 6 binaries\n        PASS [   0.021s] worktree::creates_under_root\n        PASS [   0.034s] worktree::names_are_unique\n        PASS [   0.118s] worktree::setup_command_runs\n        PASS [   0.230s] worktree::shared_by_two_threads\n        PASS [   0.411s] worktree::kept_while_dirty\n        PASS [   0.502s] holder::spool_flushes_on_exit\n        PASS [   0.734s] holder::survives_daemon_restart";
const TESTS_BAD: &str = "   Compiling stead-daemon v0.0.0\n    Finished `test` profile in 4.80s\n    Starting 48 tests across 6 binaries\n        PASS [   0.021s] worktree::creates_under_root\n        PASS [   0.118s] worktree::setup_command_runs\n        FAIL [   2.014s] worktree::archive_waits_for_holder\n  stderr: assertion failed: !path.exists()\n    left: \"wt/cleanup-race\" still on disk\n     Summary 48 tests run: 47 passed, 1 failed\nerror: test run failed";
const DIFF: &str = " pub async fn archive(&self, id: ThreadId) -> Result<()> {\n-    self.remove(&id).await?;\n+    let holder = self.live.get(&id).cloned();\n+    if let Some(h) = holder {\n+        h.wait_for_exit(EXIT_GRACE).await?;\n+    }\n+    self.remove(&id).await?;\n     self.log.push(Archived { id }).await\n }";
const THOUGHT: &str = "The archive path calls remove before the holder has gone. That would leave the directory busy. On Linux the unlink still succeeds, but the holder then writes its spool and recreates the parent directory. So the worktree looks like it survived, when it was really removed and made again. I should check whether anything else relies on the current order before changing it. The reaper sends an exit event on a watch channel, so waiting on that is better than sleeping.";

pub const SCENES: [&str; 4] = ["a whole Turn", "Markdown", "Subagents", "finished"];

fn history(b: &mut B) {
    b.turn(|b| {
        b.user("The worktree for an archived thread sometimes survives. Find out why.");
        b.say("I'll start with how Steady removes a worktree.");
        b.read("crates/stead-daemon/src/worktree.rs");
        b.read("crates/stead-daemon/src/threads/archive.rs");
        b.call(Tool::Search, "\"remove_worktree\" in crates/", "3 matches", "archive.rs:41\nworktree.rs:88\ntests/worktree.rs:12", true, 0.5);
        b.think("Three callers, and only the archive path skips the wait.", 6.0);
        b.call(Tool::Run, "git log --oneline -5 -- crates/stead-daemon/src/worktree.rs", "", "1c17752 feat(protocol): add the remaining Thread log item kinds\n85dd306 test(nextest): keep running after a failure", true, 0.8);
        b.say("Archiving removes the worktree **before the holder exits**. The holder then flushes its spool, which recreates the directory.\n\nTwo ways out:\n\n1. Wait for the holder's exit event, then remove.\n2. Remove, then sweep for leftovers.\n\nThe first is smaller and has no race left in it.");
    });
    b.now += 60_000.0;
    b.turn(|b| {
        b.user("Does anything else depend on that order?");
        b.call(Tool::Search, "\"Archived {\" in crates/", "7 matches", "threads.rs:210\nindex.rs:77", true, 0.6);
        b.call(Tool::Run, "cargo test -p stead-daemon archive", "exit 101", TESTS_BAD, false, 9.0);
        b.call(Tool::Run, "cargo test -p stead-daemon archive -- --test-threads=1", "", TESTS, true, 14.0);
        b.say("No. The index only reads the `Archived` record, and it's written last in both orders.");
    });
    b.now += 30_000.0;
}

fn whole(b: &mut B) {
    b.turn(|b| {
        b.user("Use $tdd to fix it in @crates/stead-daemon/src/database/threads.rs, and check nothing else races with the holder.");
        b.think(THOUGHT, 7.0);
        b.say("I'll write the failing test first, then make archiving wait for the holder.");
        b.read("crates/stead-daemon/src/worktree.rs");
        b.read("crates/stead-holder/src/exit.rs");
        b.read("crates/stead-daemon/tests/worktree.rs");
        b.call(Tool::Search, "\"wait_for_exit\" in crates/", "4 matches", "exit.rs:30\nexit.rs:58\nreaper.rs:19\ntests/holder.rs:102", true, 0.6);
        b.think("The fake holder can delay its exit. That makes the race certain instead of likely.", 3.5);
        b.call(Tool::Edit, "crates/stead-daemon/tests/worktree.rs", "+31 −0", "+#[tokio::test]\n+async fn archive_waits_for_holder() {\n+    let holder = FakeHolder::exits_after(ms(200));\n+    daemon.archive(id).await.unwrap();\n+    assert!(!path.exists());\n+}", true, 0.9);
        b.call(Tool::Run, "cargo nextest run -p stead-daemon worktree", "exit 100", TESTS_BAD, false, 8.0);
        b.say("The test fails the way the bug does: the directory comes back after the archive. Now the fix, while two agents look for the same mistake elsewhere.");
        b.agent("Explore: other callers that race the holder", "Haiku 5.5", "2 callers, both already wait", |b| {
            b.call(Tool::Search, "\"live.get(\" in crates/", "11 matches", "", true, 1.8);
            b.read("crates/stead-daemon/src/terminals.rs");
            b.think("Closing a Terminal goes through the reaper, so it is safe.", 3.0);
            b.agent("Check the reaper's ordering", "Haiku 5.5", "exit event is sent after the flush", |b| {
                b.read("crates/stead-daemon/src/reaper.rs");
                b.call(Tool::Run, "rg -n 'send_replace' crates/stead-holder", "", "exit.rs:61: tx.send_replace(Some(code));", true, 5.0);
            });
            b.join();
            b.read("crates/stead-daemon/src/handoff.rs");
            b.say("Two other callers touch a live holder. Both wait for its exit.");
        });
        b.agent("Review the exit grace period", "Sonnet 5.5", "5s matches the holder's own limit", |b| {
            b.read("docs/adr/0007-one-holder-process-per-terminal-and-harness-process.md");
            b.think("The ADR gives the holder five seconds to flush.", 5.0);
            b.call(Tool::Run, "rg -n 'EXIT_GRACE|FLUSH_LIMIT' crates", "", "holder/src/spool.rs:14: const FLUSH_LIMIT: Duration = secs(5);", true, 3.0);
            b.say("The holder flushes for at most 5s, so the same grace is right.");
        });
        b.call(Tool::Edit, "crates/stead-daemon/src/worktree.rs", "+22 −6", DIFF, true, 1.2);
        b.s.cues.push((b.now + 1500.0, "also log how long the wait took, at debug"));
        b.call(Tool::Run, "cargo nextest run -p stead-daemon worktree", "", TESTS, true, 10.0);
        b.join();
        b.call(Tool::Edit, "crates/stead-daemon/src/worktree.rs", "+3 −0", "+        let t = Instant::now();\n         h.wait_for_exit(EXIT_GRACE).await?;\n+        debug!(waited = ?t.elapsed(), \"holder exited\");", true, 0.8);
        b.add(b.now, b.now, K::Notice("Claude is overloaded · retried after 2s"));
        b.now += 2000.0;
        b.call(Tool::Run, "mise run check", "", "[fmt] ok\n[clippy] Checking stead-daemon v0.0.0\n[clippy] ok\n[test] 212 tests run: 212 passed\n[docs] ok", true, 9.0);
        b.call(Tool::Mcp, "github · get_issue 41", "", "worktree survives archive (open)", true, 1.2);
        b.say("Fixed. Archiving a Thread now waits for its holder to exit before removing the worktree.\n\n- **The race:** the holder flushed its spool after the removal, which recreated the directory.\n- **The fix:** `archive` waits on the holder's exit event, for up to 5s, in `worktree.rs`.\n- **The test:** `archive_waits_for_holder` failed before the change and passes now.\n- The wait is logged at `debug`, as you asked.\n\n```rust\nif let Some(h) = holder {\n    h.wait_for_exit(EXIT_GRACE).await?;\n}\nself.remove(&id).await?;\n```\n\nBoth agents found nothing else that races. `mise run check` passes.");
    });
}

const MD: &str = "## What changed\n\nArchiving is now **ordered**: the holder exits, *then* the worktree goes. See [ADR 0007](https://github.com/soodoh/stead/blob/main/docs/adr/0007.md) for why each holder is its own process, and `worktree.rs` for the change.\n\n1. The daemon marks the Thread as archiving.\n2. It waits on the holder's exit event, which the reaper sends after the last flush, so nothing can write into the directory afterwards.\n3. It removes the worktree.\n   - once more on `EBUSY`\n   - never by force\n\n```rust\npub async fn archive(&self, id: ThreadId) -> Result<()> {\n    // the holder may still be flushing its spool\n    if let Some(h) = self.live.get(&id).cloned() {\n        h.wait_for_exit(EXIT_GRACE).await?;\n    }\n    self.remove(&id).await?;\n    self.log.push(Archived { id, at: Utc::now(), reason: ArchiveReason::Requested }).await\n}\n```\n\n### How it compares\n\n| Approach | Race left | Extra time | Notes |\n| --- | --- | --- | --- |\n| Wait for exit | none | up to 5s | Needs the exit event, which we already have |\n| Sweep afterwards | short | none | Leaves the directory visible until the next sweep |\n| Lock the directory | none | none | Deadlocked with the spool flush when I tried it |\n\n> A sweep would still be worth having for worktrees left by a crash.\n\n- [x] regression test\n- [x] `mise run check`\n- [ ] sweep on startup, as its own issue\n\nWant me to file the sweep?";

fn agents(b: &mut B) {
    b.turn(|b| {
        b.user("Review the branch from three angles, and keep the full test suite running while they work.");
        b.say("Starting the suite in the background and three reviewers.");
        b.shell("cargo nextest run --workspace", TESTS, 48.0);
        for (n, m, r, x) in [("Review: correctness", "Opus 5.5", "1 finding: missing timeout branch", 6.0), ("Review: tests", "Sonnet 5.5", "no findings", 3.0), ("Review: docs and naming", "Haiku 5.5", "2 nits", 1.5)] {
            b.agent(n, m, r, |b| {
                b.call(Tool::Run, "git diff main...HEAD", "", " 4 files changed, 58 insertions(+), 6 deletions(-)", true, 1.0);
                b.read("crates/stead-daemon/src/worktree.rs");
                b.think("The timeout returns an error, and the caller drops it. That would leave the Thread half archived.", x);
                if x > 5.0 {
                    b.agent("Reproduce the timeout", "Haiku 5.5", "reproduced", |b| {
                        b.call(Tool::Run, "cargo test holder_never_exits", "exit 101", TESTS_BAD, false, 7.0);
                        b.agent("Minimise the case", "Haiku 5.5", "12 lines", |b| b.call(Tool::Edit, "tests/min.rs", "+12 −0", "+// minimal", true, 5.0));
                        b.join();
                    });
                    b.join();
                }
                b.call(Tool::Run, "cargo clippy -p stead-daemon", "", "    Checking stead-daemon\n    Finished in 3.1s", true, x + 2.0);
                b.say("Done.");
            });
        }
        b.think("While they work I can check the changelog rule myself.", 3.0);
        b.read("AGENTS.md");
        b.now += 26_000.0;
        b.say("The reviewers are done. One real finding: when the holder never exits, `archive` returns an error and the Thread stays half archived. The full suite is still running in the background, and I'll look at it when it ends.");
    });
}

impl Sim {
    pub fn build(scene: usize, rate: usize) -> Sim {
        let mut s = Sim { rate, ..Default::default() };
        {
            let mut b = B { s: &mut s, now: 0.0, parent: None, last: f64::MIN };
            history(&mut b);
            let base = b.now;
            match scene {
                1 => b.turn(|b| {
                    b.user("Write up what changed.");
                    b.think("A summary, the code, and a comparison of the options.", 1.5);
                    b.say(MD);
                }),
                2 => agents(&mut b),
                _ => whole(&mut b),
            }
            let end = b.now.max(b.last);
            let t0 = if scene == 3 { end + 5000.0 } else { base };
            for i in &mut s.items {
                i.s -= t0;
                i.e -= t0;
            }
            for t in &mut s.turns {
                t.s -= t0;
                t.e -= t0;
            }
            s.cues.iter_mut().for_each(|c| c.0 -= t0);
            if scene == 3 {
                // the scripted steer was read before its Edit
                let at = s.items.iter().rfind(|i| matches!(i.k, K::Call { meta: "+3 −0", .. })).unwrap().s - 1.0;
                let c = s.cues.remove(0).1;
                s.insert_user(at, parse(c));
            }
            s.end = end - t0;
        }
        s.items.sort_by(|a, b| a.s.total_cmp(&b.s));
        s
    }

    fn insert_user(&mut self, at: f64, c: Cells) {
        self.next += 1;
        let i = self.items.partition_point(|x| x.s < at);
        self.items.insert(i, It { id: self.next, parent: None, s: at, e: at, k: K::User(c) });
    }

    pub fn get(&self, id: u32) -> Option<&It> {
        self.items.iter().find(|i| i.id == id)
    }
    /// The Turn running now.
    pub fn live(&self) -> Option<&Turn> {
        self.turns.iter().find(|x| x.s <= self.t && self.t < x.e)
    }
    pub fn turn_at(&self, t: f64) -> &Turn {
        self.turns.iter().rfind(|x| x.s <= t).unwrap_or(&self.turns[0])
    }

    /// Characters of a text item the harness has sent by now.
    fn arrived(&self, i: &It) -> usize {
        let (n, ms) = RATE[self.rate];
        match &i.k {
            K::Say(s) => (((self.t - i.s) / ms).max(0.0) as usize * n).min(s.chars().count()),
            K::Think(s) => ((self.t - i.s) / (i.e - i.s).max(1.0) * 1.1 * s.chars().count() as f64).max(0.0).min(s.chars().count() as f64) as usize,
            _ => 0,
        }
    }

    /// What's on screen of a text item: whole words only, so a word never jumps to the next
    /// line while it grows. The flag says it's all there.
    pub fn text(&self, i: &It) -> (String, bool) {
        let (K::Say(s) | K::Think(s)) = i.k else { return (String::new(), true) };
        let n = s.chars().count();
        let got = self.arrived(i);
        let mut k = self.shown.get(&i.id).map_or(got, |x| (*x as usize).min(got));
        if k >= n {
            return (s.into(), true);
        }
        let ch: Vec<char> = s.chars().collect();
        while k > 0 && !ch[k - 1].is_whitespace() {
            k -= 1;
        }
        (ch[..k].iter().collect(), false)
    }

    /// Advance the clock. Returns the scripted steers due, and whether text is being revealed.
    pub fn tick(&mut self, dt: f64, smooth: bool) -> (Vec<&'static str>, bool) {
        let t = self.t;
        self.t += dt;
        let due = self.cues.iter().filter(|c| c.0 > t && c.0 <= self.t).map(|c| c.1).collect();
        let mut busy = false;
        let live: Vec<(u32, usize, bool)> = self.items.iter().filter(|i| matches!(i.k, K::Say(_) | K::Think(_)) && i.s <= self.t && i.e + 3000.0 > self.t).map(|i| (i.id, self.arrived(i), self.t > i.e)).collect();
        for (id, got, over) in live {
            let x = self.shown.entry(id).or_insert(0.0);
            let left = got as f64 - *x;
            if smooth {
                // closes the gap in about half a second, faster once the message is complete
                let cps = (left / if over { 0.12 } else { 0.5 }).max(40.0);
                *x += (cps * dt / 1e3).min(left);
            } else {
                *x = got as f64;
            }
            busy |= left > 0.5 || !over;
        }
        (due, busy)
    }

    /// A main-flow item that began in the last `dt`: where a harness reads a steer.
    pub fn boundary(&self, dt: f64) -> Option<f64> {
        self.items.iter().find(|i| i.parent.is_none() && !matches!(i.k, K::User(_)) && i.s > self.t - dt && i.s <= self.t).map(|i| i.s)
    }
    pub fn read_steer(&mut self, at: f64, c: Cells) {
        self.insert_user(at - 0.5, c);
    }

    pub fn stop(&mut self) {
        let t = self.t;
        self.items.retain(|i| i.s <= t);
        for i in self.items.iter_mut().filter(|i| i.e > t) {
            i.e = t;
            match &mut i.k {
                K::Agent { stopped, .. } => *stopped = true,
                K::Call { ok, meta, .. } => (*ok, *meta) = (true, "stopped"),
                _ => {}
            }
        }
        for i in self.items.iter().filter(|i| i.e == t) {
            self.shown.remove(&i.id);
        }
        if let Some(x) = self.turns.iter_mut().find(|x| x.s <= t && t < x.e) {
            x.e = t;
            x.stopped = true;
        }
        self.cues.clear();
        self.end = t;
    }

    pub fn stop_one(&mut self, id: u32) {
        let t = self.t;
        let mut under = vec![id];
        for i in &self.items {
            if i.parent.is_some_and(|p| under.contains(&p)) {
                under.push(i.id);
            }
        }
        self.items.retain(|i| !(under.contains(&i.id) && i.s > t));
        for i in self.items.iter_mut().filter(|i| under.contains(&i.id) && i.e > t) {
            i.e = t;
            if let K::Agent { stopped, .. } = &mut i.k {
                *stopped = true;
            }
        }
    }

    /// A message sent while nothing runs starts a short Turn.
    pub fn new_turn(&mut self, c: Cells) {
        let from = self.items.len();
        let t = self.t;
        let mut b = B { s: self, now: t, parent: None, last: f64::MIN };
        b.turn(|b| {
            b.add(b.now, b.now, K::User(c));
            b.now += 700.0;
            b.think("A small follow-up. One look at the file, then the check.", 2.5);
            b.read("crates/stead-daemon/src/worktree.rs");
            b.call(Tool::Run, "cargo nextest run -p stead-daemon", "", TESTS, true, 6.0);
            b.say("Done, and the daemon's tests still pass.");
        });
        let end = b.now;
        self.items[from..].sort_by(|a, b| a.s.total_cmp(&b.s));
        self.items.sort_by(|a, b| a.s.total_cmp(&b.s));
        self.end = self.end.max(end);
    }
}
