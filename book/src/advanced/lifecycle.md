# Language Server Lifecycle

In this chapter you follow a language server from selection to shutdown: how mcpls decides which servers to start and when, what the LSP handshake does, how servers learn about changes on disk, what happens when a server is slow or dies, and how shutdown works. This explains why a first query can wait and why a crashed server comes back on its own.

## Prerequisites

- You know what a language server is ([Introduction](../introduction.md)).

## 1. Selection

```mermaid
stateDiagram-v2
    [*] --> Selected: heuristics match
    Selected --> Starting: background start
    Selected --> Dormant: start = on_demand
    Dormant --> Starting: first request
    Ready --> Dormant: idle_stop_seconds
    Starting --> Ready: initialize and initialized
    Starting --> Failed: spawn or handshake error
    Ready --> Respawning: process died
    Ready --> Restarting: restart_server
    Respawning --> Ready: backoff 1 s to 30 s
    Restarting --> Ready
    Ready --> ShuttingDown: signal or client closed
    ShuttingDown --> [*]: shutdown, exit, kill group
```

At startup mcpls takes the configured `[[lsp_servers]]` entries and keeps those that apply to the workspace: an entry applies when it has no `heuristics`, or when any of its `project_markers` exists in the workspace tree. The search is recursive up to `workspace.heuristics_max_depth` levels (default 10, at most 64) and skips well-known directories such as `node_modules`, `target` and `.git`.

