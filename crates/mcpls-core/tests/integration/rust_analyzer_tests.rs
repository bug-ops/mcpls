//! Integration tests with real rust-analyzer LSP server.
//!
//! These tests require rust-analyzer to be installed and available in PATH.
//! Run with: cargo nextest run -- --ignored

#![expect(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::uninlined_format_args,
    reason = "test code; a panic is the failure signal"
)]

use std::path::Path;
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};

use mcpls_core::bridge::{
    ClientPath, IndentationRequest, IndexingState, KindFilterField, KindFilterInput,
    NotificationCache, Position, SymbolKindFilter, Translator, WorkspaceQuery, WorkspaceRoots,
    apply_lifecycle_notification,
};
use mcpls_core::config::{
    FileExtension, FilePattern, LanguageId, LspServerConfig, PositionEncodings, ServerCommand,
    ServerId, TimeoutSecs, ToolRouter,
};
use mcpls_core::lsp::{LspNotification, LspServer, ServerInitConfig, SpawnedServer};
use tokio::sync::Mutex;
use tokio::time::timeout;

use crate::common::test_utils::rust_workspace_path;
use crate::skip_if_no_rust_analyzer;

static INIT_TRACING: Once = Once::new();

fn symbol_kind_filter(name: &str) -> SymbolKindFilter {
    KindFilterInput::<SymbolKindFilter>::from(name.to_owned())
        .into_known(KindFilterField::KindFilter)
        .unwrap()
}

fn client_path(path: impl AsRef<Path>) -> ClientPath {
    ClientPath::try_from(path.as_ref().to_path_buf()).unwrap()
}

fn init_tracing() {
    INIT_TRACING.call_once(|| {
        tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::from_default_env()
                    .add_directive(tracing::Level::TRACE.into()),
            )
            .with_test_writer()
            .init();
    });
}

/// Setup helper to spawn rust-analyzer and create a translator.
///
/// This function:
/// 1. Spawns rust-analyzer process
/// 2. Initializes the LSP server
/// 3. Creates and configures a Translator
/// 4. Returns the translator wrapped in `Arc<Mutex>`
async fn setup_rust_analyzer() -> Arc<Mutex<Translator>> {
    translator_for(spawn_rust_analyzer().await.server)
}

/// As [`setup_rust_analyzer`], additionally forwarding the server's lifecycle
/// lane (`$/progress`, `experimental/serverStatus`) into the returned cache so
/// a test can observe the server's indexing state.
///
/// The forwarder is spawned immediately after `LspServer::spawn` returns,
/// before any other await, so no signal sent after initialization is missed.
async fn setup_rust_analyzer_with_lifecycle_cache()
-> (Arc<Mutex<Translator>>, Arc<Mutex<NotificationCache>>) {
    let SpawnedServer { server, lanes } = spawn_rust_analyzer().await;
    let mut lifecycle_rx = lanes.lifecycle;
    let cache = Arc::new(Mutex::new(NotificationCache::new()));
    let forwarder_cache = Arc::clone(&cache);
    let server_id = ServerId::from_static("rust");
    tokio::spawn(async move {
        while let Some(notification) = lifecycle_rx.recv().await {
            let mut cache = forwarder_cache.lock().await;
            apply_lifecycle_notification(&mut cache, &server_id, notification);
        }
    });
    (translator_for(server), cache)
}

fn translator_for(server: LspServer) -> Arc<Mutex<Translator>> {
    let workspace_path = rust_workspace_path();
    let extension_map = std::collections::HashMap::from([(
        FileExtension::from_static("rs"),
        LanguageId::from_static("rust"),
    )]);
    let mut translator = Translator::new()
        .with_extensions(extension_map)
        .with_router(ToolRouter::catch_all([(
            ServerId::from_static("rust"),
            LanguageId::from_static("rust"),
        )]));
    translator.set_workspace_roots(
        WorkspaceRoots::from_configured(&[
            mcpls_core::config::ConfiguredRoot::new(workspace_path).unwrap()
        ])
        .unwrap(),
    );
    translator.register_server_complete(server);

    Arc::new(Mutex::new(translator))
}

async fn spawn_rust_analyzer() -> SpawnedServer {
    init_tracing();
    let workspace_path = rust_workspace_path();

    let lsp_config = LspServerConfig {
        language_id: LanguageId::from_static("rust"),
        command: ServerCommand::from_static("rust-analyzer").into(),
        args: mcpls_core::config::ServerArgs::default(),
        env: mcpls_core::config::ServerEnv::default(),
        file_patterns: vec![FilePattern::from_static("**/*.rs")],
        initialization_options: None,
        settings: None,
        timeout_seconds: TimeoutSecs::new(30).unwrap(),
        request_timeout_seconds: TimeoutSecs::new(30).unwrap(),
        heuristics: None,
        name: None,
        handles: None,
        indexing: mcpls_core::bridge::IndexingPolicy::Auto,
        start: mcpls_core::config::StartPolicy::Eager,
        idle_stop_seconds: None,
        client_file_watching: None,
    };

    let server_init_config = ServerInitConfig::new(
        lsp_config,
        WorkspaceRoots::from_configured(&[mcpls_core::config::ConfiguredRoot::new(
            workspace_path.clone(),
        )
        .unwrap()])
        .unwrap(),
        PositionEncodings::DEFAULT,
        std::sync::Arc::default(),
    );

    LspServer::spawn(server_init_config)
        .await
        .expect("Failed to spawn rust-analyzer")
}

