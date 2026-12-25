//! Golden JSON for the Project requests: `project_list`, `project_resolve`, `project_add`,
//! `project_clone`, `project_rename`, `project_move`, `project_remove` and `project_delete`,
//! with their responses and errors.

use std::fmt::Debug;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use stead_protocol::project::{PROJECT_RECORD_KIND, Project, ProjectId};
use stead_protocol::request::{ErrorCode, RequestBody, ResponseBody};

const PROJECT_ID: &str = "01KCRT0000PROJECT000000001";

/// Asserts that `value` is exactly `golden` on the wire, both ways.
#[track_caller]
fn assert_golden<T: Serialize + DeserializeOwned + PartialEq + Debug>(value: T, golden: Value) {
    assert_eq!(serde_json::to_value(&value).unwrap(), golden);
    assert_eq!(serde_json::from_value::<T>(golden).unwrap(), value);
}

#[test]
fn project_record_kind_is_project() {
    assert_eq!(PROJECT_RECORD_KIND, "project");
}

#[test]
fn project_requests_serialize_in_wire_shape() {
    let project_id = ProjectId::new(PROJECT_ID);
    assert_golden(RequestBody::ProjectList, json!({ "type": "project_list" }));
    assert_golden(
        RequestBody::ProjectResolve {
            cwd: "/code/stead/crates".to_owned(),
        },
        json!({ "type": "project_resolve", "cwd": "/code/stead/crates" }),
    );
    assert_golden(
        RequestBody::ProjectAdd {
            path: "/code/stead".to_owned(),
            title: Some("Stead".to_owned()),
        },
        json!({ "type": "project_add", "path": "/code/stead", "title": "Stead" }),
    );
    assert_golden(
        RequestBody::ProjectAdd {
            path: "/code/stead".to_owned(),
            title: None,
        },
        json!({ "type": "project_add", "path": "/code/stead" }),
    );
    assert_golden(
        RequestBody::ProjectClone {
            source: "soodoh/stead".to_owned(),
            destination: None,
            title: None,
        },
        json!({ "type": "project_clone", "source": "soodoh/stead" }),
    );
    assert_golden(
        RequestBody::ProjectClone {
            source: "https://github.com/soodoh/stead.git".to_owned(),
            destination: Some("/code/stead".to_owned()),
            title: Some("Stead".to_owned()),
        },
        json!({
            "type": "project_clone",
            "source": "https://github.com/soodoh/stead.git",
            "destination": "/code/stead",
            "title": "Stead",
        }),
    );
    assert_golden(
        RequestBody::ProjectRename {
            project_id: project_id.clone(),
            title: Some("My Stead".to_owned()),
        },
        json!({ "type": "project_rename", "project_id": PROJECT_ID, "title": "My Stead" }),
    );
    assert_golden(
        RequestBody::ProjectRename {
            project_id: project_id.clone(),
            title: None,
        },
        json!({ "type": "project_rename", "project_id": PROJECT_ID }),
    );
    assert_golden(
        RequestBody::ProjectMove {
            project_id: project_id.clone(),
            path: "/work/stead".to_owned(),
        },
        json!({ "type": "project_move", "project_id": PROJECT_ID, "path": "/work/stead" }),
    );
    assert_golden(
        RequestBody::ProjectRemove {
            project_id: project_id.clone(),
            force: true,
        },
        json!({ "type": "project_remove", "project_id": PROJECT_ID, "force": true }),
    );
    // `force` defaults to false when omitted on the wire.
    assert_eq!(
        serde_json::from_value::<RequestBody>(json!({
            "type": "project_remove",
            "project_id": PROJECT_ID,
        }))
        .unwrap(),
        RequestBody::ProjectRemove {
            project_id: project_id.clone(),
            force: false,
        }
    );
    assert_golden(
        RequestBody::ProjectDelete {
            project_id,
            confirm: true,
        },
        json!({ "type": "project_delete", "project_id": PROJECT_ID, "confirm": true }),
    );
}