The remaining entries are checked for routing conflicts, and the config is refused if two applicable servers claim the same language identity or tool ([`handles`](../reference/config.md#handles)).

## 2. Concurrent start

Servers start in a background task. The MCP handshake with your client completes immediately, without waiting for any language server. At most `workspace.max_concurrent_server_starts` (default 8) start at once, and each server becomes usable as soon as its own `initialize` completes, in whatever order that happens. A server with `start = "on_demand"` is not part of this start ([below](#start-on-demand-and-stop-when-idle)).

A tool call for a language whose server has not registered yet returns the retryable `ServerInitializing` error (`-32051`). If the server failed to start, calls return `ServerFailedToStart` with the command and the reason.

## 3. The LSP handshake

For each server mcpls:

1. Spawns the process with a cleared environment plus an allowlist of variables and the entry's `env` ([Security and Trust](security.md)).
2. Sends `initialize` with the workspace folders (and the first of them as `rootUri`, unless [`root_uri`](../reference/config.md#root_uri) or untrusted mode withholds it; a server of a [`per_root`](../reference/config.md#root_uri) entry gets its own root first), the position encodings it prefers, and the `initialization_options` from the entry. The request is bounded by `timeout_seconds` (default 30, at most 900).
3. Reads the server's capabilities from the reply. Tool support is derived from these.
4. Sends `initialized`, and then the entry's `settings` with `workspace/didChangeConfiguration`.

## 4. Steady state

- **Documents.** `textDocument/didOpen` is sent on first use of a file. Beyond `workspace.max_documents`, the least recently used unlocked document is closed with `didClose`. Edits on disk are detected on the next call and the server is resynchronized; before a cross-file, code action, hover, completion, signature help, inlay hint, go-to or `get_diagnostics` request, and before `get_workspace_diagnostics`, every open document is checked, not only the one named. A file that can no longer be read as text is closed. If the server cannot be brought up to date (the file became a link out of the workspace, or the server does not take the change), `rename_symbol`, `get_code_actions` and `get_file_rename_edits` fail with the retryable `-32056` instead of computing edits from old content. For a file a client subscribes to, a sweep every two seconds detects edits too ([Diagnostics and Resources](diagnostics.md#subscriptions)).
- **Requests.** Each is bounded by `request_timeout_seconds`. A "content modified" answer (`-32802`) is retried with exponential backoff, up to 4 attempts. Completions are capped at 10 seconds.
- **Cancellation.** When an MCP client cancels a tool call, or its connection closes, the call stops and every request it has outstanding is cancelled on the server with `$/cancelRequest`, and no retry follows. A connection that closed is noticed within 5.25 seconds (rmcp's 5 second drain plus a 250 ms check). A request that hits `request_timeout_seconds` is cancelled the same way, and the server's late reply is ignored. A cancelled `restart_server` still finishes the restarts it began. A call that mcpls itself stops because it is shutting down is reported as a shutdown, not as a cancellation, and neither writes a warning to the log.
- **Indexing readiness.** mcpls watches the server's readiness signals (rust-analyzer's `experimental/serverStatus`, or generic `$/progress`). Whole-workspace queries wait for a server that is still indexing, up to `indexing_ready_timeout_seconds`, and then fail with a "still indexing" error instead of answering from a partial index. Signals sent during startup, a restart or a respawn are applied before the first request reaches the server. This gate never delays a server that reports no signal, and `indexing = "disabled"` opts a server out.
- **Notifications.** Diagnostics, log messages and `showMessage` notifications are cached for the tools that read them ([Diagnostics and Resources](diagnostics.md)).

### Requests that wait for the load to settle

`rename_symbol`, `get_references`, the hierarchy walks (`get_incoming_calls`, `get_outgoing_calls`, `get_supertypes`, `get_subtypes`), `get_hover` and the go-to tools answer from the whole project, so a half-loaded server gives half an answer. A rename built from it would change the definition and leave callers on the old name. These calls therefore take more care than the gate above:

1. **Cold window.** Until 2 seconds have passed since the handshake, the call is held back, because some servers read the project without announcing it. A server that already reported `quiescent: true` is not held. For a silent server the window is fixed, so one that needs longer can still answer partially. pyright does better than this, as described below.
2. **Load while answering.** If the server was loading when the request was sent, or began loading after the file was opened, mcpls waits for the load to end and asks once more (for references and the walks, only within the limit described below). An empty second answer never replaces a non-empty first one.
3. **Rejection while loading.** If the server answers with an error during a load (`content modified`, for example), mcpls waits for the load to end and asks once more. An error from a server that is not loading is returned as it is.

**pyright's file enumeration.** pyright logs how it loads its configuration and, after searching for source files, how many it found. mcpls reads those messages. A call is released as soon as the count (or `No source files found.`) arrives, even inside the 2 seconds. A search that takes longer holds the call past them, but only once pyright has also logged a configuration line, which shows that its log level lets the count through. A configuration reload is waited for in the same way. A search that reports no end is waited for at most 60 seconds, or until the timeout below. With a pyright log level of `Warning` or `Error` (`python.analysis.logLevel`), or when pyright searches again without announcing it, only the 2 second window applies.

All waiting ends `indexing_ready_timeout_seconds` after the call started. What you get when no settled answer can be had depends on the call:

| Call | Result |
|------|--------|
| `rename_symbol` | The retryable "still indexing" error (`-32050`) instead of an edit mcpls cannot vouch for |
| `get_references` and the walks | The best answer so far, with `indexing_in_progress: true` |
| `get_hover` and the go-to tools | `-32050`, since their results cannot say that they are partial |
| Any of them, when the server keeps rejecting the request during a load | `-32050`, since there is no answer to return |

A server counts as loading while its `experimental/serverStatus` says `quiescent: false`, or, if it sends no status, while work-done progress is open. A load that keeps sending progress stays open however long it takes; 60 seconds of silence ends it.

The calls differ in how long they wait for such a long load:

- `rename_symbol` waits as long as the load keeps reporting, up to the timeout.
- `get_hover`, the go-to tools, `get_references` and the walks wait only for work that started less than 60 seconds ago. For an older load that still reports, `get_references` and the walks answer at once, with `indexing_in_progress: true`, and `get_hover` and the go-to tools fail at once with `-32050`.

These checks cannot see everything. A server that loads without announcing it for longer than the cold window, or stays silent for more than 60 seconds while still loading, can give a partial answer that carries no flag.

`workspace_symbol_search` waits the same way before it asks a server. If that server is the only one asked and is still enumerating its project at the timeout, the call fails with `-32050`; a search of several servers asks anyway and sets `indexing_in_progress: true`.

`indexing = "disabled"` on a server skips all of this, the cold window included, and its answers are never flagged.

## 5. Failure and recovery

If a server process dies, the next call that needs it respawns it, with a backoff that grows from 1 second up to 30 seconds. Documents are reopened on the new process, and the call is gated on the new server's readiness. A server that reports its load by `$/progress` begins it only when a file is opened, so it is waited for only for the 2 second cold window before the call proceeds. After a crash, push-only diagnostics are lost, so results carry `push_notifications_degraded: true`.

`restart_server` does the same on demand. It has a 5 second cooldown per server, which a restart refused before the old process stopped does not start, and requests in flight on the old process fail with the retryable `-32054`. A failed restart reports `refused`, `spawn_failed`, `initialize_failed` or `shutting_down` ([Server Monitoring and Control](../tools/server-control.md#why-a-restart-fails)).

## 6. Shutdown

On `SIGTERM`, `SIGINT`, or when the client closes the connection, mcpls shuts down gracefully:

1. It stops accepting work and cancels background tasks.
2. For each server it sends the LSP `shutdown` request (5 second timeout), then `exit`.
3. It waits a short grace period (3 seconds) for the process to leave, then kills it together with its process group ([Process Lifetime](process-lifetime.md)).

A second signal while cleanup is stuck forces an immediate exit. The exit code is `0` on success, `1` on an error and `101` if mcpls itself panicked, in which case the servers are still reaped. A panic is logged as one `error` line, `mcpls panicked`, with the location and the escaped, bounded payload, so a payload cannot forge log lines. With `--log-level off` the same line goes to stderr as plain text.

## Start on demand and stop when idle

A polyglot workspace can configure more language servers than one session ever uses. Two keys keep the unused ones from costing memory:

```toml
[[lsp_servers]]
language_id = "python"
command = "pyright-langserver"
args = ["--stdio"]
file_patterns = ["**/*.py"]
start = "on_demand"       # default: "eager"
idle_stop_seconds = 900   # default: never stop
```

An on-demand server is **dormant** until a request needs it. It keeps its place in routing, so no other server takes over its tools.

| Starts a dormant server | Leaves it dormant |
|-------------------------|-------------------|
| A tool call routed to it, such as `get_hover` or `get_diagnostics` on one of its files | `get_cached_diagnostics`, and reading or subscribing to a diagnostics resource |
| `workspace_symbol_search` when it is the only eligible server, or is one of the servers of a [`per_root`](../reference/config.md#root_uri) entry | `workspace_symbol_search` fanned out to several other servers (its outcome is `not_started`) |
| `restart_server` naming it | `restart_server` with `all: true`, and `get_tool_support` |

The first call waits for the start, for up to `indexing_ready_timeout_seconds`. Concurrent calls share one start.

- If the server is still starting at that deadline, the call returns the retryable `ServerInitializing` (`-32051`) and the start continues. Call again.
- If the start fails, the call returns `ServerFailedToStart` and the server stays dormant. A later call tries again, after a backoff. `restart_server` naming the server [skips that backoff](../tools/server-control.md#restart_server).
- A cache read of a dormant server returns the retryable `ServerNotStarted` (`-32055`) instead of an empty list.
- A `workspace_symbol_search` fanned out to servers that are all dormant has nobody to answer and fails with the same error. Make a call on one of their files first.
- The servers of a `per_root` entry are the exception: a symbol search starts the dormant ones and respawns the crashed ones, so that it covers every root, even when other servers answer it too. It waits for them up to `indexing_ready_timeout_seconds`, starts at most `workspace.max_concurrent_server_starts` at once, and reports one that is still starting as `initializing`.

> [!NOTE]
> Before its first call, `get_tool_support` reports a dormant server as `not_started` with the reason `on_demand`, and the coverage of tools only it serves reads `unknown`. The tools still work: calling one starts the server.

`idle_stop_seconds` (60 to 86400) stops a server that has had no request for that long. It works for eager servers too. The next request starts it again, as above. A server is never stopped while a request, a restart or a respawn is in progress. mcpls checks periodically, so a stop can come up to a minute after the bound.

A stop discards the server's open documents and cached diagnostics, and subscribers get `resources/updated`. A subscription alone does not keep a server running, and neither do notifications about file changes.

[`mcpls doctor`](../reference/cli.md#doctor) ignores both keys: it starts every server so that you can check it.

## File watching

Your assistant, a `git checkout` or a code generator changes files that no tool call has opened. Some language servers do not watch the disk themselves and expect their client to report such changes. mcpls does that through LSP's `workspace/didChangeWatchedFiles`: you create a Python module, and a later query to pyright knows about it.

### Which servers

In a trusted workspace on Linux, macOS or Windows, mcpls offers file watching to **every server except rust-analyzer**, which watches the files itself. rust-analyzer is recognized by its program name, so a wrapped launch such as `rustup run stable rust-analyzer` does receive the offer. Override either way per server with [`client_file_watching`](../reference/config.md#client_file_watching):

```toml
client_file_watching = "disabled"
```

mcpls watches the workspace roots only while a running server has registered file patterns, and each server gets only the changes that match its own patterns. pyright and gopls register patterns; `typescript-language-server` does not.

In an [untrusted workspace](untrusted-mode.md), and on other platforms, there is no file watching, whatever the key says.

### What is reported

- Files created, changed and deleted inside the workspace roots, batched after 100 ms of quiet and held at most 1 second.
- Changes mcpls has already received are handed to a server before the next tool request to it, waiting at most 250 ms.
- A tracked (open) document is resynchronized, or closed if it was deleted, before the server hears of the change.
- A moved directory is reported as its old files deleted (those mcpls knows of) and its new files created.
- Nothing inside `.git`, `.hg`, `.svn`, `.jj`, `target` or `__pycache__`, at any depth.
- Directly under `node_modules`, only the entries themselves (package directories), nothing deeper.
- Symbolic links are neither followed nor reported.
- `.gitignore` is not read, so generated files such as `build/compile_commands.json` are reported.

These skip rules are fixed.

### What it can miss

| Situation | Effect |
|-----------|--------|
| A write a few milliseconds before a tool call | The operating system may not have delivered the event yet, so that one answer can miss it. Whether a server applies a notification before it answers is also up to the server |
| The first moments of a watch | Right after a root is first watched, the operating system may deliver its first events late, so a write 100 ms before a tool call can reach the server after that call. No change is lost: the server receives it a few hundred milliseconds later |
| macOS combining several events | A new file can be reported as changed, or the reverse |
| A change macOS loses without saying so | macOS can drop a change event and report no loss, so a fully watched root is also swept every 5 minutes for modified files and known files that are gone, with the same gaps as after a lost event. Such a change can take that long to arrive |
| Network file systems (NFS, SMB) | Changes made on another machine are usually not seen, and mcpls cannot detect that it is on such a mount. Use `restart_server` |
| Lost events (overflow) or a notification that could not be sent | mcpls sweeps the root for modified files and for known files that are gone. A deletion goes unnoticed only for a file mcpls never reported, or no longer remembers (it keeps the last 10,000). A file moved in, or extracted with its old timestamp, during the loss can be missed too: the sweep looks for recent modification times |
| A root with more than 100,000 files after a lost event | The sweep stops at 100,000 entries and the loss stays recorded, so the next loss sweep looks further back and can report files again that a server already heard of. Files beyond the limit are not reported |
| The operating system's file watcher cannot start | The roots are swept every 2 minutes instead, so a change can take that long to arrive. The sweep finds modified files and known files that are gone. It misses the deletion of a file mcpls never reported, and files moved in or extracted with an old timestamp. mcpls logs `could not start the file watcher` |
| Too many directories (the Linux inotify limit, more than 65,536, or on Linux a new directory with more than 10,000 subdirectories) | The root is partly watched and swept every 2 minutes for modified files and known files that are gone; in the unwatched part, the deletion of a file mcpls never reported, or a file moved in or extracted with an old timestamp, can go unreported. mcpls logs `a workspace root is only partially watched` |
| A directory appears with more than 10,000 files or 10,000 subdirectories | It is reported once, whatever the timestamps, up to 100,000 entries, and all its subdirectories are watched before it is listed. Files beyond that are not reported, and mcpls logs `a new directory is too large to list whole`. Past 10,000 subdirectories the root is partly watched, as above. If more than 10,000 files of such a directory are already reported when it is cut and listed again, a file can be reported twice |
| A directory mcpls cannot read (for example, no permission) | The root is partly watched and swept every 2 minutes, and mcpls logs `a workspace root is only partially watched`. Changes inside that directory are not seen while it stays unreadable. Once a sweep can read it again, mcpls looks there for files modified since it was lost |
| A server registering more than 64 registrations or 512 patterns, or a pattern over 1024 bytes | The excess is ignored and mcpls logs `file watcher registrations exceed the limit` |

A sweep also runs once shortly after a server first registers, to catch files modified while it was starting. A server that drops all its patterns and registers again gets a sweep for what changed in between, including the deletions of up to 10,000 files per server made while it had no watchers and another server watched (past that, the rest of the deletions go untold and mcpls logs it at debug level). Servers that register together share one walk of a root, and each hears only of changes since its own registration; a server that registers while a walk is running costs a second walk. A walk, including a sweep after a loss or a lapse, that is interrupted by a server dropping its patterns owes its span to the next sweep, so that span is not lost. A delivery that fails only after watching has stopped is not retried until the next loss. A fully watched root is swept on a timer only on macOS (see the table).

On Linux and macOS, mcpls also walks the workspace roots before it starts a server that is offered file watching, restarts included. It records the recently modified files, so that the first sweep does not resend the ones that have not changed. This can delay the start: the walk has a budget of 1 second, the start waits for it at most 1.5 seconds, plus 50 ms when something was recorded. If the walk takes longer, or passes 100,000 entries or 32 MiB of paths, mcpls records nothing and does not walk again for that server. It also skips the walk when the server's previous run registered no patterns. Without a record, and always on Windows, the first sweep reports every recently modified file.

A file saved by writing a temporary file and renaming it over the target is reported as created when the server watches creation and has not seen the file, else as changed. A server that watches only changes still hears of it.

## What's Next

Next, see how diagnostics flow through the cache and reach clients as resources: [Diagnostics and Resources](diagnostics.md).