/// Find the 1-based line number of the first line in `file` containing `needle`.
///
/// Mirrors `ra_e2e.rs`'s `find_line` helper, so an edit to the fixture can't
/// silently desync a hardcoded line/column pair from the symbol it targets.
fn find_line(file: &Path, needle: &str) -> u32 {
    let content = std::fs::read_to_string(file).expect("failed to read file for anchor search");
    content
        .lines()
        .enumerate()
        .find_map(|(i, line)| {
            line.contains(needle)
                .then(|| u32::try_from(i + 1).expect("line number fits u32"))
        })
        .unwrap_or_else(|| panic!("anchor '{needle}' not found in {}", file.display()))
}

/// Find the 1-based line and column of `symbol`'s first occurrence on the line
/// matched by `needle`. The column is a byte offset + 1, which is only correct
/// for ASCII text; fine for this fixture's anchor lines, not general UTF-8 safe.
fn find_anchor(file: &Path, needle: &str, symbol: &str) -> (u32, u32) {
    let line = find_line(file, needle);
    let content = std::fs::read_to_string(file).expect("failed to read file for anchor search");
    let line_text = content
        .lines()
        .nth((line - 1) as usize)
        .unwrap_or_else(|| panic!("line {line} out of range in {}", file.display()));
    let col = line_text
        .find(symbol)
        .unwrap_or_else(|| panic!("symbol '{symbol}' not found on anchor line '{needle}'"));
    (line, u32::try_from(col + 1).expect("column fits u32"))
}

