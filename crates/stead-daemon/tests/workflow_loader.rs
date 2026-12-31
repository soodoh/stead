//! The workflows folder of a real Steady, type-checked by the pinned `tsc`: what it loads, what it
//! refuses and says in Needs you, and what it writes for editors.

mod common;
#[path = "common/workflow_host.rs"]
mod workflow_host;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use common::{Home, wait_for, write_script};
use serde_json::{Value, json};
use stead_daemon::database::{environment_index, workflows};
use stead_daemon::needs_you;
use stead_daemon::serve::{Options, RunningSteady};
use stead_engine::{Engine, NewRun, RunId, RunState, TimerTarget, load_folder};
use workflow_host::{SqliteHost, drive_until_call_timer};

/// The `tsc` that `bun install` put in the repository. It is the program itself, which needs no
/// Node, as in a release.
fn pinned_tsc() -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let typescript = fs::canonicalize(root.join("node_modules/typescript"))
        .expect("`bun install` has installed TypeScript");
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        os => os,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        arch => arch,
    };
    let tsc = typescript.with_file_name(format!("@typescript/typescript-{os}-{arch}/lib/tsc"));
    assert!(tsc.is_file(), "there is no {}", tsc.display());
    tsc
}

/// Makes a `tsc` at `path` that runs the pinned one.
fn install_tsc(path: &Path) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    write_script(path, &format!("exec '{}' \"$@\"", pinned_tsc().display()));
}

/// A home whose Steady finds the pinned `tsc` on PATH.
fn home() -> Home {
    let home = Home::new();
    install_tsc(&home.root().join("tsc"));
    home
}

fn folder(home: &Home) -> PathBuf {
    home.paths().config.join("workflows")
}

/// Makes `source` the workflows folder's file at `path`, in one step.
fn write(home: &Home, path: &str, source: &str) {
    let path = folder(home).join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let unfinished = path.with_extension("unfinished");
    fs::write(&unfinished, source).unwrap();
    fs::rename(unfinished, path).unwrap();
}

/// A Workflow called `name` that returns `result`, which has to be a number.
fn returning(name: &str, result: &str) -> String {
    format!(
        "import {{ s, workflow }} from \"stead\";\n\
         export default workflow(\"{name}\", {{ returns: s.number() }}, async () => {result});\n"
    )
}

/// The names of the active Workflows.
fn active(steady: &RunningSteady) -> Vec<String> {
    let definitions = steady.database().read(workflows::definitions).unwrap();
    definitions
        .into_iter()
        .map(|registered| registered.definition.name)
        .collect()
}

fn wait_for_active(steady: &RunningSteady, names: &[&str]) {
    wait_for(&format!("the Workflows {names:?}"), || {
        (active(steady) == names).then_some(())
    });
}

/// The load error in Needs you, as clients get it.
fn load_error(steady: &RunningSteady) -> Option<Value> {
    let (_, records) = steady.database().read(environment_index::snapshot).unwrap();
    records
        .into_iter()
        .filter(|record| record.kind == needs_you::RECORD_KIND)
        .map(|record| record.value)
        .find(|value| value["kind"] == "workflow_load_error")
}

/// Waits for a load error whose summary has `text` in it.
fn wait_for_load_error(steady: &RunningSteady, text: &str) -> Value {
    wait_for(&format!("a load error with `{text}`"), || {
        load_error(steady).filter(|error| error["summary"].as_str().unwrap().contains(text))
    })
}

fn wait_for_no_load_error(steady: &RunningSteady) {
    wait_for("the end of the load error", || {
        load_error(steady).is_none().then_some(())
    });
}

