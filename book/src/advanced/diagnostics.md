# Diagnostics and Resources

In this chapter you learn how mcpls reconciles two opposite diagnostic models, and how a client can subscribe to diagnostics instead of polling for them. This is the part to read when you build a client or need to know exactly when diagnostics change.

## Prerequisites

- You have used [`get_diagnostics`](../tools/diagnostics.md).

## Push versus pull

LSP servers deliver diagnostics in two ways:

- **Push.** The server sends `textDocument/publishDiagnostics` whenever it has new results. Background analyzers such as rust-analyzer's flycheck (clippy) work only this way.
- **Pull.** The client sends `textDocument/diagnostic` and receives a report.

MCP is request and response: an assistant asks for diagnostics when it needs them. mcpls bridges the gap with a bounded cache.

## The cache

```mermaid
flowchart LR
    S["Language server"] -->|"publishDiagnostics (push)"| K[("Diagnostics cache")]
    S <-->|"textDocument/diagnostic (pull)"| G["get_diagnostics"]
    G -->|"store full report"| K
    K --> CD["get_cached_diagnostics"]
    K --> R["lsp-diagnostics:// resource"]
    K -.->|"resources/updated"| Sub["Subscribed clients"]
```

- Every push is stored per file, keyed by the file's canonical path. A server may publish one file under several spellings (a symlink and its target); mcpls returns the union with exact duplicates removed.
- A full pull report from `get_diagnostics` is stored next to the pushed entries in a separate slot. Partial and `unchanged` reports, failed pulls, and reports that raced a later pull or an edit are returned to the caller but not stored.
- The cache holds at most 1000 file entries. When a write evicts another file, that file becomes `evicted`, which is reported honestly instead of as clean.
- Each server remembers at most 1000 evicted files of its own. A server that loses more forgets its oldest mark, and files it never reported on then read as possibly `evicted` until its next accepted publish. One server's marks and overflow never displace or flag another server's files.
- Server log messages (100 entries per server) and `showMessage` messages (50 per server) are kept in separate bounded buffers for `get_server_logs` and `get_server_messages`.

`get_diagnostics` merges the pull answer with the cached pushes, deduplicating by severity, code and proximity. `get_cached_diagnostics` returns the cache alone and never triggers analysis. A file that is edited on disk keeps its last known diagnostics until the server publishes new ones or a pull replaces them (the next call, or, for a subscribed file, the next sweep); there is no window where they appear empty.

## Availability

Every diagnostics answer carries `availability`, because an empty list is ambiguous:

| Value | Meaning |
|-------|---------|
| `published` | The server reported on the file; an empty list means clean |
| `pending` | Nothing has been published since the server started; unknown |
| `evicted` | A publish was lost: dropped to bound the cache or the delivery buffer (a burst of more than 1000 files, or 64 MiB, from one server), or unreadable (oversized, malformed, failing the typed decode, or carrying a `uri` longer than 16 KiB, which is never cached or listed); what the server said is unknown |

