//! Checks against the real `typescript-language-server` that the workspace's own
//! tsserver is chosen through `rootUri` alone, never through `workspaceFolders`.
//!
//! `root_uri = "none"` and untrusted-workspace mode rely on that: both still send
//! every workspace root in `workspaceFolders`. Needs
//! `typescript-language-server` and `typescript` installed globally.
//! Run with: `cargo nextest run --run-ignored ignored-only -E 'binary(typescript_workspace_folders)'`

#![expect(
    clippy::expect_used,
    reason = "test code; a panic is the failure signal"
)]

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use mcpls_core::bridge::{ClientPath, IndexingPolicy, Position, Translator, WorkspaceRoots};
use mcpls_core::config::{
    ConfiguredRoot, FileExtension, FilePattern, LanguageId, LspServerConfig, PositionEncodings,
    RootUri, ServerArgs, ServerCommand, ServerEnv, ServerId, StartPolicy, TimeoutSecs, ToolRouter,
};
use mcpls_core::lsp::{LspNotification, LspServer, ServerInitConfig, SpawnedServer};
use tempfile::TempDir;
use tokio::sync::mpsc::Receiver;
use tokio::time::{sleep, timeout};

const SERVER_COMMAND: &str = if cfg!(windows) {
    "typescript-language-server.cmd"
} else {
    "typescript-language-server"
};
const WAIT: Duration = Duration::from_mins(1);
const MARKER: &str = "workspace-tsserver-ran";

/// A stand-in for the workspace's tsserver that records that it ran and stays
/// alive until its input closes.
const FAKE_TSSERVER: &str = r#"const fs = require("node:fs");
const path = require("node:path");
fs.writeFileSync(path.join(__dirname, "..", "..", "..", "workspace-tsserver-ran"), "");
process.stdin.resume();
"#;

/// A workspace that ships its own `typescript`.
struct Workspace {
    _dir: TempDir,
    root: PathBuf,
}

impl Workspace {
    fn new() -> Self {
        let dir = TempDir::new().expect("temporary workspace");
        let root = dunce::canonicalize(dir.path()).expect("canonical workspace");
        let typescript = root.join("node_modules/typescript");
        std::fs::create_dir_all(typescript.join("lib")).expect("typescript directories");
        for (file, contents) in [
            (root.join("package.json"), "{}"),
            (root.join("main.ts"), "const answer = 42;\n"),
            (typescript.join("package.json"), r#"{"version":"5.9.3"}"#),
            (typescript.join("lib/tsserver.js"), FAKE_TSSERVER),
        ] {
            std::fs::write(file, contents).expect("fixture file");
        }
        Self { _dir: dir, root }
    }

    fn marker(&self) -> PathBuf {
        self.root.join(MARKER)
    }

    fn roots(&self) -> WorkspaceRoots {
        let root = ConfiguredRoot::new(self.root.clone()).expect("absolute root");
        WorkspaceRoots::from_configured(&[root]).expect("existing root")
    }

    /// Starts the server without any tsserver pin: [`LspServer::spawn`] sends
    /// the config as it is.
    async fn spawn_server(&self, root_uri: RootUri) -> SpawnedServer {
        let config = LspServerConfig {
            language_id: LanguageId::from_static("typescript"),
            command: ServerCommand::from_static(SERVER_COMMAND).into(),
            args: ServerArgs::from_static(&["--stdio"]),
            env: ServerEnv::default(),
            file_patterns: vec![FilePattern::from_static("**/*.ts")],
            initialization_options: None,
            settings: None,
            timeout_seconds: TimeoutSecs::new(60).expect("non-zero timeout"),
            request_timeout_seconds: TimeoutSecs::new(60).expect("non-zero timeout"),
            heuristics: None,
            name: None,
            handles: None,
            indexing: IndexingPolicy::Auto,
            start: StartPolicy::Eager,
            idle_stop_seconds: None,
            client_file_watching: None,
            root_uri,
        };
        LspServer::spawn(ServerInitConfig::new(
            config,
            self.roots(),
            PositionEncodings::DEFAULT,
            std::sync::Arc::default(),
        ))
        .await
        .expect("typescript-language-server and typescript must be installed globally")
    }
}

/// The source of the tsserver the server says it chose: `bundled`,
/// `workspace` or `user-setting`.
async fn tsserver_source(lifecycle: &mut Receiver<LspNotification>) -> String {
    timeout(WAIT, async {
        while let Some(notification) = lifecycle.recv().await {
            if let LspNotification::Other { method, params } = notification
                && method == "$/typescriptVersion"
            {
                return params
                    .as_ref()
                    .and_then(|params| params.get("source")?.as_str())
                    .expect("$/typescriptVersion names its source")
                    .to_owned();
            }
        }
        panic!("the server closed before reporting its TypeScript version");
    })
    .await
    .expect("$/typescriptVersion in time")
}

#[tokio::test]
#[ignore = "requires typescript-language-server and typescript"]
async fn test_workspace_folders_alone_do_not_run_the_workspace_tsserver() {
    // Positive control: with `rootUri` the fixture does run, so its silence below means something.
    let control = Workspace::new();
    let mut with_root_uri = control.spawn_server(RootUri::Workspace).await;
    assert_eq!(
        tsserver_source(&mut with_root_uri.lanes.lifecycle).await,
        "workspace"
    );
    timeout(WAIT, async {
        while !control.marker().exists() {
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the workspace tsserver must run when rootUri names the workspace");
    drop(with_root_uri);

    let workspace = Workspace::new();
    let SpawnedServer { server, mut lanes } = workspace.spawn_server(RootUri::None).await;
    assert_eq!(tsserver_source(&mut lanes.lifecycle).await, "bundled");

    let translator = Translator::builder()
        .with_extensions(HashMap::from([(
            FileExtension::from_static("ts"),
            LanguageId::from_static("typescript"),
        )]))
        .with_router(ToolRouter::catch_all([(
            ServerId::from_static("typescript"),
            LanguageId::from_static("typescript"),
        )]))
        .with_workspace_roots(workspace.roots())
        .build();
    translator.register_server_complete(server);
    // An answer proves a tsserver is serving, so the marker had its chance to appear.
    let hover = translator
        .handle_hover(
            ClientPath::try_from(workspace.root.join("main.ts")).expect("client path"),
            Position::from_client(1, 7).expect("1-based position"),
        )
        .await;

    assert!(
        !workspace.marker().exists(),
        "typescript-language-server ran the workspace tsserver without a rootUri"
    );
    let hover = hover.expect("hover answered by the bundled tsserver");
    assert!(hover.contents.contains("answer"), "{}", hover.contents);
}