/// What the pinned `tsc` says of the workflows folder when an editor's settings are used.
fn check_as_an_editor(home: &Home) -> String {
    let output = Command::new(pinned_tsc())
        .args(["--pretty", "false", "--project"])
        .arg(folder(home))
        .current_dir(fs::canonicalize(folder(home)).unwrap())
        .output()
        .unwrap();
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn workflows_that_type_check_become_active_at_start_and_when_the_folder_changes() {
    let home = home();
    write(&home, "_lib/one.ts", "export const one: number = 1;\n");
    write(
        &home,
        "first.ts",
        &format!(
            "import {{ one }} from \"./_lib/one.ts\";\n{}",
            returning("first", "one")
        ),
    );
    let steady = home.start(home.options());
    wait_for_active(&steady, &["first"]);

    write(&home, "second.ts", &returning("second", "2"));
    wait_for_active(&steady, &["first", "second"]);

    // An imported file is part of the version too.
    write(&home, "_lib/one.ts", "export const one: number = 11;\n");
    wait_for("the new version of the import", || {
        let entries = steady.database().read(workflows::loaded_entries).unwrap();
        (entries[0].sources["_lib/one.ts"] == "export const one: number = 11;\n").then_some(())
    });
    assert_eq!(load_error(&steady), None);
}

#[test]
fn a_type_error_refuses_every_change_until_it_is_mended_and_needs_you_says_where_it_is() {
    let home = home();
    write(&home, "good.ts", &returning("good", "1"));
    write(&home, "other.ts", &returning("other", "1"));
    let steady = home.start(home.options());
    wait_for_active(&steady, &["good", "other"]);
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();
    let error_of_client = || {
        let (_, records) = client.environment_index(index)?;
        let mut items = records
            .of_kind(needs_you::RECORD_KIND)
            .map(|(_, item)| item);
        Some(
            items
                .find(|item| item["kind"] == "workflow_load_error")
                .cloned(),
        )
    };

    write(&home, "other.ts", &returning("other", "\"one\""));
    let error = wait_for_load_error(&steady, "TS2322");
    let got = wait_for("the load error at the client", || error_of_client()?);
    assert_eq!(got, error);
    let file = folder(&home).join("other.ts");
    assert_eq!(error["file"], json!(file));
    assert_eq!(error["line"], 2);
    assert_eq!(error["errors"][0]["file"], "other.ts");
    assert_eq!(error["errors"][0]["line"], 2);
    assert!(error["errors"][0]["column"].is_u64(), "{error}");
    let message = error["errors"][0]["message"].as_str().unwrap();
    assert!(message.contains("'string' is not assignable"), "{message}");

    // What is good waits for the rest to be, and the error follows the folder.
    write(&home, "good.ts", &returning("better", "2"));
    write(&home, "added.ts", "export default missing;\n");
    wait_for_load_error(&steady, "added.ts:1:16: TS2304");
    assert_eq!(active(&steady), ["good", "other"]);

    fs::remove_file(folder(&home).join("added.ts")).unwrap();
    write(&home, "other.ts", &returning("other", "1"));
    wait_for_active(&steady, &["better", "other"]);
    wait_for_no_load_error(&steady);
    wait_for("the end of the load error at the client", || {
        error_of_client()?.is_none().then_some(())
    });
}

#[test]
fn a_workflow_that_type_checks_but_cannot_be_evaluated_is_refused_too() {
    let home = home();
    write(&home, "good.ts", &returning("good", "1"));
    let steady = home.start(home.options());
    wait_for_active(&steady, &["good"]);

    let throws = format!(
        "{}\nthrow new Error(\"too early\");\n",
        returning("bad", "1")
    );
    write(&home, "bad.ts", &throws);
    let error = wait_for_load_error(&steady, "too early");
    assert_eq!(error["file"], json!(folder(&home).join("bad.ts")));
    assert_eq!(error["line"], 4);

    write(&home, "bad.ts", &returning("good", "2"));
    wait_for_load_error(&steady, "duplicate workflow name 'good'");
    assert_eq!(active(&steady), ["good"]);

    write(&home, "bad.ts", &returning("bad", "1"));
    wait_for_active(&steady, &["bad", "good"]);
    wait_for_no_load_error(&steady);
}

#[test]
fn an_error_thrown_outside_the_users_code_is_placed_where_the_users_code_led_to_it() {
    let home = home();
    write(&home, "bad.ts", &returning("good", "1"));
    let steady = home.start(home.options());
    wait_for_active(&steady, &["good"]);

    let unnamed = "import { workflow } from \"stead\";\n\
                   \n\
                   export default workflow(\"\", {}, async () => {});\n";
    let too_late = "import { daily, workflow } from \"stead\";\n\
                    export default workflow(\"late\", {\n\
                        triggers: [\n\
                            daily(\"25:00\"),\n\
                        ],\n\
                    }, async () => {});\n";
    let early = "import { step } from \"stead\"; \
                 await step(\"early\", { returns: s.number() }, async () => 1);";
    let after = |line: &str| format!("{}{line}\n", returning("good", "1"));
    for (source, text, line) in [
        (unnamed, "name", 3),
        (too_late, "HH:MM", 4),
        (&after(early), "outside a Run", 3),
        (&after("JSON.parse(\"{\");"), "JSON", 3),
        (&after("eval(\"{\");"), "unexpected token", 3),
        (&after("eval(\"throw new Error('inside')\");"), "inside", 3),
    ] {
        write(&home, "bad.ts", source);
        let error = wait_for_load_error(&steady, text);
        assert_eq!(
            error["file"],
            json!(folder(&home).join("bad.ts")),
            "{error}"
        );
        assert_eq!(error["line"], line, "{error}");
        assert_eq!(error["errors"][0]["file"], "bad.ts", "{error}");
        assert_eq!(error["errors"][0]["line"], line, "{error}");
    }

    // Nothing says which file an `import()` in an `eval` is from.
    let hidden = after("await eval(\"import('./missing.ts')\");");
    write(&home, "bad.ts", &hidden);
    let error = wait_for_load_error(&steady, "missing.ts");
    assert_eq!(error["file"], json!(folder(&home)), "{error}");
    assert_eq!(error["errors"][0].get("file"), None, "{error}");
}

#[test]
fn a_restart_keeps_the_last_good_workflows_and_the_error_of_a_folder_that_is_still_broken() {
    let home = home();
    write(&home, "good.ts", &returning("good", "1"));
    let steady = home.start(home.options());
    wait_for_active(&steady, &["good"]);
    write(&home, "good.ts", &returning("good", "\"one\""));
    wait_for_load_error(&steady, "good.ts:2");
    drop(steady);

    write(&home, "good.ts", &returning("good", "true"));
    let steady = home.start(home.options());
    wait_for_load_error(&steady, "'boolean' is not assignable");
    assert_eq!(active(&steady), ["good"]);
    drop(steady);

    write(&home, "good.ts", &returning("mended", "1"));
    let steady = home.start(home.options());
    wait_for_active(&steady, &["mended"]);
    wait_for_no_load_error(&steady);
}

#[tokio::test]
async fn a_removed_workflow_stops_its_triggers_and_its_run_goes_on_with_its_own_sources() {
    let home = home();
    write(&home, "kept.ts", &returning("kept", "1"));
    write(&home, "_lib/answer.ts", "export const answer = 42;\n");
    write(
        &home,
        "napper.ts",
        "import { every, s, sleep, workflow } from \"stead\";\n\
         import { answer } from \"./_lib/answer.ts\";\n\
         export default workflow(\n\
             \"napper\",\n\
             { returns: s.number(), triggers: [every(\"1h\")] },\n\
             async () => {\n\
                 await sleep(\"nap\", \"5m\");\n\
                 return answer;\n\
             },\n\
         );\n",
    );
    let steady = home.start(home.options());
    wait_for_active(&steady, &["kept", "napper"]);

    let loaded = load_folder(folder(&home)).await.unwrap();
    let database = Arc::clone(steady.database());
    let now = home.now().unix_millis();
    let host = Rc::new(SqliteHost::new(database, now, loaded));
    let engine = Engine::new(Rc::clone(&host));
    let id = RunId::new("nap-1");
    let run = NewRun {
        id: id.clone(),
        workflow: "napper".to_owned(),
        key: None,
        payload: Value::Null,
        subject: None,
    };
    engine.start(run).await.unwrap();
    drive_until_call_timer(&host, &engine, &id, "nap").await;
    engine.sync_triggers(true).await.unwrap();
    let triggered = || {
        let timers = steady
            .database()
            .read(|connection| workflows::due_timers(connection, i64::MAX))
            .unwrap();
        let is_trigger = |target: &TimerTarget| matches!(target, TimerTarget::Trigger { .. });
        timers.iter().any(|timer| is_trigger(&timer.target))
    };
    assert!(triggered());

    fs::remove_file(folder(&home).join("napper.ts")).unwrap();
    fs::remove_dir_all(folder(&home).join("_lib")).unwrap();
    wait_for_active(&steady, &["kept"]);
    assert!(!triggered());
    assert_eq!(load_error(&steady), None);

    let newest = load_folder(folder(&home)).await.unwrap();
    *host.workflows.borrow_mut() = Arc::new(newest);
    host.advance(Duration::from_hours(2));
    assert_eq!(engine.fire_due_triggers(true).await.unwrap(), []);
    // A fresh engine has nothing of the Run but what the database kept.
    let engine = Engine::new(Rc::clone(&host));
    assert_eq!(engine.drive(&id).await, Ok(RunState::Completed));
    let run = steady
        .database()
        .read(|connection| workflows::run(connection, &id))
        .unwrap()
        .unwrap();
    assert_eq!(run.result, Some(json!(42)));
}

#[test]
fn editors_get_the_types_and_settings_and_lost_or_stale_ones_come_back() {
    let home = home();
    let steady = home.start(home.options());
    let types = folder(&home).join(".stead/stead.d.ts");
    let config = folder(&home).join("tsconfig.json");
    write(&home, "first.ts", &returning("first", "1"));
    wait_for_active(&steady, &["first"]);
    let shipped = include_str!("../../../packages/workflow/src/stead.d.ts");
    assert_eq!(fs::read_to_string(&types).unwrap(), shipped);
    let written = fs::read_to_string(&config).unwrap();
    assert_eq!(check_as_an_editor(&home), "");

    // An editor checks every file, also those that no Workflow imports, which Steady leaves alone.
    write(
        &home,
        "_lib/draft.ts",
        "export const draft: number = \"\";\n",
    );
    write(&home, "first.test.ts", "import \"stead/test\";\n");
    write(&home, "second.ts", &returning("second", "2"));
    wait_for_active(&steady, &["first", "second"]);
    assert_eq!(load_error(&steady), None);
    let found = check_as_an_editor(&home);
    assert!(found.contains("draft.ts(1,14): error TS2322"), "{found}");

    fs::remove_dir_all(types.parent().unwrap()).unwrap();
    fs::write(&config, "{}").unwrap();
    wait_for("the files for editors", || {
        let is_back = fs::read_to_string(&types).ok()? == shipped;
        (is_back && fs::read_to_string(&config).ok()? == written).then_some(())
    });
}

#[test]
fn steady_makes_no_folder_and_without_one_there_are_no_workflows() {
    let home = home();
    write(&home, "first.ts", &returning("first", "1"));
    let steady = home.start(home.options());
    wait_for_active(&steady, &["first"]);

    fs::remove_dir_all(folder(&home)).unwrap();
    wait_for_active(&steady, &[]);
    assert_eq!(load_error(&steady), None);
    assert!(!folder(&home).exists());

    // A folder that somebody links there later is found, and so is a change behind the link.
    let elsewhere = home.root().join("dotfiles");
    fs::create_dir(&elsewhere).unwrap();
    fs::write(elsewhere.join("linked.ts"), returning("linked", "1")).unwrap();
    std::os::unix::fs::symlink(&elsewhere, folder(&home)).unwrap();
    wait_for_active(&steady, &["linked"]);
    fs::write(elsewhere.join("linked.ts"), returning("changed", "1")).unwrap();
    wait_for_active(&steady, &["changed"]);
}

#[test]
fn the_type_check_can_be_turned_off_and_on_again() {
    let home = home();
    home.configure("[workflows]\ntypecheck = false\n");
    write(&home, "sloppy.ts", &returning("sloppy", "\"one\""));
    let steady = home.start(home.options());
    wait_for_active(&steady, &["sloppy"]);
    assert_eq!(load_error(&steady), None);

    home.configure("[workflows]\ntypecheck = true\n");
    wait_for_load_error(&steady, "sloppy.ts:2");
    assert_eq!(active(&steady), ["sloppy"]);
}

/// Makes a program at `path` that says its `name` instead of checking anything.
fn install_failing_tsc(path: &Path, name: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    write_script(path, &format!("echo 'error {name}'; exit 1"));
}

#[test]
fn tsc_comes_from_the_settings_then_from_the_release_and_then_from_path() {
    let home = Home::new();
    let release = home.root().join("release");
    let options = || Options {
        steady_binary: release.join("bin/steady"),
        ..home.options()
    };
    let libexec = release.join("libexec/stead");
    let named = home.root().join("named/tsc");
    install_failing_tsc(&named, "from the settings");
    install_failing_tsc(&libexec.join("tsc"), "from the release");
    install_failing_tsc(&home.root().join("tsc"), "from PATH");
    write(&home, "first.ts", &returning("first", "1"));
    let setting = format!("[workflows]\ntsc = \"{}\"\n", named.display());
    home.configure(&setting);

    let steady = home.start(options());
    wait_for_load_error(&steady, "from the settings");
    home.configure("");
    wait_for_load_error(&steady, "from the release");
    fs::remove_file(libexec.join("tsc")).unwrap();
    steady.workflows().reload();
    wait_for_load_error(&steady, "from PATH");
    fs::remove_file(home.root().join("tsc")).unwrap();
    steady.workflows().reload();
    wait_for_load_error(&steady, "there is no `tsc`");
    // One that is named has to be there, even if there is another.
    install_tsc(&libexec.join("tsc"));
    fs::remove_file(&named).unwrap();
    home.configure(&setting);
    wait_for_load_error(&steady, "which `workflows.tsc` names");
    assert_eq!(active(&steady), [""; 0]);

    home.configure("");
    wait_for_active(&steady, &["first"]);
    wait_for_no_load_error(&steady);
    drop(steady);

    // The types come from the release as well.
    let types = include_str!("../../../packages/workflow/src/stead.d.ts");
    let newer = types.replace(
        "declare module \"stead\" {",
        "declare module \"stead\" {\n\texport const newer: number;",
    );
    assert_ne!(newer, types);
    fs::write(libexec.join("stead.d.ts"), &newer).unwrap();
    write(
        &home,
        "first.ts",
        &format!(
            "import type {{ newer }} from \"stead\";\nexport type N = typeof newer;\n{}",
            returning("newer", "1")
        ),
    );
    let steady = home.start(options());
    wait_for_active(&steady, &["newer"]);
    let written = fs::read_to_string(folder(&home).join(".stead/stead.d.ts")).unwrap();
    assert_eq!(written, newer);
}

#[test]
fn a_type_check_that_could_not_run_is_tried_again_by_itself() {
    let home = Home::new();
    write(&home, "first.ts", &returning("first", "1"));
    let steady = home.start(home.options());
    wait_for_load_error(&steady, "there is no `tsc`");

    install_tsc(&home.root().join("tsc"));
    wait_for_active(&steady, &["first"]);
    wait_for_no_load_error(&steady);
}

#[test]
fn an_editor_file_that_cannot_be_written_does_not_keep_the_other_one_from_it() {
    let home = home();
    write(&home, ".stead", "not a directory");
    let steady = home.start(home.options());
    write(&home, "first.ts", &returning("first", "1"));
    wait_for_active(&steady, &["first"]);
    assert!(folder(&home).join("tsconfig.json").is_file());
}

#[test]
fn what_other_programs_leave_in_the_folder_does_not_refuse_the_workflows() {
    let home = home();
    // An editor's lock is a link to nowhere. A directory is where a file for editors goes.
    fs::create_dir_all(folder(&home).join("tsconfig.json")).unwrap();
    let lock = folder(&home).join(".#first.ts");
    std::os::unix::fs::symlink("somebody@somewhere.1", lock).unwrap();
    write(&home, "first.ts", &returning("first", "1"));
    let steady = home.start(home.options());
    wait_for_active(&steady, &["first"]);
    assert_eq!(load_error(&steady), None);
}

#[test]
fn what_is_named_like_declarations_but_is_no_file_does_not_refuse_the_workflows() {
    let home = home();
    write(&home, "_lib/one.ts", "export const one = 1;\n");
    write(&home, "globals.d.ts", "declare const fromGlobals: 7;\n");
    let link = |target: &str, name: &str| {
        std::os::unix::fs::symlink(target, folder(&home).join(name)).unwrap();
    };
    link("missing.d.ts", "dangling.d.ts");
    link("_lib", "directory.d.ts");
    let pipe = folder(&home).join("pipe.d.ts");
    assert!(Command::new("mkfifo").arg(pipe).status().unwrap().success());
    // The declarations that are a file still count.
    let checked = format!(
        "{}export type Seven = typeof fromGlobals;\n",
        returning("first", "1")
    );
    write(&home, "first.ts", &checked);
    let steady = home.start(home.options());
    wait_for_active(&steady, &["first"]);
    assert_eq!(load_error(&steady), None);
}

/// macOS has no such names.
#[cfg(target_os = "linux")]
#[test]
fn a_path_that_is_not_utf_8_is_a_load_error_that_ends_with_it() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let home = home();
    write(&home, "first.ts", &returning("first", "1"));
    let steady = home.start(home.options());
    wait_for_active(&steady, &["first"]);

    let lib = folder(&home).join("_lib");
    fs::create_dir(&lib).unwrap();
    let declarations = lib.join(OsStr::from_bytes(b"bad\xff.d.ts"));
    fs::write(&declarations, "").unwrap();
    wait_for_load_error(&steady, "non-UTF-8 path in workflows folder");
    fs::remove_file(&declarations).unwrap();
    wait_for_no_load_error(&steady);

    // The folder itself can have such a name behind a link.
    let elsewhere = home.root().join(OsStr::from_bytes(b"dotfiles\xff"));
    fs::rename(folder(&home), &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, folder(&home)).unwrap();
    steady.workflows().reload();
    wait_for_load_error(&steady, "a workflows folder with a non-UTF-8 path");
    fs::remove_file(folder(&home)).unwrap();
    fs::rename(&elsewhere, folder(&home)).unwrap();
    steady.workflows().reload();
    wait_for_active(&steady, &["first"]);
    wait_for_no_load_error(&steady);
}