A server restart returns every file to `pending`. An [idle stop](lifecycle.md#start-on-demand-and-stop-when-idle) drops the server's cached diagnostics.

When mcpls cannot resolve the file a server published for, it drops that publish and never retries or caches it. This covers a name the filesystem rejects (such as one that is too long), a NUL byte, a symlink loop and a permission-denied path. The refusal never delays the diagnostics of the server's other files.

## Diagnostics as MCP resources

Each file's diagnostics are also available as an MCP resource:

```text
lsp-diagnostics:///work/app/src/main.rs
```

The URI uses an empty authority and the absolute path, percent-encoded. `resources/templates/list` offers the RFC 6570 template `lsp-diagnostics://{/path*}`: expand `path` as the list of the absolute path's segments (on Windows the first is the drive, such as `C:`), not as one string, so that `#`, `?` and `%` are encoded. mcpls spells the URIs it sends the same way, with every reserved character percent-encoded (`/ws/@types/a+b.ts` becomes `lsp-diagnostics:///ws/%40types/a%2Bb.ts`), so a client that compares URIs as strings must use this form. Reading it returns JSON with the same fields as `get_cached_diagnostics`:

| Field | Meaning |
|-------|---------|
| `tracked` | `false` (always with an empty list) when mcpls knows nothing about the file |
| `version` | The document version the diagnostics were computed against, when known |
| `diagnostics` | The LSP `Diagnostic` objects, with LSP's own casing |
| `availability` | As above |
| `indexing_in_progress`, `push_notifications_degraded` | As for `get_diagnostics` |

`resources/list` lists the currently open documents, 100 per page, sorted by URI, and after them, on the last page, the [tool-usage skill](../tools/overview.md#the-tool-usage-skill). Files on a network share are not listed ([below](#workspaces-on-a-network-drive)). The cursor is the last URI of the previous page, so documents opening or closing between pages cause neither duplicates nor skips. A server that is still starting, that failed to start, or that [starts on demand](lifecycle.md#start-on-demand-and-stop-when-idle) and is not running makes a read fail with the same errors as `get_cached_diagnostics` instead of returning an empty list. A read or a subscription never starts a server.

### Workspaces on a network drive

A diagnostics URI that names a host (`lsp-diagnostics://server/share/...`) is always refused. In a workspace reached through a mapped network drive on Windows:

- `resources/read` and `resources/subscribe` work when you give the drive-letter URI;
- a subscription made with the drive-letter URI receives `resources/updated`, also when the language server names the file by its share path (`file://server/share/...`);
- `resources/list` does not show these files.

mcpls accepts a share path from a language server only when it lies under a workspace root on that server and share. A share addressed as `localhost` (`file://localhost/share/...`) is accepted only when a workspace root is on `localhost` (`\\localhost\share`); the drive-letter form `file://localhost/C:/...` is still refused.

### Subscriptions

mcpls supports `resources/subscribe`. A subscribed session receives `resources/updated`:

- once per accepted publish from the language server;
- when a `get_diagnostics` pull changes the merged view of the file, before that call returns (an identical pull sends nothing);
- when a write evicts the file from the cache, so a re-read returns its new `availability`;
- within about two seconds of an on-disk edit to a file the session subscribes to, even when no tool call touches it (see below);
- when a file the session subscribes to is deleted or moved. mcpls then closes it in the language servers and drops its diagnostics.

A deleted or moved file is also noticed by the two-second sweep. Before a cross-file request (references, rename, call or type hierarchy, workspace symbol search) mcpls checks every tracked document and closes the deleted or moved ones, as long as it tracks at most 1024 documents. With more (`max_documents` set to `0` or above 1024), each such request and each sweep tick checks 1024 of them in rotation, so a request can still reach a server that holds a deleted file open until the rotation gets to it; with N tracked documents that takes at most ceil(N / 1024) + 1 checks, unless the document is busy every time. A busy document is skipped and checked again later.

While a tracked file has a subscriber, mcpls checks it against the disk every two seconds. When the file changed it resynchronizes the server and pulls the file's diagnostics once per document version, which notifies the subscriber if they changed. Nothing is sent while nothing changes, a server whose pull support is not yet known (it advertises no diagnostic provider and has not answered a pull) is only resynchronized until one `get_diagnostics` call settles it, after which the sweep notifies from then on, a failed pull is retried on later ticks up to three times per version, and a server that is dead, starting or restarting is left alone. Only files mcpls already tracks (opened by an earlier tool call) are checked, at most 64 subscribed files per tick; the rest follow on later ticks.

Two things extend the sweep beyond the subscribed file itself:

- **Saves.** When a changed file's server advertises `textDocument/didSave` support (`textDocumentSync.save`), mcpls sends it one `didSave` after the resynchronization, so servers that analyze on save, such as rust-analyzer's flycheck, produce fresh diagnostics. The sweep sends it once per change, and a file reopened after eviction gets one too. `get_workspace_diagnostics` also sends it, with or without a subscription, for open documents changed since their last save.
- **Other files.** An edit to any tracked file of the same server can change the diagnostics of a subscribed file. The sweep therefore watches up to the 256 most recently used tracked files that nobody subscribes to, and re-pulls the subscribed files when one of them changed.

A pull that does not answer in time does not hold up the other files: it moves to the background and the sweep keeps going. In an [untrusted workspace](untrusted-mode.md) mcpls sends no `didSave`, because it makes servers run build scripts; the resynchronization and the pulls still happen.

If the file's server is still starting, subscribing succeeds, and the subscriber receives one `resources/updated` if startup then fails. A session may hold at most 1000 subscriptions.

Over HTTP, stateless `subscriptions/listen` streams carry the same updates. They have no session and cannot answer a server `ping`, so they are bounded by a lease: after a random 15 to 30 minutes the response ends without a final result, and a well-behaved client listens again. mcpls replays the cached diagnostics URIs plus any eviction in the last two minutes (at most 256), so nothing is lost across the gap. There can be at most 100 concurrent listen streams. See [Transports](transports.md#liveness-and-leases).

## Redaction

Text that comes from a language server is scrubbed of secrets before it reaches logs or clients. mcpls hides the values of secret-named environment variables, secret-named `--flag=value` arguments and secret-keyed `initialization_options` strings, where the name contains `TOKEN`, `KEY`, `SECRET`, `PASSW`, `CRED` or `AUTH` (case-insensitive) and the value is at least 8 bytes. Replacements read `[redacted:NAME]`.

This covers server log and show messages, startup and request errors, diagnostics (message, `source`, string `code`, related information and string values of `data`), `$/progress` text, trace-level wire logs and the spawn argument list. It does not cover URIs, the keys of a diagnostic's `data`, or tool results such as hover text and symbol names. Matching is by exact value plus its JSON-escaped and debug-escaped spellings, so a server that re-encodes a secret (as `\uXXXX`, `\/`, URL or base64 text) can slip past it in trace-level wire logs.

## What's Next

Next, see how mcpls is served to clients, over stdio or HTTP: [Transports](transports.md).
