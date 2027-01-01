//! `stead-fake-harness` as pi.

use std::fs;
use std::path::{Path, PathBuf};

use stead_fake_harness::Scenario;

use super::claude::{read_complete_stdin_log, says};
use super::{Home, sh_log_launch, write_script};

/// `stead-fake-harness` as the `pi` that Steady runs, noting each launch.
pub struct FakePi {
    dir: PathBuf,
}

impl FakePi {
    /// Installs it on `home`, with `scenario` for every process launched from here on.
    pub fn install(home: &Home, scenario: &Scenario) -> Self {
        let steady = Path::new(env!("CARGO_BIN_EXE_steady"));
        let binary = steady.with_file_name("stead-fake-harness");
        assert!(
            binary.is_file(),
            "`stead-fake-harness` is not built; run with \
             `mise run test -- -p stead-daemon [--test <name>]`"
        );
        let dir = home.claude().with_file_name("fake-pi");
        fs::create_dir_all(&dir).unwrap();
        let log_launch = sh_log_launch("$PPID", &format!("{}/launches", dir.display()));
        write_script(
            &home.claude().with_file_name("pi"),
            &format!(
                r#"env > "{dir}/env"
{log_launch}
exec "{binary}" --scenario "{dir}/scenario.json" --stdin-log "{dir}/stdin.jsonl" "$@""#,
                dir = dir.display(),
                binary = binary.display(),
            ),
        );
        let pi = Self { dir };
        pi.script(scenario);
        pi
    }

    /// Changes the scenario for every process launched from here on.
    pub fn script(&self, scenario: &Scenario) {
        let mut scenario = scenario.clone();
        if scenario.state_file.is_none() {
            scenario.state_file = Some(self.dir.join("state.json"));
        }
        scenario
            .write_to_file(&self.dir.join("scenario.json"))
            .unwrap();
    }

    /// The pid of the holder and the arguments of each launch.
    pub fn launches(&self) -> Vec<(i32, String)> {
        let launches = fs::read_to_string(self.dir.join("launches")).unwrap_or_default();
        launches
            .lines()
            .map(|line| {
                let (pid, args) = line.split_once(' ').unwrap();
                (pid.parse().unwrap(), args.to_owned())
            })
            .collect()
    }

    /// A variable of the environment that the last launch had.
    pub fn env(&self, name: &str) -> Option<String> {
        let env = fs::read_to_string(self.dir.join("env")).unwrap();
        let mut values = env
            .lines()
            .filter_map(|line| line.strip_prefix(name)?.strip_prefix('='));
        values.next().map(str::to_owned)
    }

    /// Whether it has been sent anything with `text` in it, which can be asked while it is
    /// still noting that.
    pub fn was_sent(&self, text: &str) -> bool {
        fs::read_to_string(self.dir.join("stdin.jsonl")).is_ok_and(|log| log.contains(text))
    }

    /// The text of each prompt it was sent, over all its processes, the refused ones too.
    ///
    /// Waits until the stdin log has at least one whole line and ends with a newline before
    /// parsing it. It doesn't wait for messages that haven't been sent yet.
    pub fn prompts(&self) -> Vec<String> {
        let entries = read_complete_stdin_log(&self.dir.join("stdin.jsonl")).unwrap();
        entries
            .into_iter()
            .filter_map(|entry| entry.prompt_text)
            .collect()
    }
}

/// A pi that says one of these in each Turn.
pub fn pi_scenario(turns: &[&str]) -> Scenario {
    let mut scenario = Scenario::pi();
    for text in turns {
        scenario = scenario.with_turn(says(text));
    }
    scenario
}
