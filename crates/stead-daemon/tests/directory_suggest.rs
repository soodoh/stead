//! `directory_suggest`: zoxide's git repositories on real temp directories, with a fake `zoxide`
//! on PATH, driven through `stead-client` against a real Steady.

mod common;

use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use common::{Home, outcome, write_script};
use stead_client::Client;
use stead_daemon::serve::RunningSteady;
use stead_daemon::session::SteadyRequests;
use stead_protocol::request::{Outcome, RequestBody, ResponseBody};

/// A git repository at `name` under the home, as its canonical path.
fn init(home: &Home, name: &str) -> String {
    let dir = home.root().join("repos").join(name);
    fs::create_dir_all(&dir).unwrap();
    git(&dir, &["init"]);
    canonical(&dir)
}

fn canonical(dir: &Path) -> String {
    fs::canonicalize(dir).unwrap().to_str().unwrap().to_owned()
}

fn git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?} failed: {output:?}");
}

/// Makes a fake `zoxide` on Steady's PATH that lists `directories` for `query -l`.
fn install_zoxide(home: &Home, directories: &[&str]) {
    let list = home.root().join("zoxide-list");
    let lines: String = directories.iter().map(|dir| format!("{dir}\n")).collect();
    fs::write(&list, lines).unwrap();
    write_script(
        &home.root().join("zoxide"),
        &format!(
            r#"[ "$1 $2" = "query -l" ] || exit 2
cat '{}'"#,
            list.display()
        ),
    );
}

fn start(home: &Home) -> (RunningSteady, Client) {
    let mut options = home.options();
    options.requests = Arc::new(SteadyRequests);
    let steady = home.start(options);
    let (client, _) = home.connect();
    (steady, client)
}

fn ask(client: &Client, body: RequestBody) -> Outcome {
    outcome(client, client.request(body))
}

fn suggest(client: &Client, query: Option<&str>, limit: Option<u32>) -> Vec<String> {
    let body = RequestBody::DirectorySuggest {
        query: query.map(str::to_owned),
        limit,
    };
    match ask(client, body) {
        Outcome::Result(ResponseBody::DirectorySuggestions { directories }) => directories,
        other => panic!("expected directory_suggestions, got {other:?}"),
    }
}

#[test]
fn suggests_zoxides_git_repositories_in_its_order_without_projects() {
    let home = Home::new();
    let added = init(&home, "added");
    let stead = init(&home, "stead");
    let blog = init(&home, "blog");
    install_zoxide(&home, &[&stead, &added, &blog]);
    let (_steady, client) = start(&home);
    let added_outcome = ask(
        &client,
        RequestBody::ProjectAdd {
            path: added,
            title: None,
        },
    );
    assert!(
        matches!(
            added_outcome,
            Outcome::Result(ResponseBody::ProjectAdded { .. })
        ),
        "{added_outcome:?}"
    );

    assert_eq!(suggest(&client, None, None), [stead, blog]);
}

#[test]
fn excludes_directories_without_a_git_directory_of_their_own() {
    let home = Home::new();
    let repo = init(&home, "repo");
    let repos = home.root().join("repos");

    let plain = repos.join("plain");
    fs::create_dir_all(&plain).unwrap();
    let inside = Path::new(&repo).join("src");
    fs::create_dir_all(&inside).unwrap();
    // A linked worktree or submodule has a `.git` file instead of a directory.
    let linked = repos.join("linked");
    fs::create_dir_all(&linked).unwrap();
    fs::write(linked.join(".git"), "gitdir: /elsewhere\n").unwrap();
    let gone = repos.join("gone");
    let alias = repos.join("alias");
    symlink(&repo, &alias).unwrap();

    install_zoxide(
        &home,
        &[
            &canonical(&plain),
            &canonical(&inside),
            &canonical(&linked),
            gone.to_str().unwrap(),
            "relative/path",
            // The same repository under a symlink and its own path is suggested once.
            alias.to_str().unwrap(),
            &repo,
        ],
    );
    let (_steady, client) = start(&home);

    assert_eq!(suggest(&client, None, None), [repo]);
}

#[test]
fn query_ranks_matches_and_limit_caps_them() {
    let home = Home::new();
    let scattered = init(&home, "s-t-d");
    let blog = init(&home, "blog");
    let nested = init(&home, "std/notes");
    let stdlib = init(&home, "Stdlib");
    install_zoxide(&home, &[&scattered, &blog, &nested, &stdlib]);
    let (_steady, client) = start(&home);

    // A name with the query in one piece, then a path with it, then a name with its letters in
    // order.
    assert_eq!(
        suggest(&client, Some("std"), None),
        [stdlib.clone(), nested, scattered.clone()]
    );
    assert_eq!(suggest(&client, Some("std"), Some(1)), [stdlib]);
    assert_eq!(suggest(&client, None, Some(2)), [scattered, blog]);
    assert!(suggest(&client, Some("nothing-like-it"), None).is_empty());
}

#[test]
fn without_zoxide_on_path_there_are_no_suggestions() {
    let home = Home::new();
    init(&home, "stead");
    let (_steady, client) = start(&home);

    assert!(suggest(&client, None, None).is_empty());
}

#[test]
fn a_failing_zoxide_gives_no_suggestions() {
    let home = Home::new();
    let stead = init(&home, "stead");
    write_script(
        &home.root().join("zoxide"),
        &format!("printf '%s\\n' '{stead}'; echo 'database is corrupt' >&2; exit 1"),
    );
    let (_steady, client) = start(&home);

    assert!(suggest(&client, None, None).is_empty());
}