#[test]
fn only_project_list_and_resolve_are_plain_requests() {
    let project_id = ProjectId::new(PROJECT_ID);
    assert!(!RequestBody::ProjectList.mutates());
    assert!(
        !RequestBody::ProjectResolve {
            cwd: "/code/stead".to_owned(),
        }
        .mutates()
    );
    for body in [
        RequestBody::ProjectAdd {
            path: "/code/stead".to_owned(),
            title: None,
        },
        RequestBody::ProjectClone {
            source: "soodoh/stead".to_owned(),
            destination: None,
            title: None,
        },
        RequestBody::ProjectRename {
            project_id: project_id.clone(),
            title: Some("Stead".to_owned()),
        },
        RequestBody::ProjectMove {
            project_id: project_id.clone(),
            path: "/work/stead".to_owned(),
        },
        RequestBody::ProjectRemove {
            project_id: project_id.clone(),
            force: false,
        },
        RequestBody::ProjectDelete {
            project_id,
            confirm: true,
        },
    ] {
        assert!(body.mutates(), "{body:?}");
    }
}

#[test]
fn project_responses_carry_projects_and_deleted_thread_counts() {
    let full = Project {
        id: ProjectId::new(PROJECT_ID),
        path: "/code/stead".to_owned(),
        title: Some("Stead".to_owned()),
        found_by_root: true,
        missing: false,
        remote_url: Some("github.com/soodoh/stead".to_owned()),
    };
    let full_golden = json!({
        "id": PROJECT_ID,
        "path": "/code/stead",
        "title": "Stead",
        "found_by_root": true,
        "missing": false,
        "remote_url": "github.com/soodoh/stead",
    });
    let bare = Project {
        title: None,
        found_by_root: false,
        missing: true,
        remote_url: None,
        ..full.clone()
    };
    let bare_golden = json!({
        "id": PROJECT_ID,
        "path": "/code/stead",
        "found_by_root": false,
        "missing": true,
    });
    assert_golden(
        ResponseBody::ProjectList {
            projects: vec![full.clone(), bare.clone()],
        },
        json!({ "type": "project_list", "projects": [full_golden, bare_golden] }),
    );
    assert_golden(
        ResponseBody::ProjectResolved {
            project: Some(full.clone()),
        },
        json!({ "type": "project_resolved", "project": full_golden }),
    );
    assert_golden(
        ResponseBody::ProjectResolved { project: None },
        json!({ "type": "project_resolved" }),
    );
    assert_golden(
        ResponseBody::ProjectAdded {
            project: full.clone(),
        },
        json!({ "type": "project_added", "project": full_golden }),
    );
    assert_golden(
        ResponseBody::ProjectCloned {
            project: full.clone(),
        },
        json!({ "type": "project_cloned", "project": full_golden }),
    );
    assert_golden(
        ResponseBody::ProjectRenamed {
            project: full.clone(),
        },
        json!({ "type": "project_renamed", "project": full_golden }),
    );
    assert_golden(
        ResponseBody::ProjectMoved { project: full },
        json!({ "type": "project_moved", "project": full_golden }),
    );
    assert_golden(
        ResponseBody::ProjectRemoved,
        json!({ "type": "project_removed" }),
    );
    assert_golden(
        ResponseBody::ProjectDeleted { deleted_threads: 3 },
        json!({ "type": "project_deleted", "deleted_threads": 3 }),
    );
}

#[test]
fn a_refused_project_request_says_why() {
    for (code, name) in [
        (ErrorCode::UnknownProject, "unknown_project"),
        (ErrorCode::ProjectExists, "project_exists"),
        (ErrorCode::InvalidProjectPath, "invalid_project_path"),
        (ErrorCode::NotAGitRepository, "not_a_git_repository"),
        (ErrorCode::ProjectHasThreads, "project_has_threads"),
        (ErrorCode::ConfirmationRequired, "confirmation_required"),
        (ErrorCode::InvalidCloneSource, "invalid_clone_source"),
        (ErrorCode::CloneFailed, "clone_failed"),
    ] {
        assert_golden(code, json!(name));
    }
}
