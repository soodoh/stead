//! The `stead project` commands as processes, against a scripted fake Steady.

mod common;

use std::process::{Command, Output};

use common::{FakeSteady, Scratch};
use serde_json::{Value, json};
use stead_cli::build;
use stead_protocol::project::{
    Project, ProjectId, ProjectTrust, ProjectTrustDecision, ProjectTrustSource,
};
use stead_protocol::request::{ErrorCode, Outcome, RequestBody, RequestError, ResponseBody};

struct World {
    steady: FakeSteady,
    scratch: Scratch,
}

impl World {
    fn new(name: &str) -> Self {
        let scratch = Scratch::new(name);
        let steady = FakeSteady::listen(scratch.socket(), build::current());
        Self { steady, scratch }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_stead"));
        command
            .args(args)
            .env("STEAD_HOME", self.scratch.home())
            .env_remove("STEAD_THREAD")
            .env_remove("STEAD_PROJECT")
            .current_dir(&self.scratch.root);
        command
    }

    fn stead(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn bodies(&self) -> Vec<RequestBody> {
        self.steady
            .requests()
            .into_iter()
            .map(|req| req.body)
            .collect()
    }
}

fn project(id: &str, path: &str, title: Option<&str>, missing: bool) -> Project {
    Project {
        id: ProjectId::new(id),
        path: path.to_owned(),
        title: title.map(str::to_owned),
        found_by_root: false,
        missing,
        remote_url: None,
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[track_caller]
fn assert_exit(output: &Output, code: i32) {
    assert_eq!(
        output.status.code(),
        Some(code),
        "stdout: {}\nstderr: {}",
        stdout(output),
        stderr(output)
    );
}

fn json_of(output: &Output) -> Value {
    serde_json::from_str(&stdout(output)).unwrap()
}

#[test]
fn list_add_clone_rename_move_remove_and_delete() {
    let world = World::new("project-cli");
    let here = world.scratch.root.canonicalize().unwrap();
    let here = here.to_str().unwrap();

    world.steady.respond_with(|body, _| match body {
        RequestBody::ProjectList => Some(Outcome::Result(ResponseBody::ProjectList {
            projects: vec![
                project("p1", "/one", Some("One"), false),
                project("p2", "/two", None, true),
            ],
        })),
        RequestBody::ProjectAdd { path, title } => {
            Some(Outcome::Result(ResponseBody::ProjectAdded {
                project: project("p3", path, title.as_deref(), false),
            }))
        }
        RequestBody::ProjectClone {
            destination, title, ..
        } => {
            let path = destination.as_deref().unwrap_or("/clones/repo");
            Some(Outcome::Result(ResponseBody::ProjectCloned {
                project: project("p4", path, title.as_deref(), false),
            }))
        }
        RequestBody::ProjectRename { project_id, title } => {
            Some(Outcome::Result(ResponseBody::ProjectRenamed {
                project: project(project_id.as_str(), "/one", title.as_deref(), false),
            }))
        }
        RequestBody::ProjectMove { project_id, path } => {
            Some(Outcome::Result(ResponseBody::ProjectMoved {
                project: project(project_id.as_str(), path, Some("Renamed"), false),
            }))
        }
        RequestBody::ProjectRemove { force, .. } => {
            if !force {
                return Some(Outcome::Error(RequestError {
                    code: ErrorCode::ProjectHasThreads,
                    message: "the Project still has Threads; pass force to remove it".to_owned(),
                    details: None,
                }));
            }
            Some(Outcome::Result(ResponseBody::ProjectRemoved))
        }
        RequestBody::ProjectDelete { confirm, .. } => {
            assert!(confirm);
            Some(Outcome::Result(ResponseBody::ProjectDeleted {
                deleted_threads: 3,
            }))
        }
        _ => None,
    });

    let out = world.stead(&["project", "list"]);
    assert_exit(&out, 0);
    assert_eq!(stdout(&out), "p1  /one  One\np2  /two  [missing]\n");

    let out = world.stead(&["project", "list", "--json"]);
    assert_exit(&out, 0);
    assert_eq!(json_of(&out).as_array().unwrap().len(), 2);

    let out = world.stead(&["project", "list", "--quiet"]);
    assert_exit(&out, 0);
    assert_eq!(stdout(&out), "p1\np2\n");

    // Relative paths are made absolute before sending.
    let out = world.stead(&["project", "add", "repo", "--title", "Added", "--json"]);
    assert_exit(&out, 0);
    assert_eq!(json_of(&out)["path"], format!("{here}/repo"));

    let out = world.stead(&["project", "clone", "soodoh/stead", "clones/stead", "--json"]);
    assert_exit(&out, 0);
    assert_eq!(json_of(&out)["path"], format!("{here}/clones/stead"));

    // Rename, move, remove and delete default to $STEAD_PROJECT.
    let out = world
        .command(&["project", "rename", "Renamed", "--json"])
        .env("STEAD_PROJECT", "p1")
        .output()
        .unwrap();
    assert_exit(&out, 0);
    assert_eq!(json_of(&out)["title"], "Renamed");

    let out = world
        .command(&["project", "move", "moved", "--json"])
        .env("STEAD_PROJECT", "p1")
        .output()
        .unwrap();
    assert_exit(&out, 0);
    assert_eq!(json_of(&out)["path"], format!("{here}/moved"));

    let out = world
        .command(&["project", "remove"])
        .env("STEAD_PROJECT", "p1")
        .output()
        .unwrap();
    assert_exit(&out, 2);
    assert!(stderr(&out).contains("Threads"), "{}", stderr(&out));

    let out = world
        .command(&["project", "remove", "--force", "--json"])
        .env("STEAD_PROJECT", "p1")
        .output()
        .unwrap();
    assert_exit(&out, 0);
    assert_eq!(
        json_of(&out),
        json!({ "project_id": "p1", "removed": true })
    );

    // Delete without --yes refuses before sending any request.
    let before = world.bodies().len();
    let out = world
        .command(&["project", "delete"])
        .env("STEAD_PROJECT", "p1")
        .output()
        .unwrap();
    assert_exit(&out, 2);
    assert!(stderr(&out).contains("--yes"), "{}", stderr(&out));
    assert_eq!(world.bodies().len(), before);

    let out = world
        .command(&["project", "delete", "--yes", "--json"])
        .env("STEAD_PROJECT", "p1")
        .output()
        .unwrap();
    assert_exit(&out, 0);
    assert_eq!(
        json_of(&out),
        json!({
            "project_id": "p1",
            "deleted": true,
            "deleted_threads": 3,
        })
    );

    let out = world
        .command(&["project", "delete", "--project", "p2", "--yes"])
        .env("STEAD_PROJECT", "p1")
        .output()
        .unwrap();
    assert_exit(&out, 0);
    assert_eq!(stdout(&out), "deleted (3 threads)\n");

    assert_eq!(
        world.bodies().last().unwrap(),
        &RequestBody::ProjectDelete {
            project_id: ProjectId::new("p2"),
            confirm: true,
        }
    );
}

#[test]
fn trust_shows_sets_and_clears_project_trust() {
    let world = World::new("project-trust-cli");

    world.steady.respond_with(|body, _| match body {
        RequestBody::ProjectTrust { project_id } => {
            let trust = match project_id.as_str() {
                "p-undecided" => ProjectTrust {
                    project_id: project_id.clone(),
                    decision: None,
                    source: None,
                    stored: None,
                    pi_trust_file: None,
                },
                "p-pi" => ProjectTrust {
                    project_id: project_id.clone(),
                    decision: Some(ProjectTrustDecision::Untrusted),
                    source: Some(ProjectTrustSource::PiTrustFile),
                    stored: None,
                    pi_trust_file: Some(ProjectTrustDecision::Untrusted),
                },
                _ => ProjectTrust {
                    project_id: project_id.clone(),
                    decision: Some(ProjectTrustDecision::Trusted),
                    source: Some(ProjectTrustSource::Stead),
                    stored: Some(ProjectTrustDecision::Trusted),
                    pi_trust_file: Some(ProjectTrustDecision::Untrusted),
                },
            };
            Some(Outcome::Result(ResponseBody::ProjectTrust { trust }))
        }
        RequestBody::ProjectSetTrust {
            project_id,
            decision,
        } => {
            let (effective, source) = match decision {
                Some(d) => (Some(*d), Some(ProjectTrustSource::Stead)),
                None => (None, None),
            };
            Some(Outcome::Result(ResponseBody::ProjectTrustSet {
                trust: ProjectTrust {
                    project_id: project_id.clone(),
                    decision: effective,
                    source,
                    stored: *decision,
                    pi_trust_file: None,
                },
            }))
        }
        _ => None,
    });

    // Show undecided, pi trust.json, and Stead override.
    let out = world.stead(&["project", "trust", "--project", "p-undecided"]);
    assert_exit(&out, 0);
    assert_eq!(stdout(&out), "undecided\n");

    let out = world.stead(&["project", "trust", "--project", "p-pi"]);
    assert_exit(&out, 0);
    assert_eq!(stdout(&out), "untrusted (pi trust.json)\n");

    let out = world.stead(&["project", "trust", "--project", "p-pi", "--quiet"]);
    assert_exit(&out, 0);
    assert_eq!(stdout(&out), "untrusted\n");

    let out = world
        .command(&["project", "trust", "--json"])
        .env("STEAD_PROJECT", "p-stead")
        .output()
        .unwrap();
    assert_exit(&out, 0);
    assert_eq!(
        json_of(&out),
        json!({
            "project_id": "p-stead",
            "decision": "trusted",
            "source": "stead",
            "stored": "trusted",
            "pi_trust_file": "untrusted",
        })
    );

    // Set trusted, untrusted (via alias), and clear (via alias).
    let out = world
        .command(&["project", "trust", "trusted"])
        .env("STEAD_PROJECT", "p1")
        .output()
        .unwrap();
    assert_exit(&out, 0);
    assert_eq!(stdout(&out), "trusted (stead)\n");

    let out = world
        .command(&["project", "trust", "no", "--quiet"])
        .env("STEAD_PROJECT", "p1")
        .output()
        .unwrap();
    assert_exit(&out, 0);
    assert_eq!(stdout(&out), "untrusted\n");

    let out = world
        .command(&["project", "trust", "reset", "--json"])
        .env("STEAD_PROJECT", "p1")
        .output()
        .unwrap();
    assert_exit(&out, 0);
    assert_eq!(json_of(&out), json!({ "project_id": "p1" }));

    let set_bodies: Vec<RequestBody> = world
        .bodies()
        .into_iter()
        .filter(|body| matches!(body, RequestBody::ProjectSetTrust { .. }))
        .collect();
    assert_eq!(
        set_bodies,
        vec![
            RequestBody::ProjectSetTrust {
                project_id: ProjectId::new("p1"),
                decision: Some(ProjectTrustDecision::Trusted),
            },
            RequestBody::ProjectSetTrust {
                project_id: ProjectId::new("p1"),
                decision: Some(ProjectTrustDecision::Untrusted),
            },
            RequestBody::ProjectSetTrust {
                project_id: ProjectId::new("p1"),
                decision: None,
            },
        ]
    );
}
