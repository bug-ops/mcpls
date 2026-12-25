# Untrusted-Workspace Mode

In this chapter you learn how to run mcpls against code you do not trust: which servers start, what is checked before each launch, and what the mode does not cover. It reduces how much of the workspace can steer which program runs. It is not a sandbox.

## Prerequisites

- You have read [Security and Trust](security.md).

## Turn it on

Untrusted mode is selected only on the command line:

```bash
mcpls --workspace-trust untrusted --allow-server rust --allow-server python
```

- `--workspace-trust` is `trusted` (the default) or `untrusted`.
- `--allow-server <id>` names a server to start. Repeat it for each server. The id is the server's `name`, otherwise its `language_id`. An id that matches no configured server is rejected at startup.
- `--allow-root-uri <id>` gives an allowed server `rootUri` ([below](#consenting-to-rooturi)). Repeat it for each server.

In a client configuration:

```json
{
  "mcpServers": {
    "mcpls": {
      "command": "mcpls",
      "args": ["--workspace-trust", "untrusted", "--allow-server", "rust"]
    }
  }
}
```

None of these flags has an environment variable or a configuration key, so a file planted in the workspace cannot grant consent. The mode conflicts with `--trust-project-config`, and `--allow-server` or `--allow-root-uri` without it is a usage error (exit code 2), as is `--allow-root-uri` for a server that `--allow-server` does not name.

> **Important:** Put the mode in your user-scoped client configuration. A project-scoped file, such as a `.mcp.json` in the analyzed repository, is controlled by the repository and can drop the flag.

To see what this lets start before you connect a client, run the same options with [`doctor`](../reference/cli.md#doctor). Refused servers appear with the reason, and are not started:

```bash
mcpls --workspace-trust untrusted --allow-server rust doctor
```

## What it enforces

```mermaid
flowchart TD
    A["Server about to start"] --> B{"Named with --allow-server?"}
    B -- no --> X["Refused"]
    B -- yes --> C{"Config file outside workspace?"}
    C -- no --> X
    C -- yes --> D{"Executable resolved outside workspace and not a workspace-choosing launcher?"}
    D -- no --> X
    D -- yes --> E["Spawn with cleared environment, sanitized PATH, safe working directory"]
```

Every applicable server that is not allowed is refused before it can spawn, restart or respawn, also when it is configured to [start on demand](lifecycle.md#start-on-demand-and-stop-when-idle). A tool call routed to it returns an error naming the server and the flag that would start it.

### Consenting to `rootUri`

No server gets `rootUri` in this mode, so one that requires it, such as phpactor, does not start until you consent:

```bash
mcpls --workspace-trust untrusted --allow-server php --allow-root-uri php
```

- It is consent to everything the server does with a project root. **For phpactor that is running PHP code of the root** (`vendor/composer/autoload_*.php`).
- The consent covers every root the entry runs on: for a [`per_root`](../reference/config.md#one-server-per-root) entry each matching root, including roots you add later.
- The flag permits and the entry decides: an entry with `root_uri = "none"`, the default for TypeScript and JavaScript, still sends none, and mcpls warns that the flag has no effect.
- A `typescript-language-server` that would get `rootUri` starts only with a `tsserver` pinned outside the workspace: the pin mcpls sets itself, or your `initialization_options.tsserver.path`, the absolute path of an existing `tsserver.js` of a TypeScript installation outside every root. mcpls sends a recognized `typescript-language-server` the canonical form of that path. Otherwise it is refused, and only that server.
- The same holds for every TypeScript or JavaScript entry whose `command` mcpls does not recognize as `typescript-language-server`, such as a wrapper script or `vtsls`: no pin is known to reach it, so with `--allow-root-uri` it is refused. The native `tsc --lsp` of TypeScript 7 is admitted.

[File watching](lifecycle.md#file-watching) is off in this mode: no server is offered it and mcpls watches no files, even with `client_file_watching = "enabled"`. The `start` and `idle_stop_seconds` keys relax none of these checks.

For the servers you allow, mcpls also checks:

| Check | Rule |
|-------|------|
| Configuration file | The file that was loaded (`--config`, `MCPLS_CONFIG`, or the user config) must lie outside the workspace. No default config file is created in this mode |
| Executable | It is resolved the way a spawn finds it, must exist outside every workspace root, and is launched by its resolved absolute path, also on restart and respawn |
| `PATH` | The server gets a `PATH` with workspace, relative and empty entries removed, so an interpreter such as `node` cannot resolve into the workspace. On Unix, the process-lifetime helpers get the system directories followed by this `PATH` |
| Environment | Cleared, then the allowlist. `NODE_OPTIONS`, `LD_PRELOAD`, `DYLD_INSERT_LIBRARIES`, `PYTHONPATH`, `RUSTC_WRAPPER` and `XDG_CONFIG_HOME` are not passed unless the server's own `env` sets them. `HOME` and `USERPROFILE` are replaced by your login home directory from the account database |
| Launcher | A `command` that lets the workspace choose the program is refused: package runners (`npm`, `npx`, `bunx`, `pnpm`, `pnpx`, `yarn`, `uvx`, `corepack`, `deno npm:`), task runners (`make`, `just`, `task`, `rake`, `mvn`, `sbt`), programs that run their arguments (`xargs`, `find`, `awk`, `script`, `su`, `flock`, `watch`, `cmd`), and the run subcommands of `bun`, `deno` (including `eval`), `cargo` (`run`, `r`, `test`, `t`, `bench`), `go`, `uv`, `pipx`, `poetry`, `pdm`, `hatch`, `bundle`, `dotnet`, `pipenv`, `pixi`, `swift`, `stack` (`run`, `exec`, `runghc`, `script`, `eval`, `ghci`, ...) and `cabal` (`run`, `exec`, `repl` and their `v1-`/`v2-`/`new-` spellings). A command string cannot be analyzed and is refused for the common shells (`sh`, `bash`, `ash`, `nu`, `xonsh`, `pwsh`, `powershell`, ...; including `+c`, fish `-C` and long-flag prefixes, elvish `--c`, nushell `-e` and PowerShell `-cwa`) and for interpreters given an inline program (`node -e`, `python -c`, `py -c`, `php -r`/`-R`/`--run`, `bun -e`, perl `-M` with code, `node --import=data:...`, ...). Distribution names (`bash-static`, `pwsh-preview`, `pythonw`) count as the shell or interpreter, arguments are read with surrounding whitespace removed, and PowerShell also reads en and em dashes as `-`. Windows PowerShell 5.1 (`powershell`) runs a bare argument or any parameter it does not know as a command, so only its known parameters written bare (an attached `:value` or `=value` is refused), their values and `-File` are admitted; wrappers that change the user, root, directory or environment (`sudo`, `doas`, `gosu`, `strace`, `unshare`, `chroot`, `nsenter`, `systemd-run`, ...) are refused outright. The wrappers with a small option grammar (`env`, `time`, `nice`, `nohup`, `timeout`, `setsid`, `stdbuf`, `caffeinate`, `arch`, and the `busybox`, `toybox` and `coreutils --coreutils-prog=` applets) are parsed: an option mcpls does not know is refused (the message names it), and the program they start is resolved, refused when it lies inside the workspace and replaced by its absolute path. A relative program or script that follows a directory change (`env -C`) is refused. A wrapper that is not named here (`numactl`, `prlimit`, `valgrind`, `sg`, `xcrun`, ...) is not unwrapped, but a server is refused when any argument of its `command`, or the text after the first `=` of one, is an executable file inside the workspace (symlinks followed, relative paths resolved from the directory the server starts in); data files, directories and non-executable scripts are admitted. On file systems where every file has the execute bit (WSL drvfs, exFAT, SMB shares), every workspace file in `args` is refused. The argument check runs again right before every spawn (startup, restart, respawn), and a restart refused by the check made before the old process is stopped leaves the running server in place (a spawn refused after the stop leaves it stopped). `deno lsp` is allowed |
| Program from stdin | A shell or interpreter whose program would come from its standard input, which carries the LSP frames, is refused: one given no script (`bash`, bare `python` or `deno`), `-s`, a `-` operand (`python -`), a script under `/dev` or `/proc`, a script path with a `..` component, and a script that resolves to a device, FIFO or socket where the server starts (including aliases such as `/Volumes/Macintosh HD/dev/stdin`) |
| Working directory | The server starts in your login home directory, else a system temporary directory that no other user can write to, never in the checkout |
| tsserver | A pin that resolves inside the workspace, a launcher no tsserver can be pinned for, or `--allow-root-uri` for a server with no `tsserver` pinned outside the workspace, is refused. `node`, `nodejs`, versioned (`node22`) and `bun` launches of an absolute `cli.mjs` can be pinned, so they are admitted |
| `ty` | `TY_UV=off` is always set, so a `ty.toml` or `pyproject.toml` in the checkout cannot have `ty` run `uv` (as documented by `ty`; not verified against a running one) |
| Windows | `NoDefaultCurrentDirectoryInExePath=1` is always set, so `cmd.exe` and Node servers do not find `node.exe` in the checkout |

The launcher lists are closed, not exhaustive: a shell or interpreter that is not named in `SECURITY.md` is admitted with its command string unexamined, and the rules are best-effort. The trusted configuration is the boundary, so install servers globally and give their absolute path as `command`.

If the account's login home cannot be determined, a server whose inherited `HOME` or `USERPROFILE` is inside the workspace, empty or unset is refused. Where `$HOME` legitimately differs from the account home, such as CI containers with `HOME=/github/home`, set `HOME` in that server's `env`.

## Example: review a pull request

Install the servers you need outside the workspace, then register mcpls in your user configuration:

```bash
claude mcp add --scope user mcpls-review -- mcpls \
  --workspace-trust untrusted --allow-server rust --config "$HOME/.config/mcpls/review.toml"
```

The configuration file must be outside the checkout, and `rust-analyzer` must be installed outside it too:

```toml
[workspace]
roots = ["/work/pr-1234"]

[[lsp_servers]]
language_id = "rust"
command = "/home/me/.cargo/bin/rust-analyzer"
file_patterns = ["**/*.rs"]
```

Configuring `workspace.roots` is advisable: with no roots, the working directory is the checkout unless it is `/` or your login home.

## What it does not cover

- **Code the allowed servers run.** Build scripts, procedural macros and tsconfig plugins are outside every check.
- **Servers that require `rootUri`.** Without `--allow-root-uri` no server gets one, so a server that reads only `rootUri`, such as phpactor, does not start. The startup error says that `rootUri` was withheld and names the flag.
- **Interpreter arguments that are not executable files.** `node <workspace>/cli.mjs` runs workspace code; only the `node` executable is checked, unless `cli.mjs` has an execute bit.
- **Launchers that pick the real server from workspace files**, which are not on the launcher list: rustup honors a workspace `rust-toolchain.toml` whose `path` names a toolchain inside it; asdf, mise and Volta pick versions from workspace files (refused only for the TypeScript server); Go switches toolchains from `go.mod`.
- **A restarted server runs the path resolved at startup.** If that path goes through a symlink inside the workspace, the symlink can be repointed later.
- **Directories above a root.** A monorepo around the configured package counts as outside the workspace.
- **Hardlinks and case-insensitive file systems** are not specially handled.
- **Visibility.** The mode is not reported to MCP clients; refusals appear in tool error text and in the log.

The complete list is in [SECURITY.md](https://github.com/bug-ops/mcpls/blob/main/SECURITY.md#untrusted-workspace-mode).

## What's Next

The TypeScript server has its own workspace-code vector and its own control: [TypeScript: tsserver Pinning and TypeScript 7](typescript.md).
