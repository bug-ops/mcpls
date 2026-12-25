//! #889: `workspace/didChangeWatchedFiles` for changes made outside mcpls.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;

use crate::harness::{FakeServer, Mcp, Workspace, eventually, eventually_within};
use crate::support::edit_config;

const DID_CHANGE_WATCHED: &str = "workspace/didChangeWatchedFiles";
const CREATED: u64 = 1;
const CHANGED: u64 = 2;
const DELETED: u64 = 3;

/// Longer than the aggregation window and the sweep after a first registration.
const SETTLE: Duration = Duration::from_millis(1500);

/// Ceiling for a wait on the OS watcher, which can deliver minutes late (#1141).
const DELIVERY_CEILING: Duration = Duration::from_mins(3);

/// [`eventually`] for what the OS watcher has to deliver first.
fn delivered<T>(what: &str, probe: impl FnMut() -> Option<T>) -> T {
    eventually_within(DELIVERY_CEILING, what, probe)
}

/// A wait for what cannot be observed: the first sweep finishing, or an event that must not come.
fn settle() {
    std::thread::sleep(SETTLE);
}

fn registration(params: &Value) -> Value {
    json!({"id": 900, "method": "client/registerCapability", "params": params})
}

fn watching(glob: &Value) -> Value {
    json!({"on": {"initialized": [registration(&json!({"registrations": [{
        "id": "watch",
        "method": DID_CHANGE_WATCHED,
        "registerOptions": {"watchers": [{"globPattern": glob}]},
    }]}))]}})
}

