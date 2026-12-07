# mcpmount on Windows

mcpmount adds a native Windows adapter built on [WinFsp](https://github.com/winfsp/winfsp) (Windows File System Proxy, Copyright (C) Bill Zissimopoulos) to the openai/mcpfs code. The Linux adapters (FUSE and virtio-fs) use the upstream layout, scripts and ioctl ABI.

## Pieces

| Piece | Linux | Windows |
| --- | --- | --- |
| Filesystem adapter | `mcpfs-fusefs`, `mcpfs-virtiofs` | `mcpmount` (crate `mcpmount/`) |
| Tool file | Bash script that calls the helper | `tools\<name>.exe`: a link to the installed shim under each published name |
| Tool invocation | `ioctl` APPEND / RUN / NEXT on the opened script | `DeviceIoControl` DESCRIBE / APPEND / RUN / WAIT / NEXT on the opened link |
| Helper / shim | `mcpfs` helper, or the adapter binary itself | `mcpfs.exe` (root crate), located next to `mcpmount.exe` |
| Names | POSIX naming | POSIX naming plus Windows escaping |

The platform-independent core (`mcpfs-vfs`: MCP sessions, discovery, catalog, caches, search index, tool result selection) is shared.

## Mounting

```powershell
mcpmount mount https://developers.openai.com/mcp M:
mcpmount mount M: --server docs https://developers.openai.com/mcp --server local stdio:// --command python server.py
```

- The examples assume the directory with `mcpmount.exe` is on `PATH`. From that directory, PowerShell runs it as `.\mcpmount.exe`. Keep `mcpfs.exe` next to `mcpmount.exe`.
- The mountpoint is a free drive letter (`M:`) or a directory path on a local NTFS volume that does not exist yet and whose parent exists. WinFsp creates and removes the directory.
- The mount is read-only and runs in the foreground. Ctrl+C, closing the console, or running `mcpmount unmount PID` in the same Windows session requests an orderly unmount. The stop pipe accepts requests from the mounting user. The client retries a busy or disconnected pipe within a two-second deadline and verifies the server PID on each connection. Shutdown cancels discovery or running calls, allows up to one second for tool handles to close, and closes MCP sessions. The adapter queues its readiness message and PID for stderr. A reported write failure triggers cleanup. An unread stderr pipe can delay or drop diagnostics while filesystem operations and shutdown continue. WinFsp removes the volume if the daemon is forcibly terminated.
- Arguments after the mountpoint are the same as on Linux and are parsed by the shared `parse_mount`. `--request-timeout SECONDS` sets the default timeout for `resources/read` and `tools/call` (5 seconds). Put it directly after `mount` in either form, after the mountpoint in the single-server form, or between the mountpoint and the first `--server` in the named form. Within a named server's options, put the flag before `--command` to override the default for that server. A timeout result is returned at the deadline. If the client has already queued the request, it then tries to send a cancellation notification in the background for up to two seconds.
- The security descriptor grants the mounting user read and execute access and SYSTEM read access. An OWNER RIGHTS entry keeps opens with `MAXIMUM_ALLOWED` read-only.
- Stdio servers are resolved on Windows through `PATH` and `PATHEXT`, so `npx`, `uvx` and other `.cmd` launchers work. `PATHEXT` also applies to an explicit path without an extension. Batch launcher paths preserve literal percent signs. Child processes start without a console window and run in a kill-on-close Job Object. Shutdown terminates the whole job if the stdio process takes more than three seconds to exit gracefully.
- An HTTP server can use `--bearer-token-command PROGRAM` to refresh its bearer token. Put it after the URI and mountpoint, or in one named server's options. The program takes no arguments or stdin and prints a token or `{"token":"…","expires_in":SECONDS}`. Credential helpers use the same executable resolution as stdio and run without a console window. Resolution counts toward the ten-second deadline. Helpers do not inherit `MCPFS_BEARER_TOKEN` or any variables named by `--bearer-token-env` for the mount. Closing their Job Object stops remaining child processes on exit, timeout or cancellation. The mount reads up to 64 KiB of stdout and discards stderr so credentials written there stay out of diagnostics.
- Streamable HTTP accepts the JSON and SSE media types case-insensitively, with parameters allowed. The mount uses at least one second for server-specified SSE reconnect delays. If an SSE reconnect still receives HTTP 401 after the credential helper refreshes the token and retries the GET, the mount continues reconnecting with backoff. An HTTP 404 on an SSE GET with a session ID ends recovery of that stream. Mounts leave automatic creation of replacement HTTP sessions disabled to avoid replaying tool calls.
- Put `--policy-command PROGRAM` after `mount` and before the URI or mountpoint to check every tool call. The same process handling applies. The policy reads one JSON document on stdin, bounded to 8 MiB including the call metadata. The complete write and a successful exit must finish within five seconds by default. Add `--policy-timeout SECONDS` with the policy command to change the limit. Fractional seconds are allowed up to 300. On a nonzero exit the first line of stdout can explain the denial. The mounting process's bearer-token variables are removed from the policy environment.
- Put `--allow-tool PATTERN`, `--deny-tool PATTERN` and `--read-only-tools` after the mountpoint and before `--`, or after a named server's URI and before `--command`.
- After the 10-second discovery probe times out, a successful legacy `initialize` can still establish a session. If a stdio server rejects `initialize`, the client waits up to 30 seconds for an outstanding discovery reply, within the 120-second connection deadline. It reuses a successful reply to establish the session on the same connection. When connection negotiation fails, a late discovery error is included in its diagnostic. For Streamable HTTP, an `initialize` rejection ends negotiation.

## Layout and names

The layout matches Linux: `search`, `tools\`, `resources\`, `skills\`, per-server directories in named mounts. Windows-specific differences:

- Every tool is `<name>.exe`. The root and per-server search commands are `search.exe`. Use `tools\foo.exe` in cmd.exe, `.\tools\foo.exe` in PowerShell, and `./tools/foo.exe` in Git Bash.
- Merged-view collisions use `<server>~<name>` instead of `<server>:<name>`. A literal `~` in a source name is already percent-encoded, so the form cannot clash with a real name.
- On top of the POSIX encoding, each published component also percent-encodes `< > : " \ | ? *`, control bytes, and a trailing dot or space. If the part before the first dot is a reserved device name (`CON`, `PRN`, `AUX`, `NUL`, `COM0`–`COM9`, `LPT0`–`LPT9`, the superscript-digit variants, `CONIN$`, `CONOUT$`), the first character is encoded too, case-insensitively. For example, `nul.txt` becomes `%6Eul.txt`.
- The volume preserves case and matches names case-insensitively. A skill's `SKILL.md` manifest keeps its standard spelling. For other case collisions the first sibling in sorted order keeps its name. The others percent-encode their uppercase ASCII letters. Non-ASCII UTF-8 bytes are already escaped by the POSIX rules. If the spelling still collides, the first ASCII letter is escaped, with hash shortening as the final fallback.
- Component and path limits are 255 and 200 UTF-16 units respectively, measured relative to the mount root. Longer names use `~sha256-` and `~uri-` shortening and keep `.exe` on tools. Named mounts limit server labels to 80 UTF-16 units. Each server directory uses its published prefix length. In the merged view only collision aliases include a server label. Resource paths leave room for `~value`. The catalog accounts for case escapes when shortening ancestors and uses a shared compact skill root when needed to fit its longest member. A skill whose relative hierarchy still cannot fit reports a mount error.
- The search index stores the published paths relative to the mount root with `/` separators. Root search uses merged views and per-server search uses that server's view.
- Extended attributes are not exposed. Tool metadata is available through `--help`.

## Files

- Directories have the `DIRECTORY` attribute. Files have `READONLY`. `IndexNumber` is the VFS inode. Mutation callbacks return `STATUS_MEDIA_WRITE_PROTECTED`. Windows can reject requests earlier through the volume ACL.
- Opening a resource or skill file for data access (`FILE_READ_DATA`, `FILE_EXECUTE`) fetches its bytes and learns the size before returning. Each data handle reads its own snapshot. Metadata opens report the listed or last observed size. Resource and skill files carry `OFFLINE` and `RECALL_ON_DATA_ACCESS` so Git Bash metadata commands can skip reading them to guess file types.
- Tool and search entries are read-only reparse links. For a UNC installation, the display target uses `\\server\share\…`. Windows maps the installed `mcpfs.exe` from its disk, so the shim can report a failed call after the MCPFS volume disappears. The shim suppresses Windows hard-error and crash dialogs.
- File-info caching is off (`FileInfoTimeout = 0`), so sizes learned on open are visible immediately. WinFsp also disables ordinary Windows file-data caching for the whole volume when this timeout is zero.
- Blocking resource opens and `WAIT` each have six slots on a 16-thread dispatcher, leaving threads for listings and metadata. A resource open that finds all its slots busy returns `STATUS_DEVICE_BUSY`. The mount allows 8192 open data handles, 256 MiB of resource snapshots, and 64 MiB of buffered tool arguments and results in total.

## Tool invocation ABI

The shim opens the published path with `GENERIC_READ` and `FILE_FLAG_OPEN_REPARSE_POINT`. The adapter identifies the tool by the open's `(ino, fh)`. Control codes are `CTL_CODE(0x8D4D, function, METHOD_BUFFERED, FILE_READ_DATA)`:

| Name | Function | Input | Output |
| --- | --- | --- | --- |
| DESCRIBE | `0x870` | `u32` LE byte offset | frame: next descriptor chunk, empty at the end |
| APPEND | `0x871` | frame: next chunk of the JSON arguments | none |
| RUN | `0x872` | none | `u32` LE: `0` = started |
| WAIT | `0x873` | `u32` LE: maximum wait in ms (capped at 250) | `u32` LE: `0` = still running, or a final status |
| NEXT | `0x874` | none | frame: next result chunk, empty at EOF |

- A frame is 4096 bytes: a 4-byte little-endian payload length, then up to 4092 payload bytes. WinFsp's per-buffer limit is 4096 bytes.
- Final statuses match Linux RUN: `1` JSON success, `2` tool or RPC error (JSON diagnostics), `3` verbatim text (a JSON string).
- RUN seals up to 8 MiB of arguments and returns after scheduling the work. Four background slots per mount parse and validate the JSON before the MCP call. Invalid input yields status `2` and a diagnostic that remains available when the shared byte budget is full.
- WAIT before RUN returns `NotReady`. While the call is running, WAIT blocks for at most 250 ms if a wait slot is free. If all slots are busy, WAIT returns `0` at once and the shim sleeps briefly before asking again.
- Shutdown wakes pending WAITs immediately. Cleanup requests best-effort MCP cancellation when Windows closes the last user handle. Close releases the file context after outstanding I/O completes. An argument buffer already being parsed is released when parsing finishes. On Windows stdio a request cancelled before it was written is dropped from the write queue; otherwise the cancellation follows the request on the wire. One RUN is allowed per open. On Linux, invalid JSON leaves the open ready for another RUN; on Windows it is a final status `2`.
- The descriptor is versioned UTF-8 JSON: `version` (1), `kind` (`tool` or `search`), `name` (MCP tool name), `command` (published file name), `help` (with the published command in SYNOPSIS), `default_stdin` (`{}` or `-`), `options` (field name → value type, as in the bash `set_value_type` table) and `fallback`. For `search`, the descriptor contains `version`, `kind`, `command`, and an `index` of rows with `namespace`, `path`, and `searchable`.

## Shim behaviour

`mcpfs.exe` running under any tool name follows the Linux tool script. `--help` prints the help text. `--name VALUE` and `--name=VALUE` are typed by the descriptor table, and boolean flags may omit the value. `--pretty[=true|false]` and `--` work as on Linux, and one positional JSON object or JSON on stdin is accepted. When stdin is a console and the descriptor says `-`, the shim prompts for a JSON object and uses Ctrl-Z followed by Enter on a native console, or Ctrl-D on a Unix-style terminal. Output formatting and exit codes are the Linux helper's, via the shared `write_result`. Under `search.exe` it runs the Linux search command over the descriptor's index. A native console receives UTF-16 output through `WriteConsoleW` with its existing code page. Redirected output contains raw UTF-8 bytes.

A successful tool result with no content or structured value prints `[]`. This includes replies with only `_meta`.

With the test server, use `.\tools\do_stuff.exe '{"foo":17}'` in PowerShell 7.3 or later with default settings, or `.\tools\do_stuff.exe '{\"foo\":17}'` in Windows PowerShell 5.1, PowerShell 7.0 to 7.2 with default settings, and with `$PSNativeCommandArgumentPassing = 'Legacy'`.

## Build and test

The build requires Rust stable with the MSVC toolchain, Visual Studio C++ build tools, and LLVM (`LIBCLANG_PATH`, for `winfsp-sys` bindgen). Mounting and the live tests also need the WinFsp 2.x runtime. The Rust bindings supply the headers and import library. The adapter loads the runtime from the Windows installation, so WinFsp does not have to be on `PATH`. The live tests use Python 3.11 through the `py` launcher, Git for Windows in `C:\Program Files\Git` and a free drive letter from `M:` to `Z:`. Before the first mount they build `mcpfs.exe` and put it next to the adapter.

```powershell
$env:LIBCLANG_PATH = 'C:\Program Files\LLVM\bin'
cargo build --locked --release -p mcpmount -p mcpfs
cargo test --workspace --locked
cargo test -p mcpmount --test windows_mount -- --ignored   # live WinFsp mount
```

On Windows the FUSE and virtio-fs binaries compile to stubs that print an error. The WinFsp binary is a stub on other platforms. Run the upstream test suite on Linux.

## Release build

`scripts/release-windows VERSION COMMIT OUTDIR` builds a release in Git Bash. It needs the build requirements above and Python 3 (`PYTHON`, default `python`). It exports the commit, vendors every Rust dependency with `cargo vendor --locked --versioned-dirs vendor`, writes `THIRD-PARTY-NOTICES.txt` with `scripts/third_party_notices.py` and packs that tree as `mcpmount-VERSION-source.zip`. It then builds the executables offline from the same tree.

```powershell
cargo build --frozen --release --target x86_64-pc-windows-msvc -p mcpmount -p mcpfs
```

The build uses these Rust flags: `-C target-feature=+crt-static` links the C runtime statically, `--remap-path-prefix=BUILD_DIR=/build` keeps the build directory out of panic locations, and `-C link-arg=/PDBALTPATH:%_PDB%` records only the PDB file name. The script stops if an executable still contains the build directory or the user profile path in Windows, mixed or POSIX form, as UTF-8 or UTF-16. The Windows zip contains both executables, `LICENSE`, `LICENSE-GPL-3.0.txt`, `NOTICE`, `README.md`, this design note and `THIRD-PARTY-NOTICES.txt`. Each zip gets a SHA-256 file. It stops if `OUTDIR` already holds one of these files, and moves them there only after every step has succeeded.
