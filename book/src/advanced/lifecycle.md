# Language Server Lifecycle

In this chapter you follow a language server from selection to shutdown: how mcpls decides which servers to start, what the LSP handshake does, what happens when a server is slow or dies, and how shutdown works. This explains why a first query can wait and why a crashed server comes back on its own.

## Prerequisites

- You know what a language server is ([Introduction](../introduction.md)).

## 1. Selection

```mermaid
stateDiagram-v2
    [*] --> Selected: heuristics match
    Selected --> Starting: background start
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

Servers start in a background task. The MCP handshake with your client completes immediately, without waiting for any language server. At most `workspace.max_concurrent_server_starts` (default 8) start at once, and each server becomes usable as soon as its own `initialize` completes, in whatever order that happens.

A tool call for a language whose server has not registered yet returns the retryable `ServerInitializing` error (`-32051`). If the server failed to start, calls return `ServerFailedToStart` with the command and the reason.

## 3. The LSP handshake

For each server mcpls:

1. Spawns the process with a cleared environment plus an allowlist of variables and the entry's `env` ([Security and Trust](security.md)).
2. Sends `initialize` with the workspace folders, the position encodings it prefers, and the `initialization_options` from the entry. The request is bounded by `timeout_seconds` (default 30, at most 900).
3. Reads the server's capabilities from the reply. Tool support is derived from these.
4. Sends `initialized`, and then the entry's `settings` with `workspace/didChangeConfiguration`.

## 4. Steady state

- **Documents.** `textDocument/didOpen` is sent on first use of a file. Beyond `workspace.max_documents`, the least recently used unlocked document is closed with `didClose`. Edits on disk are detected on the next call and the server is resynchronized; for a file a client subscribes to, also by a sweep every two seconds ([Diagnostics and Resources](diagnostics.md#subscriptions)).
- **Requests.** Each is bounded by `request_timeout_seconds`. A "content modified" answer (`-32802`) is retried with exponential backoff, up to 4 attempts. Completions are capped at 10 seconds.
- **Cancellation.** When an MCP client cancels a tool call, or its connection closes, the call stops and every request it has outstanding is cancelled on the server with `$/cancelRequest`, and no retry follows. A connection that closed is noticed within 5.25 seconds (rmcp's 5 second drain plus a 250 ms check). A request that hits `request_timeout_seconds` is cancelled the same way, and the server's late reply is ignored. A cancelled `restart_server` still finishes the restarts it began. A call that mcpls itself stops because it is shutting down is reported as a shutdown, not as a cancellation, and neither writes a warning to the log.
- **Indexing readiness.** mcpls watches the server's readiness signals (rust-analyzer's `experimental/serverStatus`, or generic `$/progress`). Whole-workspace queries wait for a server that is still indexing, up to `indexing_ready_timeout_seconds`, and then fail with a "still indexing" error instead of answering from a partial index. Signals sent during startup, a restart or a respawn are applied before the first request reaches the server. This gate never delays a server that reports no signal, and `indexing = "disabled"` opts a server out.
- **Notifications.** Diagnostics, log messages and `showMessage` notifications are cached for the tools that read them ([Diagnostics and Resources](diagnostics.md)).

### Requests that wait for the load to settle

`rename_symbol`, `get_references` and the hierarchy walks (`get_incoming_calls`, `get_outgoing_calls`, `get_supertypes`, `get_subtypes`) answer from the whole project, so a half-loaded server gives half an answer. A rename built from it would change the definition and leave callers on the old name. These calls therefore take more care than the gate above:

1. **Cold window.** Until 2 seconds have passed since the handshake, the call is held back, because some servers (pyright) read the project without announcing it. A server that already reported `quiescent: true` is not held. The window is fixed, so a silent server that needs longer can still answer partially.
2. **Load while answering.** If the server was loading when the request was sent, or began loading after the file was opened, mcpls waits for the load to end and asks once more (for references and the walks, only within the limit described below). An empty second answer never replaces a non-empty first one.
3. **Rejection while loading.** If the server answers with an error during a load (`content modified`, for example), mcpls waits for the load to end and asks once more. An error from a server that is not loading is returned as it is.

All waiting ends `indexing_ready_timeout_seconds` after the call started. What you get when no settled answer can be had depends on the call:

| Call | Result |
|------|--------|
| `rename_symbol` | The retryable "still indexing" error (`-32050`) instead of an edit mcpls cannot vouch for |
| `get_references` and the walks | The best answer so far, with `indexing_in_progress: true` |
| Any of them, when the server keeps rejecting the request during a load | `-32050`, since there is no answer to return |

A server counts as loading while its `experimental/serverStatus` says `quiescent: false`, or, if it sends no status, while work-done progress is open. A load that keeps sending progress stays open however long it takes; 60 seconds of silence ends it.

The calls differ in how long they wait for such a long load:

- `rename_symbol` waits as long as the load keeps reporting, up to the timeout.
- `get_references` and the walks wait only for work that started less than 60 seconds ago. For an older load that still reports, they answer at once, with `indexing_in_progress: true`.

These checks cannot see everything. A server that loads without announcing it for longer than the cold window, or stays silent for more than 60 seconds while still loading, can give a partial answer that carries no flag.

`indexing = "disabled"` on a server skips all of this, the cold window included, and its answers are never flagged.

## 5. Failure and recovery

If a server process dies, the next call that needs it respawns it, with a backoff that grows from 1 second up to 30 seconds. Documents are reopened on the new process, and the call is gated on the new server's readiness. After a crash, push-only diagnostics are lost, so results carry `push_notifications_degraded: true`.

`restart_server` does the same on demand. It has a 5 second cooldown per server, which a restart refused before the old process stopped does not start, and requests in flight on the old process fail with the retryable `-32054`. A failed restart reports `refused`, `spawn_failed`, `initialize_failed` or `shutting_down` ([Server Monitoring and Control](../tools/server-control.md#why-a-restart-fails)).

## 6. Shutdown

On `SIGTERM`, `SIGINT`, or when the client closes the connection, mcpls shuts down gracefully:

1. It stops accepting work and cancels background tasks.
2. For each server it sends the LSP `shutdown` request (5 second timeout), then `exit`.
3. It waits a short grace period (3 seconds) for the process to leave, then kills it together with its process group ([Process Lifetime](process-lifetime.md)).

A second signal while cleanup is stuck forces an immediate exit. The exit code is `0` on success, `1` on an error and `101` if mcpls itself panicked, in which case the servers are still reaped. A panic is logged as one `error` line, `mcpls panicked`, with the location and the escaped, bounded payload, so a payload cannot forge log lines. With `--log-level off` the same line goes to stderr as plain text.

## What's Next

Next, see how diagnostics flow through the cache and reach clients as resources: [Diagnostics and Resources](diagnostics.md).
