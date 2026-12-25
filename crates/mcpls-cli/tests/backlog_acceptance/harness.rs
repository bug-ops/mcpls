//! Workspace, fake language server and MCP stdio client shared by the tests.

use std::fmt::Write as _;
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use assert_cmd::cargo::cargo_bin;
use serde_json::{Value, json};
use tempfile::TempDir;

/// Ceiling for any single wait, so a broken build fails instead of hanging.
pub const CEILING: Duration = Duration::from_secs(30);

const FAKE_LSP: &str = include_str!("fake_lsp.pl");

/// Capabilities of a fake server that supports everything the tests call.
fn all_capabilities() -> Value {
    json!({
        "textDocumentSync": 1,
        "hoverProvider": true,
        "definitionProvider": true,
        "referencesProvider": true,
        "renameProvider": {"prepareProvider": true},
        "completionProvider": {},
        "signatureHelpProvider": {},
        "codeActionProvider": true,
        "documentFormattingProvider": true,
        "documentRangeFormattingProvider": true,
        "documentSymbolProvider": true,
        "workspaceSymbolProvider": true,
        "callHierarchyProvider": true,
    })
}

/// One fake server: its id, its file extension and its reply script.
pub struct FakeServer {
    pub id: &'static str,
    pub extension: &'static str,
    pub script: Value,
}

impl FakeServer {
    /// A server for `*.fk` files with the given `replies` and `on` tables.
    pub const fn new(script: Value) -> Self {
        Self {
            id: "fake",
            extension: "fk",
            script,
        }
    }
}

/// A temporary workspace with its config file and fake servers.
pub struct Workspace {
    _dir: TempDir,
    pub root: PathBuf,
    state: PathBuf,
}

impl Workspace {
    pub fn new(servers: &[FakeServer]) -> Self {
        let dir = TempDir::new().expect("temp dir");
        let base = plain(std::fs::canonicalize(dir.path()).expect("canonical temp dir"));
        let root = base.join("ws");
        let state = base.join("state");
        std::fs::create_dir_all(&root).expect("workspace dir");
        std::fs::create_dir_all(&state).expect("state dir");
        let perl_script = state.join("fake_lsp.pl");
        std::fs::write(&perl_script, FAKE_LSP).expect("fake server script");

        let mut config = format!(
            "[workspace]\nroots = ['{}']\nmax_documents = 0\n",
            root.display()
        );
        for server in servers {
            let server_dir = state.join(server.id);
            std::fs::create_dir_all(&server_dir).expect("server dir");
            let mut script = server.script.clone();
            script["root"] = json!(file_uri(&root));
            if script.get("capabilities").is_none() {
                script["capabilities"] = all_capabilities();
            }
            std::fs::write(server_dir.join("script.json"), script.to_string())
                .expect("server script");
            write!(
                config,
                "\n[[lsp_servers]]\nlanguage_id = \"{id}\"\ncommand = \"perl\"\n\
                 args = ['{script}', '{dir}']\nfile_patterns = [\"**/*.{ext}\"]\n",
                id = server.id,
                script = perl_script.display(),
                dir = server_dir.display(),
                ext = server.extension,
            )
            .expect("write to a String");
        }
        std::fs::write(state.join("mcpls.toml"), config).expect("config");
        Self {
            _dir: dir,
            root,
            state,
        }
    }

    pub fn config_path(&self) -> PathBuf {
        self.state.join("mcpls.toml")
    }

    pub fn write(&self, name: &str, text: &str) -> PathBuf {
        let path = self.root.join(name);
        std::fs::write(&path, text).expect("workspace file");
        path
    }

    pub fn uri(&self, name: &str) -> String {
        file_uri(&self.root.join(name))
    }

    /// Messages server `id` has received with method `method`.
    pub fn received(&self, id: &str, method: &str) -> Vec<Value> {
        self.log(id)
            .into_iter()
            .filter(|message| message["method"] == method)
            .collect()
    }