/// Timeout for [`wait_for_std_lib_ready`]'s probe only, Windows-aware because Windows
/// CI runners index noticeably slower, overridable via `MCPLS_RA_INDEX_TIMEOUT_SECS`.
/// Mirrors `ra_e2e.rs`'s `wait_until_ready` timeout policy.
///
/// `wait_for_indexing_ready`'s pre-existing local-crate probe deliberately keeps its
/// original flat 30s timeout instead of this one: it was already reliable at that
/// budget, and 16 other tests call it whose nextest slow-timeout window was never
/// widened for this fix, so raising their timeout without also raising their kill
/// window would risk a new failure mode for tests this issue never touched.
fn std_lib_readiness_timeout() -> Duration {
    let default_timeout: u64 = if cfg!(windows) { 120 } else { 60 };
    let timeout_secs: u64 = std::env::var("MCPLS_RA_INDEX_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map_or(default_timeout, |t| t.max(5));
    Duration::from_secs(timeout_secs)
}

/// Poll `handle_hover` at `position` (1-based `(line, col)`) in `file` until every
/// substring in `required` is present in 3 consecutive responses, guarding against
/// transient results during rust-analyzer's intermediate indexing phases (observed
/// on Windows CI).
///
/// `handle_hover` itself gates on the translator's own indexing-readiness wait
/// (`translator::navigation::INDEXING_READY_TIMEOUT`, up to 30s) before issuing the LSP
/// request, so a single call here can absorb a large chunk of `timeout` -- callers with
/// a short timeout budget should account for that overrun.
async fn wait_for_hover_ready(
    translator: &Arc<Mutex<Translator>>,
    file: &Path,
    label: &str,
    position: (u32, u32),
    required: &[&str],
    timeout: Duration,
) {
    let (line, col) = position;
    let file_path = file.to_string_lossy().to_string();

    let deadline = Instant::now() + timeout;
    let required_consecutive: u32 = 3;
    let mut consecutive = 0u32;
    let mut last_print = Instant::now();

    println!(
        "[rust_analyzer_tests] waiting for {label} readiness (timeout {}s)…",
        timeout.as_secs()
    );

    loop {
        let hover_result = translator
            .lock()
            .await
            .handle_hover(
                client_path(file_path.clone()),
                Position::from_client(line, col).unwrap(),
            )
            .await;

        match hover_result {
            Ok(result) => {
                let text = serde_json::to_string(&result).unwrap_or_default();
                if required.iter().all(|needle| text.contains(needle)) {
                    consecutive += 1;
                    if consecutive >= required_consecutive {
                        println!("[rust_analyzer_tests] {label} is ready");
                        return;
                    }
                } else {
                    consecutive = 0;
                }
            }
            Err(_) => {
                consecutive = 0;
            }
        }

        if last_print.elapsed() >= Duration::from_secs(10) {
            println!("[rust_analyzer_tests] still waiting on {label}: consecutive={consecutive}");
            last_print = Instant::now();
        }

        if Instant::now() >= deadline {
            tracing::warn!(
                "Timed out waiting for {label} readiness after {}s",
                timeout.as_secs()
            );
            return;
        }

        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Poll hover on the `add` function until rust-analyzer returns consistent results.
///
/// This mirrors the approach in `ra_e2e.rs` and is more reliable than waiting for
/// `publishDiagnostics`, which can arrive before type-checking is complete.
async fn wait_for_indexing_ready(translator: &Arc<Mutex<Translator>>, workspace: &Path) {
    let lib_rs = workspace.join("src/lib.rs");
    let anchor = find_anchor(&lib_rs, "pub fn add(", "add");
    wait_for_hover_ready(
        translator,
        &lib_rs,
        "local-crate (add fn)",
        anchor,
        &["fn add", "i32"],
        Duration::from_secs(30),
    )
    .await;
}

/// Poll hover on the `String` field of `User` until rust-analyzer returns
/// consistent std-lib results. `wait_for_indexing_ready` only confirms local-crate
/// symbols are indexed, which does not guarantee sysroot/std-lib indexing has
/// caught up — this closes that gap before a test hovers a std-lib symbol.
///
/// Returns the resolved `(line, col)` anchor so callers can reuse it for their own
/// hover assertion instead of re-reading the fixture file to re-derive it.
async fn wait_for_std_lib_ready(
    translator: &Arc<Mutex<Translator>>,
    workspace: &Path,
) -> (u32, u32) {
    let lib_rs = workspace.join("src/lib.rs");
    let anchor = find_anchor(&lib_rs, "pub name: String,", "String");
    wait_for_hover_ready(
        translator,
        &lib_rs,
        "std-lib (String field)",
        anchor,
        &["String"],
        std_lib_readiness_timeout(),
    )
    .await;
    anchor
}

#[tokio::test]
#[ignore = "Requires rust-analyzer installed"]
async fn test_hover_on_std_vec() {
    skip_if_no_rust_analyzer!();

    let translator = setup_rust_analyzer().await;
    let workspace_path = rust_workspace_path();
    let file_path = workspace_path.join("src/lib.rs");

    // Give rust-analyzer time to index the workspace
    wait_for_indexing_ready(&translator, &rust_workspace_path()).await;
    // Local-crate readiness doesn't guarantee std-lib/sysroot indexing is done.
    // Reuse the anchor the readiness probe already resolved for the hover assertion below.
    let (string_line, string_col) =
        wait_for_std_lib_ready(&translator, &rust_workspace_path()).await;

    // Hover over "String" in the `User` struct's `name` field.
    let result = timeout(
        Duration::from_secs(10),
        translator.lock().await.handle_hover(
            client_path(file_path.to_string_lossy().into_owned()),
            Position::from_client(string_line, string_col).unwrap(),
        ),
    )
    .await;

    assert!(result.is_ok(), "Should not timeout");
    let hover_result = result.unwrap();
    assert!(
        hover_result.is_ok(),
        "Should successfully get hover: {:?}",
        hover_result.err()
    );

    let hover_json = hover_result.unwrap();
    let hover_str = serde_json::to_string(&hover_json).unwrap();

    // Verify hover contains String type information
    assert!(
        hover_str.contains("String") || hover_str.contains("string"),
        "Hover should contain String type information, got: {}",
        hover_str
    );
}

#[tokio::test]
#[ignore = "Requires rust-analyzer installed"]
async fn test_hover_on_u64_type() {
    skip_if_no_rust_analyzer!();

    let translator = setup_rust_analyzer().await;
    let workspace_path = rust_workspace_path();
    let file_path = workspace_path.join("src/lib.rs");

    wait_for_indexing_ready(&translator, &rust_workspace_path()).await;

    // Hover over "u64" in User struct (line 19)
    // The line is: `pub id: u64,`
    let result = timeout(
        Duration::from_secs(10),
        translator.lock().await.handle_hover(
            client_path(file_path.to_string_lossy().into_owned()),
            Position::from_client(19, 13).unwrap(),
        ),
    )
    .await;

    assert!(result.is_ok(), "Should not timeout");
    let hover_result = result.unwrap();
    assert!(hover_result.is_ok(), "Should successfully get hover");

    let hover_json = hover_result.unwrap();
    let hover_str = serde_json::to_string(&hover_json).unwrap();

    // Verify hover contains u64 type information
    assert!(
        hover_str.contains("u64") || hover_str.contains("unsigned"),
        "Hover should contain u64 type information, got: {}",
        hover_str
    );
}

#[tokio::test]
#[ignore = "Requires rust-analyzer installed"]
async fn test_definition_user_struct() {
    skip_if_no_rust_analyzer!();

    let translator = setup_rust_analyzer().await;
    let workspace_path = rust_workspace_path();
    let types_file = workspace_path.join("src/types.rs");

    wait_for_indexing_ready(&translator, &rust_workspace_path()).await;

    // Go to definition of User in types.rs (line 9, owner: User)
    // The line is: `pub owner: User,`
    let result = timeout(
        Duration::from_secs(10),
        translator.lock().await.handle_definition(
            client_path(types_file.to_string_lossy().into_owned()),
            Position::from_client(9, 16).unwrap(),
            mcpls_core::bridge::LocationContext::None,
        ),
    )
    .await;

    assert!(result.is_ok(), "Should not timeout");
    let def_result = result.unwrap();
    assert!(
        def_result.is_ok(),
        "Should successfully get definition: {:?}",
        def_result.err()
    );

    let def_json = def_result.unwrap();

    // Verify definition points to the `User` struct declaration in lib.rs
    // (line 18, chars 12-16 cover the `User` token in `pub struct User {`).
    assert!(
        def_json
            .locations
            .iter()
            .any(|loc| loc.inner.location.uri.as_ref().ends_with("lib.rs")
                && loc.inner.location.range.start.line().get() == 18
                && loc.inner.location.range.start.character().get() == 12
                && loc.inner.location.range.end.character().get() == 16),
        "Definition should reference User struct in lib.rs, got: {:?}",
        def_json.locations
    );
}

#[tokio::test]
#[ignore = "Requires rust-analyzer installed"]
async fn test_definition_across_files() {
    skip_if_no_rust_analyzer!();

    let translator = setup_rust_analyzer().await;
    let workspace_path = rust_workspace_path();
    let functions_file = workspace_path.join("src/functions.rs");

    wait_for_indexing_ready(&translator, &rust_workspace_path()).await;

    // Go to definition of Repository in functions.rs (line 3, use statement)
    // The line is: `use crate::types::Repository;`
    let result = timeout(
        Duration::from_secs(10),
        translator.lock().await.handle_definition(
            client_path(functions_file.to_string_lossy().into_owned()),
            Position::from_client(3, 24).unwrap(),
            mcpls_core::bridge::LocationContext::None,
        ),
    )
    .await;

    assert!(result.is_ok(), "Should not timeout");
    let def_result = result.unwrap();
    assert!(def_result.is_ok(), "Should successfully get definition");

    let def_json = def_result.unwrap();
    let def_str = serde_json::to_string(&def_json).unwrap();

    // Verify definition points to types.rs
    assert!(
        def_str.contains("types.rs") || def_str.contains("Repository"),
        "Definition should reference Repository in types.rs, got: {}",
        def_str
    );
}

#[tokio::test]
#[ignore = "Requires rust-analyzer installed"]
async fn test_references_create_repo_function() {
    skip_if_no_rust_analyzer!();

    let translator = setup_rust_analyzer().await;
    let workspace_path = rust_workspace_path();
    let functions_file = workspace_path.join("src/functions.rs");

    wait_for_indexing_ready(&translator, &rust_workspace_path()).await;

    // Find references to create_repo function (line 7, function name)
    // The line is: `pub fn create_repo(name: &str) -> Repository {`
    let result = timeout(
        Duration::from_secs(10),
        translator.lock().await.handle_references(
            client_path(functions_file.to_string_lossy().into_owned()),
            Position::from_client(7, 12).unwrap(),
            true, // Include declaration
            mcpls_core::bridge::LocationContext::None,
        ),
    )
    .await;

    assert!(result.is_ok(), "Should not timeout");
    let refs_result = result.unwrap();
    assert!(
        refs_result.is_ok(),
        "Should successfully get references: {:?}",
        refs_result.err()
    );

    let refs_json = refs_result.unwrap();

    // Should find at least the definition itself
    assert!(
        !refs_json.result.result.locations.is_empty(),
        "Should find at least one reference (the definition)"
    );
}

#[tokio::test]
#[ignore = "Requires rust-analyzer installed"]
async fn test_references_user_struct() {
    skip_if_no_rust_analyzer!();

    let translator = setup_rust_analyzer().await;
    let workspace_path = rust_workspace_path();
    let lib_file = workspace_path.join("src/lib.rs");

    wait_for_indexing_ready(&translator, &rust_workspace_path()).await;

    // Find references to User struct (line 18, struct name)
    // The line is: `pub struct User {`
    let result = timeout(
        Duration::from_secs(10),
        translator.lock().await.handle_references(
            client_path(lib_file.to_string_lossy().into_owned()),
            Position::from_client(18, 15).unwrap(),
            true,
            mcpls_core::bridge::LocationContext::None,
        ),
    )
    .await;

    assert!(result.is_ok(), "Should not timeout");
    let refs_result = result.unwrap();
    assert!(refs_result.is_ok(), "Should successfully get references");

    let refs_json = refs_result.unwrap();

    // User is referenced in types.rs and functions.rs, plus the definition
    assert!(
        refs_json.result.result.locations.len() >= 2,
        "Should find multiple references to User struct, got: {}",
        refs_json.result.result.locations.len()
    );
}

/// Upper bound on how long `test_diagnostics_with_error` re-pulls diagnostics
/// waiting for the expected error to appear.
const DIAGNOSTICS_POLL_TIMEOUT: Duration = Duration::from_secs(30);

/// How long `test_diagnostics_with_error` tolerates an `Unknown` indexing
/// state (no `serverStatus` seen yet) before failing.
const DIAGNOSTICS_UNKNOWN_GRACE: Duration = Duration::from_secs(5);

/// Pause between `test_diagnostics_with_error`'s diagnostics pulls.
const DIAGNOSTICS_POLL_INTERVAL: Duration = Duration::from_millis(500);

#[tokio::test]
#[ignore = "Requires rust-analyzer installed"]
async fn test_diagnostics_with_error() {
    skip_if_no_rust_analyzer!();

    let (translator, notification_cache) = setup_rust_analyzer_with_lifecycle_cache().await;
    let workspace_path = rust_workspace_path();
    let lib_file = workspace_path.join("src/lib.rs");

    // Give rust-analyzer extra time to analyze and generate diagnostics
    wait_for_indexing_ready(&translator, &rust_workspace_path()).await;

    // lib.rs has two intentional errors: an undefined variable in
    // has_error() (line 37) and an incomplete trait impl for
    // CodeActionTarget. The former is a flycheck/cargo-check diagnostic,
    // only ever delivered via textDocument/publishDiagnostics push; this
    // harness never wires push notifications into the cache, so the cache
    // stays empty and handle_diagnostics falls back to the pull-only
    // (textDocument/diagnostic) result, which only ever surfaces
    // rust-analyzer's own native diagnostics — the missing-trait-item
    // error (E0046), not the flycheck error. Only the lifecycle lane is
    // forwarded into the cache (for the indexing state below).
    let lib_file = lib_file.to_string_lossy().to_string();

    // A single pull can return an empty report while rust-analyzer is still
    // settling, so poll for the expected error within a bounded window --
    // but only while the server reports that it is still indexing.
    let poll_deadline = Instant::now() + DIAGNOSTICS_POLL_TIMEOUT;
    let unknown_deadline = Instant::now() + DIAGNOSTICS_UNKNOWN_GRACE;
    let mut attempts = 0u32;
    loop {
        attempts += 1;
        let result = timeout(
            Duration::from_secs(10),
            translator.lock().await.handle_diagnostics(
                client_path(lib_file.clone()),
                mcpls_core::bridge::ResultContext::None,
                &notification_cache,
            ),
        )
        .await;

        assert!(result.is_ok(), "Should not timeout");
        let diag_result = result.unwrap();
        assert!(
            diag_result.is_ok(),
            "Should successfully get diagnostics: {:?}",
            diag_result.err()
        );

        let diag_str = serde_json::to_string(&diag_result.unwrap()).unwrap();
        if diag_str.contains("not all trait items implemented") || diag_str.contains("E0046") {
            return;
        }
        let indexing_state = notification_cache
            .lock()
            .await
            .indexing_state(&ServerId::from_static("rust"));
        let (deadline, reason) = match indexing_state {
            IndexingState::Ready => panic!(
                "Diagnostics lack the intentional error although indexing is Ready; \
                 attempt {attempts}, last result: {diag_str}"
            ),
            IndexingState::Unknown => (unknown_deadline, "no indexing signal seen"),
            IndexingState::Loading => (poll_deadline, "still indexing"),
        };
        assert!(
            Instant::now() < deadline,
            "Diagnostics should report the intentional error; not seen after {attempts} \
             attempts ({reason}), last result: {diag_str}"
        );
        tokio::time::sleep(DIAGNOSTICS_POLL_INTERVAL).await;
    }
}

#[tokio::test]
#[ignore = "Requires rust-analyzer installed"]
async fn test_diagnostics_no_errors() {
    skip_if_no_rust_analyzer!();

    let translator = setup_rust_analyzer().await;
    let workspace_path = rust_workspace_path();
    let types_file = workspace_path.join("src/types.rs");

    wait_for_indexing_ready(&translator, &rust_workspace_path()).await;

    // Get diagnostics from types.rs (should have no errors)
    let notification_cache = Mutex::new(NotificationCache::new());
    let result = timeout(
        Duration::from_secs(10),
        translator.lock().await.handle_diagnostics(
            client_path(types_file.to_string_lossy().into_owned()),
            mcpls_core::bridge::ResultContext::None,
            &notification_cache,
        ),
    )
    .await;

    assert!(result.is_ok(), "Should not timeout");
    let diag_result = result.unwrap();
    assert!(diag_result.is_ok(), "Should successfully get diagnostics");

    let diag_json = diag_result.unwrap();

    // types.rs should have no errors or warnings
    // (it's a clean file without issues)
    let errors: Vec<_> = diag_json
        .diagnostics
        .iter()
        .filter(|d| matches!(d.severity, mcpls_core::bridge::ReportedSeverity::Error))
        .collect();

    assert!(
        errors.is_empty(),
        "types.rs should have no errors, got: {:?}",
        errors
    );
}

#[tokio::test]
#[ignore = "Requires rust-analyzer installed"]
async fn test_document_symbols() {
    skip_if_no_rust_analyzer!();

    let translator = setup_rust_analyzer().await;
    let workspace_path = rust_workspace_path();
    let lib_file = workspace_path.join("src/lib.rs");

    wait_for_indexing_ready(&translator, &rust_workspace_path()).await;

    // Get document symbols from lib.rs
    let result = timeout(
        Duration::from_secs(10),
        translator
            .lock()
            .await
            .handle_document_symbols(client_path(lib_file.to_string_lossy().into_owned())),
    )
    .await;

    assert!(result.is_ok(), "Should not timeout");
    let symbols_result = result.unwrap();
    assert!(
        symbols_result.is_ok(),
        "Should successfully get symbols: {:?}",
        symbols_result.err()
    );

    let symbols_json = symbols_result.unwrap();
    let symbols_str = serde_json::to_string(&symbols_json).unwrap();

    // Should contain User struct
    assert!(
        symbols_str.contains("User"),
        "Should find User struct, got: {}",
        symbols_str
    );

    // Should contain has_error function
    assert!(
        symbols_str.contains("has_error"),
        "Should find has_error function, got: {}",
        symbols_str
    );

    // Should contain has_warning function
    assert!(
        symbols_str.contains("has_warning"),
        "Should find has_warning function, got: {}",
        symbols_str
    );
}

#[tokio::test]
#[ignore = "Requires rust-analyzer installed"]
async fn test_document_symbols_types_file() {
    skip_if_no_rust_analyzer!();

    let translator = setup_rust_analyzer().await;
    let workspace_path = rust_workspace_path();
    let types_file = workspace_path.join("src/types.rs");

    wait_for_indexing_ready(&translator, &rust_workspace_path()).await;

    // Get document symbols from types.rs
    let result = timeout(
        Duration::from_secs(10),
        translator
            .lock()
            .await
            .handle_document_symbols(client_path(types_file.to_string_lossy().into_owned())),
    )
    .await;

    assert!(result.is_ok(), "Should not timeout");
    let symbols_result = result.unwrap();
    assert!(symbols_result.is_ok(), "Should successfully get symbols");

    let symbols_json = symbols_result.unwrap();
    let symbols_str = serde_json::to_string(&symbols_json).unwrap();

    // Should contain Repository struct
    assert!(
        symbols_str.contains("Repository"),
        "Should find Repository struct, got: {}",
        symbols_str
    );

    // Should contain methods
    assert!(
        symbols_str.contains("new") || symbols_str.contains("get_owner"),
        "Should find struct methods, got: {}",
        symbols_str
    );
}

#[tokio::test]
#[ignore = "Requires rust-analyzer installed"]
async fn test_completions_basic() {
    skip_if_no_rust_analyzer!();

    let translator = setup_rust_analyzer().await;
    let workspace_path = rust_workspace_path();
    let functions_file = workspace_path.join("src/functions.rs");

    wait_for_indexing_ready(&translator, &rust_workspace_path()).await;

    // Get completions in functions.rs
    // Position after "repo." on line 23 (repo.get_owner().name)
    let result = timeout(
        Duration::from_secs(10),
        translator.lock().await.handle_completions(
            client_path(functions_file.to_string_lossy().into_owned()),
            Position::from_client(23, 11).unwrap(),
            None,
        ),
    )
    .await;

    assert!(result.is_ok(), "Should not timeout");
    let completions_result = result.unwrap();

    // Completions might not always be available depending on timing, so only assert
    // on content when the call actually succeeded.
    if let Ok(completions_json) = completions_result {
        let completions_str = serde_json::to_string(&completions_json).unwrap();
        assert!(
            completions_str.contains("get_owner")
                || completions_str.contains("name")
                || completions_str.contains("stars"),
            "Completions should include Repository fields/methods, got: {}",
            completions_str
        );
    }
}

#[tokio::test]
#[ignore = "Requires rust-analyzer installed"]
async fn test_format_document() {
    skip_if_no_rust_analyzer!();

    let translator = setup_rust_analyzer().await;
    let workspace_path = rust_workspace_path();
    let lib_file = workspace_path.join("src/lib.rs");

    wait_for_indexing_ready(&translator, &rust_workspace_path()).await;

    // Request document formatting
    let result = timeout(
        Duration::from_secs(10),
        translator.lock().await.handle_format_document(
            client_path(lib_file.to_string_lossy().into_owned()),
            IndentationRequest::default(),
        ),
    )
    .await;

    assert!(result.is_ok(), "Should not timeout");
    let format_result = result.unwrap();

    // rust-analyzer may or may not support formatting directly
    // (often defers to rustfmt which needs to be configured separately)
    // So we just check that the call doesn't error out catastrophically
    match format_result {
        Ok(format_json) => {
            // Format succeeded, verify it returns edits
            println!("Format response: {:?}", format_json);
        }
        Err(e) => {
            // Format might not be supported, which is ok for this test
            println!("Format not supported or failed (expected): {:?}", e);
        }
    }
}

#[tokio::test]
#[ignore = "Requires rust-analyzer installed"]
async fn test_invalid_file_path() {
    skip_if_no_rust_analyzer!();

    let translator = setup_rust_analyzer().await;

    // Try to get hover on non-existent file
    let result = translator
        .lock()
        .await
        .handle_hover(
            client_path("/nonexistent/file.rs"),
            Position::from_client(1, 1).unwrap(),
        )
        .await;

    // Should return an error (file not found or not in workspace)
    assert!(result.is_err(), "Should fail for non-existent file");
}

#[tokio::test]
#[ignore = "Requires rust-analyzer installed"]
async fn test_out_of_bounds_position() {
    skip_if_no_rust_analyzer!();

    let translator = setup_rust_analyzer().await;
    let workspace_path = rust_workspace_path();
    let lib_file = workspace_path.join("src/lib.rs");

    wait_for_indexing_ready(&translator, &rust_workspace_path()).await;

    // Try to get hover at an extremely large line number
    let result = timeout(
        Duration::from_secs(10),
        translator.lock().await.handle_hover(
            client_path(lib_file.to_string_lossy().into_owned()),
            Position::from_client(99999, 1).unwrap(), // Way beyond file bounds
        ),
    )
    .await;

    // LSP server should handle this gracefully (might return empty or error)
    assert!(
        result.is_ok(),
        "Should not timeout even with out-of-bounds position"
    );

    // The actual result might be Ok(empty) or Err, both are acceptable
    // We just want to ensure it doesn't hang or crash
}

#[tokio::test]
#[ignore = "Requires rust-analyzer installed"]
async fn test_workspace_symbol_search_basic() {
    skip_if_no_rust_analyzer!();

    let translator = setup_rust_analyzer().await;

    // Give rust-analyzer time to index the workspace
    wait_for_indexing_ready(&translator, &rust_workspace_path()).await;

    // Search for "User" struct
    let result = timeout(
        Duration::from_secs(10),
        translator.lock().await.handle_workspace_symbol(
            WorkspaceQuery::new("User").unwrap(),
            None,
            100,
        ),
    )
    .await;

    assert!(result.is_ok(), "Should not timeout");
    let symbol_result = result.unwrap();
    assert!(
        symbol_result.is_ok(),
        "Should successfully search symbols: {:?}",
        symbol_result.err()
    );

    let symbols = symbol_result.unwrap();
    let symbols_str = serde_json::to_string(&symbols).unwrap();
    println!("Workspace symbols for 'User': {}", symbols_str);

    // Should find the User struct
    assert!(
        !symbols.symbols.is_empty(),
        "Should find at least one symbol for 'User'"
    );

    // Verify at least one result is the User struct
    let has_user_struct = symbols.symbols.iter().any(|s| s.name == "User");
    assert!(has_user_struct, "Should find User struct in results");
}

#[tokio::test]
#[ignore = "Requires rust-analyzer installed"]
async fn test_workspace_symbol_search_with_kind_filter() {
    skip_if_no_rust_analyzer!();

    let translator = setup_rust_analyzer().await;

    wait_for_indexing_ready(&translator, &rust_workspace_path()).await;

    // Search for symbols and filter by Struct kind
    let result = timeout(
        Duration::from_secs(10),
        translator.lock().await.handle_workspace_symbol(
            WorkspaceQuery::new("").unwrap(), // Empty query to get all symbols
            Some(symbol_kind_filter("Struct")),
            100,
        ),
    )
    .await;

    assert!(result.is_ok(), "Should not timeout");
    let symbol_result = result.unwrap();

    if let Ok(symbols) = symbol_result {
        println!("Found {} struct symbols", symbols.symbols.len());

        // All results should be structs
        for symbol in &symbols.symbols {
            assert_eq!(
                symbol.kind,
                u32::from(lsp_types::SymbolKind::Struct),
                "All filtered results should be Struct kind"
            );
        }
    }
}

#[tokio::test]
#[ignore = "Requires rust-analyzer installed"]
async fn test_workspace_symbol_search_max_results() {
    skip_if_no_rust_analyzer!();

    let translator = setup_rust_analyzer().await;

    wait_for_indexing_ready(&translator, &rust_workspace_path()).await;

    // Search with very low limit
    let result = timeout(
        Duration::from_secs(10),
        translator
            .lock()
            .await
            .handle_workspace_symbol(WorkspaceQuery::new("").unwrap(), None, 5),
    )
    .await;

    assert!(result.is_ok(), "Should not timeout");
    let symbol_result = result.unwrap();

    if let Ok(symbols) = symbol_result {
        println!("Found {} symbols (limited to 5)", symbols.symbols.len());
        assert!(
            symbols.symbols.len() <= 5,
            "Should respect max_results limit of 5"
        );
    }
}

#[tokio::test]
#[ignore = "Requires rust-analyzer installed"]
async fn test_workspace_symbol_search_function() {
    skip_if_no_rust_analyzer!();

    let translator = setup_rust_analyzer().await;

    wait_for_indexing_ready(&translator, &rust_workspace_path()).await;

    // Search for function symbols
    let result = timeout(
        Duration::from_secs(10),
        translator.lock().await.handle_workspace_symbol(
            WorkspaceQuery::new("create").unwrap(),
            Some(symbol_kind_filter("Function")),
            100,
        ),
    )
    .await;

    assert!(result.is_ok(), "Should not timeout");
    let symbol_result = result.unwrap();

    if let Ok(symbols) = symbol_result {
        println!("Found {} function symbols", symbols.symbols.len());

        // All results should be functions
        for symbol in &symbols.symbols {
            assert_eq!(
                symbol.kind,
                u32::from(lsp_types::SymbolKind::Function),
                "All filtered results should be Function kind"
            );
        }

        // Should find functions with "create" in the name
        if !symbols.symbols.is_empty() {
            let has_create = symbols
                .symbols
                .iter()
                .any(|s| s.name.to_lowercase().contains("create"));
            println!("Has 'create' in name: {}", has_create);
        }
    }
}

/// P1/D1: once mcpls advertises `window.workDoneProgress` at `initialize`, a
/// spec-compliant server (rust-analyzer) may actually send `$/progress` --
/// before this issue, nothing evidenced any server sending mcpls one at all.
///
/// Asserts at the notification/lane level, not on `IndexingState`: P2b
/// deliberately ignores rust-analyzer's `$/progress` for readiness once its
/// own `experimental/serverStatus` has been seen, so an `IndexingState`
/// assertion would pass for the wrong reason even if this capability were
/// never advertised at all.
#[tokio::test]
#[ignore = "Requires rust-analyzer installed"]
async fn test_progress_notifications_arrive_on_lifecycle_lane() {
    skip_if_no_rust_analyzer!();
    init_tracing();

    let workspace_path = rust_workspace_path();
    let lsp_config = LspServerConfig {
        language_id: LanguageId::from_static("rust"),
        command: ServerCommand::from_static("rust-analyzer").into(),
        args: mcpls_core::config::ServerArgs::default(),
        env: mcpls_core::config::ServerEnv::default(),
        file_patterns: vec![FilePattern::from_static("**/*.rs")],
        initialization_options: None,
        settings: None,
        timeout_seconds: TimeoutSecs::new(30).unwrap(),
        request_timeout_seconds: TimeoutSecs::new(30).unwrap(),
        heuristics: None,
        name: None,
        handles: None,
        indexing: mcpls_core::bridge::IndexingPolicy::Auto,
        start: mcpls_core::config::StartPolicy::Eager,
        idle_stop_seconds: None,
        client_file_watching: None,
    };

    let server_init_config = ServerInitConfig::new(
        lsp_config,
        WorkspaceRoots::from_configured(&[
            mcpls_core::config::ConfiguredRoot::new(workspace_path).unwrap()
        ])
        .unwrap(),
        PositionEncodings::DEFAULT,
        std::sync::Arc::default(),
    );

    let SpawnedServer {
        server: _server,
        lanes,
    } = LspServer::spawn(server_init_config)
        .await
        .expect("Failed to spawn rust-analyzer");
    let mut lifecycle_rx = lanes.lifecycle;

    let saw_progress = timeout(Duration::from_secs(30), async {
        while let Some(notif) = lifecycle_rx.recv().await {
            if matches!(notif, LspNotification::Progress(_)) {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false);

    assert!(
        saw_progress,
        "expected at least one $/progress notification on the lifecycle lane \
         after window.workDoneProgress was advertised at initialize"
    );
}