#[test]
fn a_link_that_leads_to_another_directory_of_the_folder_is_a_change() {
    let home = home();
    let lib = folder(&home).join("lib");
    write(&home, "_lib-a/name.ts", "export const name = \"a\";\n");
    write(&home, "_lib-b/name.ts", "export const name = \"b\";\n");
    std::os::unix::fs::symlink("_lib-a", &lib).unwrap();
    let named = "import { workflow } from \"stead\";\n\
                 import { name } from \"./lib/name.ts\";\n\
                 export default workflow(name, {}, async () => {});\n";
    write(&home, "named.ts", named);
    let steady = home.start(home.options());
    wait_for_active(&steady, &["a"]);

    fs::remove_file(&lib).unwrap();
    std::os::unix::fs::symlink("_lib-b", &lib).unwrap();
    wait_for_active(&steady, &["b"]);
}

#[test]
fn a_reload_is_done_although_nothing_changed() {
    let home = Home::new();
    write(&home, "first.ts", &returning("first", "1"));
    let steady = home.start(home.options());
    wait_for_load_error(&steady, "there is no `tsc`");

    install_tsc(&home.root().join("tsc"));
    steady.workflows().reload();
    wait_for_active(&steady, &["first"]);
    wait_for_no_load_error(&steady);
}

#[test]
fn a_workflow_that_never_finishes_evaluating_is_refused() {
    let home = home();
    let endless = format!("{}\nfor (;;) {{}}\n", returning("endless", "1"));
    write(&home, "endless.ts", &endless);
    let steady = home.start(home.options());
    let error = wait_for_load_error(&steady, "took longer than");
    assert_eq!(error["file"], json!(folder(&home).join("endless.ts")));

    let stuck = format!(
        "{}\nawait new Promise(() => {{}});\n",
        returning("stuck", "1")
    );
    write(&home, "endless.ts", &stuck);
    wait_for_load_error(&steady, "never settles");

    write(&home, "endless.ts", &returning("finite", "1"));
    wait_for_active(&steady, &["finite"]);
}