    /// Everything server `id` has received or logged, in order.
    pub fn log(&self, id: &str) -> Vec<Value> {
        std::fs::read_to_string(self.state.join(id).join("received.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .collect()
    }

    pub fn wait_received(&self, id: &str, method: &str, count: usize) -> Vec<Value> {
        eventually(&format!("{count} `{method}` messages at `{id}`"), || {
            let messages = self.received(id, method);
            (messages.len() >= count).then_some(messages)
        })
    }

    pub fn start(&self) -> Mcp {
        Mcp::start(&self.config_path())
    }
}

/// `path` without the verbatim prefix Windows adds on canonicalizing, the form
/// mcpls reports paths in.
fn plain(path: PathBuf) -> PathBuf {
    path.to_str()
        .and_then(|text| text.strip_prefix(r"\\?\"))
        .map(PathBuf::from)
        .unwrap_or(path)
}

fn file_uri(path: &Path) -> String {
    let path = path.display().to_string().replace('\\', "/");
    format!("file:///{}", path.trim_start_matches('/'))
}

pub fn eventually<T>(what: &str, probe: impl FnMut() -> Option<T>) -> T {
    eventually_within(CEILING, what, probe)
}

/// [`eventually`] for what can take longer than [`CEILING`].
pub fn eventually_within<T>(
    ceiling: Duration,
    what: &str,
    mut probe: impl FnMut() -> Option<T>,
) -> T {
    let deadline = Instant::now() + ceiling;
    loop {
        if let Some(value) = probe() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

pub fn mcpls() -> Command {
    let mut command = Command::new(cargo_bin("mcpls"));
    command
        .env_remove("MCPLS_LOG")
        .env_remove("MCPLS_CONFIG")
        .env_remove("MCPLS_TRUST_PROJECT_CONFIG")
        .env_remove("MCPLS_LOG_JSON");
    command
}

/// A running `mcpls` process spoken to over stdio.
pub struct Mcp {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
    next_id: i64,
    unclaimed: Vec<Value>,
    pub initialize_result: Value,
}

impl Mcp {
    fn start(config: &Path) -> Self {
        Self::start_with(config, &[])
    }

    /// Starts `mcpls` with `config` and extra command-line `args`.
    pub fn start_with(config: &Path, args: &[&str]) -> Self {
        let mut child = mcpls()
            .arg("--config")
            .arg(config)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn mcpls");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = child.stdout.take().expect("stdout");
        let (sender, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        let mut mcp = Self {
            child,
            stdin,
            lines,
            next_id: 0,
            unclaimed: Vec::new(),
            initialize_result: Value::Null,
        };
        let response = mcp.request(
            "initialize",
            &json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "acceptance", "version": "0"},
            }),
        );
        mcp.initialize_result = response["result"].clone();
        mcp.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        mcp
    }

    fn send(&mut self, message: &Value) {
        writeln!(self.stdin, "{message}").expect("write to mcpls");
        self.stdin.flush().expect("flush");
    }

    /// Sends a request and returns the whole JSON-RPC response.
    pub fn request(&mut self, method: &str, params: &Value) -> Value {
        let id = self.post(method, params);
        self.response(id)
    }

    /// Sends a request without waiting; returns its id for [`Self::response`].
    pub fn post(&mut self, method: &str, params: &Value) -> i64 {
        self.next_id += 1;
        let id = self.next_id;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        id
    }

    /// Waits for the response to request `id`, in any arrival order.
    pub fn response(&mut self, id: i64) -> Value {
        if let Some(index) = self.unclaimed.iter().position(|seen| seen["id"] == id) {
            return self.unclaimed.swap_remove(index);
        }
        loop {
            let line = self
                .lines
                .recv_timeout(CEILING)
                .unwrap_or_else(|error| panic!("no response to request {id}: {error}"));
            let message: Value = serde_json::from_str(&line).expect("JSON-RPC line");
            if message.get("method").is_some() {
                continue;
            }
            if message["id"] == id {
                return message;
            }
            self.unclaimed.push(message);
        }
    }

    /// Calls a tool and returns the whole JSON-RPC response.
    pub fn call(&mut self, tool: &str, arguments: &Value) -> Value {
        self.request("tools/call", &json!({"name": tool, "arguments": arguments}))
    }

    /// Calls a tool that must succeed and returns its structured content.
    pub fn ok(&mut self, tool: &str, arguments: &Value) -> Value {
        let response = self.call(tool, arguments);
        assert!(!failed(&response), "{tool} failed: {response}");
        response["result"]["structuredContent"].clone()
    }

    /// Waits until the server for `file` serves calls.
    pub fn wait_ready(&mut self, file: &Path) {
        eventually("the fake server to serve calls", || {
            let response = self.call("get_document_symbols", &json!({"file_path": file}));
            (!failed(&response)).then_some(())
        });
    }
}

/// Whether a `tools/call` response is a JSON-RPC or tool error.
pub fn failed(response: &Value) -> bool {
    response.get("error").is_some() || response["result"]["isError"] == true
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
