//! #1089: a deferred registration is answered only after its watchers are
//! installed, and the registry keeps registration order. The lead adds
//! `#[cfg(test)] mod watched_files_deferred_tests;` to `lsp/mod.rs` once
//! `register_deferred`, `unregister_deferred` and `ClientCommand::SendReply`
//! exist.

use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::timeout;

use super::client::ClientCommand;
use super::types::RequestId;
use super::watched_files::{FileChangeKind, WatchRegistry, WatchSignal};
use crate::bridge::WorkspaceRoots;

fn root() -> PathBuf {
    PathBuf::from(if cfg!(windows) { "C:\\ws" } else { "/ws" })
}

fn registry() -> WatchRegistry {
    WatchRegistry::new(
        WorkspaceRoots::for_test(vec![root()], Vec::new()),
        WatchSignal::default(),
    )
}

fn registration(id: &str, glob: &str) -> Value {
    json!({"registrations": [{
        "id": id,
        "method": "workspace/didChangeWatchedFiles",
        "registerOptions": {"watchers": [{"globPattern": glob}]},
    }]})
}

fn unregistration(id: &str) -> Value {
    json!({"unregisterations": [{
        "id": id,
        "method": "workspace/didChangeWatchedFiles",
    }]})
}

async fn reply_to(commands: &mut mpsc::Receiver<ClientCommand>) -> Value {
    let command = timeout(Duration::from_secs(10), commands.recv())
        .await
        .expect("a reply within the bound")
        .expect("the command channel is open");
    match command {
        ClientCommand::SendReply(reply) => serde_json::to_value(&reply).unwrap()["id"].clone(),
        other => panic!("expected a reply, got {other:?}"),
    }
}

/// The reply goes out only once the snapshot holds the new watcher.
#[tokio::test]
async fn deferred_register_replies_after_the_snapshot_holds_the_watcher() {
    let registry = registry();
    let (commands, mut sent) = mpsc::channel(8);
    let file = root().join("a.go");

    registry
        .register_deferred(
            Some(&registration("w1", "**/*.go")),
            RequestId::Number(7),
            &commands,
        )
        .expect("the registration decodes");

    assert_eq!(reply_to(&mut sent).await, json!(7));
    assert!(registry.snapshot().matches(&file, FileChangeKind::Created));
}

/// A registration and an unregistration of one id, queued back to back, end
/// with nothing registered and both requests answered, in order.
#[tokio::test]
async fn deferred_register_then_unregister_ends_empty_and_answers_in_order() {
    let registry = registry();
    let (commands, mut sent) = mpsc::channel(8);

    registry
        .register_deferred(
            Some(&registration("w1", "**/*.go")),
            RequestId::Number(1),
            &commands,
        )
        .unwrap();
    registry
        .unregister_deferred(Some(&unregistration("w1")), RequestId::Number(2), &commands)
        .unwrap();

    assert_eq!(reply_to(&mut sent).await, json!(1));
    assert_eq!(reply_to(&mut sent).await, json!(2));
    assert!(registry.is_empty());
}

/// A request that does not decode is refused at once and owes no reply.
#[tokio::test]
async fn deferred_register_with_bad_params_fails_at_once() {
    let registry = registry();
    let (commands, mut sent) = mpsc::channel(8);

    let refused = registry.register_deferred(
        Some(&json!({"registrations": 5})),
        RequestId::Number(3),
        &commands,
    );

    assert!(refused.is_err());
    assert!(sent.try_recv().is_err());
}
