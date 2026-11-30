//! HTTP transport request validation and standalone stream bounds.

use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

use crate::harness::{CEILING, Workspace, eventually, mcpls};

const INITIALIZE: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"acceptance","version":"0"}}}"#;

struct Server {
    child: Child,
    addr: SocketAddr,
    _workspace: Workspace,
}

impl Server {
    fn start() -> Self {
        let workspace = Workspace::new(&[]);
        let addr = TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .expect("free port");
        let child = mcpls()
            .arg("--config")
            .arg(workspace.config_path())
            .args(["--listen", &addr.to_string()])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn mcpls");
        let server = Self {
            child,
            addr,
            _workspace: workspace,
        };
        eventually("the listener", || TcpStream::connect(addr).ok());
        server
    }

    fn open(&self, head: &str, body: &str) -> TcpStream {
        let mut stream = TcpStream::connect(self.addr).expect("connect");
        stream
            .set_read_timeout(Some(CEILING))
            .expect("read timeout");
        write!(stream, "{head}Content-Length: {}\r\n\r\n{body}", body.len()).expect("request");
        stream
    }

    fn post(&self, target: &str, headers: &str, body: &str) -> TcpStream {
        self.open(
            &format!(
                "POST {target} HTTP/1.1\r\n{headers}Content-Type: application/json\r\n\
                 Accept: application/json, text/event-stream\r\n"
            ),
            body,
        )
    }

    fn host(&self) -> String {
        format!("Host: {}\r\n", self.addr)
    }

    fn session(&self) -> String {
        let head = read_head(&mut self.post("/mcp", &self.host(), INITIALIZE));
        let session = head
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("mcp-session-id")
                    .then(|| value.trim().to_owned())
            })
            .unwrap_or_else(|| panic!("no session id: {head}"));
        let headers = format!("{}Mcp-Session-Id: {session}\r\n", self.host());
        let ready = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        assert_eq!(status(&mut self.post("/mcp", &headers, ready)), 202);
        session
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn read_head(stream: &mut TcpStream) -> String {
    let mut head = Vec::new();
    let mut byte = [0];
    while !head.ends_with(b"\r\n\r\n") {
        let read = stream.read(&mut byte).expect("response head");
        assert!(read > 0, "connection closed before the response head");
        head.push(byte[0]);
    }
    String::from_utf8_lossy(&head).into_owned()
}

fn status(stream: &mut TcpStream) -> u16 {
    let head = read_head(stream);
    head.split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or_else(|| panic!("no status: {head}"))
}

// #1010
#[test]
fn test_http_repeated_host_header_is_a_bad_request() {
    let server = Server::start();
    let headers = format!("{}Host: evil.example\r\n", server.host());

    let code = status(&mut server.post("/mcp", &headers, INITIALIZE));

    assert_eq!(code, 400);
}

// #1010
#[test]
fn test_http_repeated_origin_header_is_a_bad_request() {
    let server = Server::start();
    let headers = format!(
        "{}Origin: http://{}\r\nOrigin: http://evil.example\r\n",
        server.host(),
        server.addr
    );

    let code = status(&mut server.post("/mcp", &headers, INITIALIZE));

    assert_eq!(code, 400);
}

// #1010
#[test]
fn test_http_absolute_form_target_with_a_foreign_authority_is_forbidden() {
    let server = Server::start();

    let code = status(&mut server.post("http://evil.example/mcp", &server.host(), INITIALIZE));

    assert_eq!(code, 403);
}

// #1010
#[test]
fn test_http_delete_of_an_unknown_session_is_not_found() {
    let server = Server::start();
    let head = format!(
        "DELETE /mcp HTTP/1.1\r\n{}Mcp-Session-Id: forged\r\n",
        server.host()
    );

    let code = status(&mut server.open(&head, ""));

    assert_eq!(code, 404);
}

// #1008
#[test]
fn test_http_a_second_standalone_stream_ends_the_first() {
    let server = Server::start();
    let session = server.session();
    let head = format!(
        "GET /mcp HTTP/1.1\r\n{}Accept: text/event-stream\r\nMcp-Session-Id: {session}\r\n\
         MCP-Protocol-Version: 2025-11-25\r\n",
        server.host()
    );
    let mut first = server.open(&head, "");
    assert_eq!(status(&mut first), 200);

    let mut second = server.open(&head, "");
    assert_eq!(status(&mut second), 200);

    first
        .set_read_timeout(Some(Duration::from_millis(200)))
        .expect("read timeout");
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut received = Vec::new();
    let mut buffer = [0; 1024];
    // A finished chunked body ends with the zero-length chunk; the connection may stay open.
    while !received.ends_with(b"0\r\n\r\n") {
        match first.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => received.extend_from_slice(&buffer[..read]),
            Err(_) => {}
        }
        assert!(Instant::now() < deadline, "the first stream is still open");
    }
}

// #1033
#[test]
fn test_http_skills_get_of_a_long_non_skill_uri_has_a_bounded_error() {
    let server = Server::start();
    let session = server.session();
    let headers = format!(
        "{}Mcp-Session-Id: {session}\r\nMCP-Protocol-Version: 2025-11-25\r\n",
        server.host()
    );
    let body = format!(
        r#"{{"jsonrpc":"2.0","id":2,"method":"skills/get","params":{{"uri":"skill://x/{}"}}}}"#,
        "a".repeat(100_000)
    );

    let mut stream = server.post("/mcp", &headers, &body);
    read_head(&mut stream);
    let mut received = Vec::new();
    let mut buffer = [0; 4096];
    while !String::from_utf8_lossy(&received).contains("SKILL.md") {
        let read = stream.read(&mut buffer).expect("response body");
        assert!(read > 0, "closed without an answer");
        received.extend_from_slice(&buffer[..read]);
        assert!(
            received.len() <= 2048,
            "the answer holds more than {} bytes",
            received.len()
        );
    }
}