/// Every reported `(uri, type)` at server `id`.
fn events(workspace: &Workspace, id: &str) -> Vec<(String, u64)> {
    workspace
        .received(id, DID_CHANGE_WATCHED)
        .iter()
        .flat_map(|message| {
            message["params"]["changes"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .map(|change| {
            (
                change["uri"].as_str().expect("uri").to_owned(),
                change["type"].as_u64().expect("type"),
            )
        })
        .collect()
}

fn kinds_of(workspace: &Workspace, name: &str) -> Vec<u64> {
    let uri = workspace.uri(name);
    events(workspace, "fake")
        .into_iter()
        .filter(|(reported, _)| *reported == uri)
        .map(|(_, kind)| kind)
        .collect()
}

fn wait_event(workspace: &Workspace, name: &str, kinds: &[u64]) {
    delivered(&format!("an event {kinds:?} for {name}"), || {
        kinds_of(workspace, name)
            .iter()
            .any(|kind| kinds.contains(kind))
            .then_some(())
    });
}

/// Blocks until changes are being reported, then lets the first sweep pass.
fn wait_watching(workspace: &Workspace) {
    let mut probe = 0;
    delivered("a probe change to be reported", || {
        workspace.write(&format!("probe{probe}.fk"), "probe\n");
        probe += 1;
        events(workspace, "fake")
            .iter()
            .any(|(uri, _)| uri.contains("/probe"))
            .then_some(())
    });
    settle();
}

fn start(glob: &Value, prepare: impl FnOnce(&Workspace)) -> (Workspace, Mcp, PathBuf) {
    let workspace = Workspace::new(&[FakeServer::new(watching(glob))]);
    let file = workspace.write("a.fk", "zeta\n");
    prepare(&workspace);
    let mut mcp = workspace.start();
    mcp.wait_ready(&file);
    wait_watching(&workspace);
    (workspace, mcp, file)
}

fn dir(path: &Path) {
    std::fs::create_dir_all(path).expect("directory");
}

/// macOS may report a creation as a change and the reverse.
const fn swappable(kind: u64) -> &'static [u64] {
    if cfg!(target_os = "macos") {
        &[CREATED, CHANGED]
    } else if kind == CREATED {
        &[CREATED]
    } else {
        &[CHANGED]
    }
}

#[test]
fn test_created_changed_and_deleted_files_are_reported_to_the_registering_server() {
    let (workspace, _mcp, _file) = start(&json!("**/*.fk"), |_| {});

    let path = workspace.write("new.fk", "one\n");
    wait_event(&workspace, "new.fk", swappable(CREATED));
    let mut revision = 0;
    delivered("the modification to be reported", || {
        revision += 1;
        std::fs::write(&path, format!("one {revision}\n")).expect("modify");
        kinds_of(&workspace, "new.fk")
            .iter()
            .any(|kind| swappable(CHANGED).contains(kind))
            .then_some(())
    });
    std::fs::remove_file(&path).expect("delete");
    wait_event(&workspace, "new.fk", &[DELETED]);
}

#[test]
fn test_a_moved_directory_deletes_the_old_files_and_creates_the_new_ones() {
    let (workspace, _mcp, _file) = start(&json!({"baseUri": "$ROOT", "pattern": "**/*"}), |_| {});
    dir(&workspace.root.join("old"));
    workspace.write("old/x.fk", "x\n");
    wait_event(&workspace, "old/x.fk", &[CREATED, CHANGED]);

    std::fs::rename(workspace.root.join("old"), workspace.root.join("moved")).expect("move");

    wait_event(&workspace, "old", &[DELETED]);
    wait_event(&workspace, "old/x.fk", &[DELETED]);
    wait_event(&workspace, "moved/x.fk", &[CREATED]);
}

#[test]
fn test_skipped_directories_symlinks_and_package_contents_are_not_reported() {
    let outside = TempDir::new().expect("outside dir");
    let (workspace, _mcp, _file) = start(&json!("**/*"), |workspace| {
        dir(&workspace.root.join(".git"));
        dir(&workspace.root.join("node_modules"));
    });

    workspace.write(".git/index.fk", "x\n");
    dir(&workspace.root.join("node_modules/pkg"));
    workspace.write("node_modules/pkg/index.fk", "x\n");
    std::fs::write(outside.path().join("secret.fk"), "x\n").expect("outside file");
    // Creating a symlink needs a privilege on Windows.
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        outside.path().join("secret.fk"),
        workspace.root.join("link.fk"),
    )
    .expect("symlink");
    settle();
    workspace.write("last.fk", "x\n");
    wait_event(&workspace, "last.fk", &[CREATED, CHANGED]);
    wait_event(&workspace, "node_modules/pkg", &[CREATED, CHANGED]);

    let unwanted: Vec<_> = events(&workspace, "fake")
        .into_iter()
        .filter(|(uri, _)| {
            ["/.git", "/pkg/", "link.fk", "secret.fk"]
                .iter()
                .any(|part| uri.contains(part))
        })
        .collect();
    assert_eq!(unwanted.len(), 0, "{unwanted:?}");
}

#[test]
fn test_only_matching_files_reach_only_the_registering_server() {
    let workspace = Workspace::new(&[
        FakeServer::new(watching(&json!("**/*.fk"))),
        FakeServer {
            id: "silent",
            extension: "sl",
            script: json!({}),
        },
    ]);
    let file = workspace.write("a.fk", "zeta\n");
    let silent = workspace.write("a.sl", "zeta\n");
    let mut mcp = workspace.start();
    mcp.wait_ready(&file);
    mcp.wait_ready(&silent);
    wait_watching(&workspace);

    workspace.write("other.txt", "x\n");
    workspace.write("other.sl", "x\n");
    settle();
    workspace.write("last.fk", "x\n");
    wait_event(&workspace, "last.fk", &[CREATED, CHANGED]);

    assert_eq!(kinds_of(&workspace, "other.txt").len(), 0);
    assert_eq!(kinds_of(&workspace, "other.sl").len(), 0);
    assert_eq!(workspace.received("silent", DID_CHANGE_WATCHED).len(), 0);
}

/// Position in the server's log of the first message `matches` accepts, from `skip`.
fn position(workspace: &Workspace, skip: usize, matches: impl Fn(&Value) -> bool) -> Option<usize> {
    workspace
        .log("fake")
        .iter()
        .enumerate()
        .skip(skip)
        .find_map(|(index, message)| matches(message).then_some(index))
}

fn reports(message: &Value, uri: &str, kind: u64) -> bool {
    message["method"] == DID_CHANGE_WATCHED
        && message["params"]["changes"]
            .as_array()
            .is_some_and(|changes| {
                changes
                    .iter()
                    .any(|change| change["uri"] == uri && change["type"] == kind)
            })
}

fn about(message: &Value, method: &str, uri: &str) -> bool {
    message["method"] == method && message["params"]["textDocument"]["uri"] == uri
}

#[test]
fn test_open_documents_are_synced_before_their_change_is_reported() {
    let (workspace, mut mcp, _file) = start(&json!("**/*.fk"), |_| {});
    let open = workspace.write("b.fk", "one\n");
    wait_event(&workspace, "b.fk", &[CREATED, CHANGED]);
    mcp.ok("get_document_symbols", &json!({"file_path": open}));
    settle();
    let uri = workspace.uri("b.fk");

    let before_change = workspace.log("fake").len();
    std::fs::write(&open, "one two\n").expect("modify");
    let reported = delivered("the change to be reported", || {
        position(&workspace, before_change, |message| {
            reports(message, &uri, CHANGED)
        })
    });
    let synced = position(&workspace, before_change, |message| {
        about(message, "textDocument/didChange", &uri)
    });
    assert!(
        synced.is_some_and(|synced| synced < reported),
        "{synced:?} {reported:?}"
    );

    let before_delete = workspace.log("fake").len();
    std::fs::remove_file(&open).expect("delete");
    wait_event(&workspace, "b.fk", &[DELETED]);
    let closed = position(&workspace, before_delete, |message| {
        about(message, "textDocument/didClose", &uri)
    });
    let reported = position(&workspace, before_delete, |message| {
        reports(message, &uri, DELETED)
    });
    assert!(
        closed.is_some() && closed < reported,
        "{closed:?} {reported:?}"
    );
}

/// Attempts at a change that the request has to flush.
const FLUSH_ATTEMPTS: usize = 5;

/// How long a change is given to reach mcpls: a tree that stays busy holds it
/// back for 1 s (FR-030), so only a flush sends it this soon.
const EVENT_ALLOWANCE: Duration = Duration::from_millis(500);

/// The ordering holds for an event the OS delivered before the request and a
/// flush done within its budget (FR-028). A loaded machine promises neither,
/// so one attempt in several has to show it.
#[test]
fn test_a_change_made_before_a_request_is_reported_before_that_request() {
    let (workspace, mut mcp, file) = start(&json!("**/*.fk"), |_| {});

    let missed = std::thread::scope(|scope| {
        let (busy, stopped) = mpsc::channel::<()>();
        let tree = &workspace;
        // Keeps the quiet time from running out; ends when `busy` is dropped.
        scope.spawn(move || {
            let mut write = 0_usize;
            while stopped.recv_timeout(Duration::from_millis(20)) == Err(RecvTimeoutError::Timeout)
            {
                tree.write(&format!("busy{}.fk", write % 8), &format!("{write}\n"));
                write += 1;
            }
        });

        let mut missed = Vec::new();
        for attempt in 0..FLUSH_ATTEMPTS {
            let name = format!("fresh{attempt}.fk");
            // Right after a notification the next one is furthest away.
            let sent = workspace.received("fake", DID_CHANGE_WATCHED).len();
            delivered("a busy window to be sent", || {
                (workspace.received("fake", DID_CHANGE_WATCHED).len() > sent).then_some(())
            });
            let before = workspace.log("fake").len();
            workspace.write(&name, "x\n");
            std::thread::sleep(EVENT_ALLOWANCE);
            mcp.ok(
                "get_references",
                &json!({"file_path": file, "line": 1, "character": 1}),
            );

            let uri = workspace.uri(&name);
            let requested = position(&workspace, before, |message| {
                message["method"] == "textDocument/references"
            })
            .expect("the request reached the server");
            let reported = position(&workspace, before, |message| {
                swappable(CREATED)
                    .iter()
                    .any(|kind| reports(message, &uri, *kind))
            });
            if reported.is_some_and(|reported| reported < requested) {
                drop(busy);
                return None;
            }
            missed.push((reported, requested));
        }
        Some(missed)
    });
    assert_eq!(missed, None, "no change was reported before its request");
}

#[test]
fn test_an_undecodable_watch_registration_is_refused() {
    let workspace = Workspace::new(&[FakeServer::new(json!({"on": {"initialized": [
        registration(&json!({"registrations": 5})),
    ]}}))]);
    let _mcp = workspace.start();

    let reply = eventually("the reply to the registration", || {
        workspace
            .log("fake")
            .into_iter()
            .find(|message| message["id"] == 900 && message.get("method").is_none())
    });

    assert_eq!(reply["error"]["code"], json!(-32602), "{reply}");
}

/// The `didChangeWatchedFiles` client capability the only server was sent.
fn declared(command: Option<&Path>, keys: &str, args: &[&str]) -> Option<Value> {
    let workspace = Workspace::new(&[FakeServer::new(json!({}))]);
    edit_config(&workspace, |text| {
        let command = command.map_or_else(
            || "command = \"perl\"\n".to_owned(),
            |path| format!("command = '{}'\n", path.display()),
        );
        text.replacen("command = \"perl\"\n", &format!("{command}{keys}\n"), 1)
    });
    let file = workspace.write("a.fk", "zeta\n");
    let mut mcp = Mcp::start_with(&workspace.config_path(), args);
    mcp.wait_ready(&file);
    workspace.wait_received("fake", "initialize", 1)[0]["params"]["capabilities"]["workspace"]
        .get("didChangeWatchedFiles")
        .cloned()
}

fn watching_capability() -> Value {
    json!({"dynamicRegistration": true, "relativePatternSupport": true})
}

#[test]
fn test_watching_is_declared_by_default_and_can_be_disabled_per_server() {
    assert_eq!(declared(None, "", &[]), Some(watching_capability()));
    assert_eq!(
        declared(None, "client_file_watching = \"disabled\"", &[]),
        None
    );
}

// The wrapper is a shell script.
#[cfg(unix)]
#[test]
fn test_watching_is_declared_to_rust_analyzer_only_when_enabled() {
    let bin = TempDir::new().expect("bin dir");
    let wrapper = bin.path().join("rust-analyzer");
    std::fs::write(&wrapper, "#!/bin/sh\nexec perl \"$@\"\n").expect("wrapper");
    std::fs::set_permissions(
        &wrapper,
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .expect("executable");

    assert_eq!(declared(Some(&wrapper), "", &[]), None);
    assert_eq!(
        declared(Some(&wrapper), "client_file_watching = \"enabled\"", &[]),
        Some(watching_capability())
    );
}

#[test]
fn test_watching_is_never_declared_in_an_untrusted_workspace() {
    let untrusted = ["--workspace-trust", "untrusted", "--allow-server", "fake"];

    assert_eq!(
        declared(None, "client_file_watching = \"enabled\"", &untrusted),
        None
    );
}
