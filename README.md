# mcpmount

mcpmount mounts MCP servers as a read-only folder. Each tool becomes a command that you can run from a shell, pipe into `jq` or call in a loop, so an agent reads only the part of a result it needs. Resources and skills are ordinary files that you open with normal tools.

On Windows it mounts natively through [WinFsp](https://winfsp.dev/), and tools are `.exe` files that run from PowerShell, cmd.exe and Git Bash. On macOS it mounts through the NFS client built into the system, without a kernel extension or administrator rights. On Linux it mounts with FUSE or serves a Linux guest over vhost-user virtio-fs.

mcpmount started as a Windows port of [openai/mcpfs](https://github.com/openai/mcpfs) and keeps its Linux adapters, invocation ABI and crate names. It is an independent project. It is not affiliated with or endorsed by OpenAI. Changes to the shared code, which also affect Linux, are listed in [Changes from upstream](#changes-from-upstream). The sections after the roadmap are adapted from the upstream documentation, where `mcpfs` names the upstream crates and commands that mcpmount keeps.

**mcpmount is early software and is not production ready. Only use it with MCP servers you trust.** A tool on the read-only volume can still change data on the server. Use tool filters or `--policy-command` to limit which calls go through. Mounting a server processes its catalog immediately, before you open a file or run a tool. A slow or faulty server can delay startup for every server on the same mount.

## Windows

Install the [WinFsp 2.x runtime](https://winfsp.dev/rel/). Download the zip for Windows x64 from [Releases](../../releases), unpack it, and keep `mcpmount.exe` and `mcpfs.exe` in the same directory. The commands below use the paths of a source build; with a release, use the unpacked directory instead of `.\target\release`.

To build from source, also install stable Rust with the MSVC toolchain, Visual Studio C++ Build Tools, and LLVM. Build both executables and keep them in the same directory.

```powershell
$env:LIBCLANG_PATH = 'C:\Program Files\LLVM\bin'
cargo build --locked --release -p mcpmount -p mcpfs
.\target\release\mcpmount.exe mount https://developers.openai.com/mcp M:
```

Use a free drive letter or a new directory inside an existing directory on NTFS. The volume is read-only and the mount runs in the foreground. Press Ctrl+C to unmount. Run tools from a second terminal in the same Windows session.

```powershell
& 'M:\tools\search_openai_docs' --query 'Responses API streaming' --limit=1
& 'M:\tools\list_api_endpoints' --help
```

```bash
/m/tools/search_openai_docs --query 'Responses API streaming' --limit=1
/m/tools/list_api_endpoints --help
```

Use `CreateNoWindow` in PowerShell to run the mount in the background without opening a console window. This example uses the bundled test server and Python 3.11. Run it from the repository root with `M:` free.

```powershell
$start = [Diagnostics.ProcessStartInfo]::new()
$start.FileName = (Resolve-Path '.\target\release\mcpmount.exe').Path
$start.Arguments = 'mount stdio:// M: -- py -3.11 -X utf8 tests\mcp_server.py'
$start.UseShellExecute = $false
$start.CreateNoWindow = $true
$mount = [Diagnostics.Process]::Start($start)

try {
    $ready = [Diagnostics.Stopwatch]::StartNew()
    while (-not (Test-Path -LiteralPath 'M:\search.exe')) {
        if ($mount.HasExited) { throw "Mount exited with code $($mount.ExitCode)" }
        if ($ready.Elapsed.TotalSeconds -ge 30) { throw 'Mount readiness timed out' }
        Start-Sleep -Milliseconds 100
    }

    # Run tools here while the mount is ready.
    & $start.FileName unmount $mount.Id
    if ($LASTEXITCODE -ne 0) { throw "Unmount failed with code $LASTEXITCODE" }
    if (-not $mount.WaitForExit(10000)) { throw 'Mount shutdown timed out' }
    if ($mount.ExitCode -ne 0) { throw "Mount exited with code $($mount.ExitCode)" }
} finally {
    if (-not $mount.HasExited) {
        $mount.Kill()
        [void]$mount.WaitForExit(5000)
    }
    $mount.Dispose()
}
```

Tools and search use `.exe` files. Names are case-insensitive, Windows-reserved names and characters are escaped, and merged names use `~` between the server and the name. Extended-attribute metadata is unavailable on Windows. Run a tool with `--help` for its arguments. [Windows naming, mount options, and limits](docs/windows.md)

In cmd.exe use `tools\foo.exe`. In Git Bash use `./tools/foo.exe`. In a local test with default settings, Codex CLI 0.174 (default Windows sandbox, `pwsh`) and Claude Code 2.1 (Git Bash) found the mounted tools, read their `--help`, and ran them.

For positional JSON, PowerShell 7.3 and later with default settings accept `'{"foo":17}'`. Windows PowerShell 5.1, PowerShell 7.0 to 7.2 with default settings, and later versions with `$PSNativeCommandArgumentPassing = 'Legacy'` need the inner quotes escaped when passing the argument to a native executable, as in `& 'M:\tools\do_stuff.exe' '{\"foo\":17}'` with the test server.

## macOS

mcpmount mounts through the NFS client built into macOS, so it needs no kernel extension, macFUSE or administrator rights. It needs macOS 26 or later and was tested on macOS 27 on Apple silicon. Download the zip for macOS arm64 from [Releases](../../releases) with `curl -LO`, unpack it, and keep `mcpmount` and `mcpfs` in the same directory. macOS refuses to run binaries from a zip downloaded with a browser until you run `xattr -d com.apple.quarantine mcpmount mcpfs`. The commands below use the paths of a source build.

To build from source, install the Xcode command line tools and stable Rust.

```bash
cargo build --locked --release -p mcpmount -p mcpfs
target/release/mcpmount mount https://developers.openai.com/mcp ~/openai-docs
```

The mountpoint is an empty directory that you own, or a new directory that mcpmount creates and removes. The volume is read-only and the mount runs in the foreground. Press Ctrl+C to unmount. Run tools from a second terminal, as on Linux.

```bash
ls ~/openai-docs/tools
~/openai-docs/tools/search_openai_docs --query 'Responses API streaming' --limit=1
~/openai-docs/search 'streaming'
```

To run the mount in the background, start it with `&` and stop it with `mcpmount unmount PID` or `umount MOUNTPOINT`. This example uses the bundled test server. Run it from the repository root.

```bash
target/release/mcpmount mount stdio:// ~/mcp-demo -- python3 tests/mcp_server.py &
pid=$!
until [ -e ~/mcp-demo/search ]; do kill -0 "$pid" || break; sleep 0.1; done
~/mcp-demo/tools/do_stuff --help
target/release/mcpmount unmount "$pid"
```

Tools are the Linux Bash scripts. `mcpfs` calls them through the mounted file system itself, so they also work in sandboxes that deny network and socket access. In a local test, Codex CLI 0.174 ran them inside `codex sandbox`, which denied network access. The macOS NFS client reads a file only up to its reported size, so mcpmount reads a resource when its size is requested, and `ls`, `stat` or Finder can fetch the resources they list. After NFS answers "try again later", an accepted fetch can continue until `--request-timeout` (5 seconds by default, capped at 34 seconds including the wait for a slot). If the fetch queue is full, a later retry can start the fetch. For a server that takes about 16 seconds, use `mcpmount mount --request-timeout 25 URI MOUNTPOINT`. Names are case-sensitive and extended attributes are unavailable. [macOS design, limits and tool calls](docs/macos.md)

## Roadmap

- One `mcpmount` command on every platform, including Linux.
- Tool calls over a local channel that works with every mount backend, and without a mount for CI and sandboxes.
- Servers taken from the existing configuration of Claude Code, Codex and other MCP clients.
- OAuth sign-in for remote servers.
- Servers that start, restart and refresh their catalog independently, without a remount.
- A published benchmark of tokens and answer accuracy against tools in context.

## Build

From the repository root on Linux, build the binaries with Rust and Cargo. The TLS backend needs a C compiler, `pkg-config`, and OpenSSL development headers.

```sh
cargo build --workspace --locked --release
```

The binaries are `target/release/mcpfs-fusefs` (local mounts), `target/release/mcpfs-virtiofs` (VM backend), and `target/release/mcpfs` (guest helper). The workspace also builds `mcpmount`, which mounts on Windows and macOS and on Linux points to `mcpfs-fusefs`.

## Examples

To try the FUSE adapter on a Linux host, run the single-server demo. It mounts the bundled Python fixture, reads a resource and a skill, invokes a tool, and unmounts on exit.

```sh
./examples/fuse-single/run.sh
```

| Adapter | One MCP server | Multiple MCP servers |
| --- | --- | --- |
| FUSE | [fuse-single](examples/fuse-single/README.md) | [fuse-multi](examples/fuse-multi/README.md) |
| QEMU virtio-fs | [qemu-single](examples/qemu-single/README.md) | [qemu-multi](examples/qemu-multi/README.md) |

## Mount with FUSE

Run these commands from the repository root on Linux. For an unprivileged mount, the user needs access to `/dev/fuse` and the FUSE 3 `fusermount3` helper. The mounted tool scripts use Bash.

```bash
mkdir -p /tmp/openai-docs
target/release/mcpfs-fusefs mount https://developers.openai.com/mcp /tmp/openai-docs
```

The mount runs in the foreground. In another terminal, read the tool's manual, run a search, and unmount it.

```bash
ls /tmp/openai-docs/tools
/tmp/openai-docs/tools/list_api_endpoints --help
/tmp/openai-docs/tools/list_api_endpoints
/tmp/openai-docs/tools/search_openai_docs --pretty --query 'Responses API streaming' --limit=1
fusermount3 -u -- /tmp/openai-docs
```

This example uses the public documentation server. [OpenAI Docs MCP](https://developers.openai.com/learn/docs-mcp)

| Server | Arguments after `mount` |
| --- | --- |
| Streamable HTTP, including request-scoped SSE | `https://host.example/mcp /tmp/mcp` |
| Local stdio, including authenticated bridges | `stdio:// /tmp/mcp -- program arg1 arg2` |
| Concrete resource from a template or an unlisted URI | `https://host.example/mcp /tmp/mcp --resource 'records://team/42'` |

For the single-server syntax above, set `MCPFS_BEARER_TOKEN` in the mounting process's environment for an HTTP bearer token. Have the server's auth client acquire or refresh the token and remount after replacing it, or let mcpmount ask a [bearer token command](#bearer-token-command) for a fresh one. Stdio launches the supplied argv directly.

### Recommendation

Use an `https://` endpoint whenever you supply a bearer token, whether through `MCPFS_BEARER_TOKEN`, a named server's `--bearer-token-env` option or `--bearer-token-command`. With `http://`, mcpfs sends the token in the clear.

### Mount multiple servers

```bash
mkdir -p /tmp/mcp
target/release/mcpfs-fusefs mount /tmp/mcp \
  --server docs https://developers.openai.com/mcp \
  --server local stdio:// --command /path/to/mcp-server
```

The client first sends `server/discover` and falls back to `initialize` after 10 seconds without a reply. If a stdio server then rejects `initialize` with an error for that request, the client waits up to 30 seconds for the outstanding `server/discover` reply. A successful reply establishes the session on the same connection within the 120-second connection deadline.

Put `--request-timeout SECONDS` directly after `mount` in either form, after the mountpoint in the single-server form, before `--` for a stdio server, or between the mountpoint and the first `--server` in the named form. It sets the deadline for each resource read and tool call. In the named form, the same option among a server's options, before `--command`, sets the deadline for that server only. The default is 5 seconds and fractional values are accepted. Resource subscriptions keep a fixed 5-second deadline.

Repeat `--server NAME URI` to add a server. Put its `--resource URI`, `--bearer-token-env VAR` or `--bearer-token-command PROGRAM`, and `--request-timeout SECONDS` options before `--command`. For stdio, `--command` takes the program and its arguments up to the next `--server`. In a named mount, HTTP bearer tokens come only from each server's explicit `--bearer-token-env` or `--bearer-token-command` option.

The example exposes `docs/tools/` and the namespaces provided by `local/`. The mount also provides merged `tools/`, `resources/`, and `skills/` directories wherever there are entries. Unique names keep their paths. If two servers both have a tool named `search`, the merged directory exposes `tools/docs:search` and `tools/local:search`. Resources collide at the same relative path. Skill directory collisions receive the prefix on the directory, so each skill keeps its own `SKILL.md` and supporting files. A server named `search`, `tools`, `resources`, or `skills` gets a `~server-` prefix on its top-level directory.

### Bearer token command

`--bearer-token-command PROGRAM` gets the bearer token of an HTTP server from a program. Put it after the mountpoint in the single-server form or among a named server's options. It replaces `--bearer-token-env` and `MCPFS_BEARER_TOKEN` for that server.

The program runs without arguments. Its environment has neither `MCPFS_BEARER_TOKEN` nor the variables named by any `--bearer-token-env` on the mount. It must exit with status 0 within 10 seconds and print either the token or a JSON object such as `{"token":"…","expires_in":3600}` to stdout, at most 64 KiB. Its stderr is discarded. mcpmount keeps a plain token for 5 minutes. A JSON token is renewed 10 seconds before `expires_in` runs out, and is kept for at most 24 hours. Concurrent requests share one run of the program. When the server answers HTTP 401, mcpmount runs the program again and retries the request once with the new token.

### Tool call policy

`--policy-command PROGRAM` asks a program before each tool call. Put it directly after `mount` in either form. For virtio-fs, put it after `--guest-helper`, `--uid` and `--gid`. It applies to every server on the mount.

For each call the program receives one line of JSON on stdin and no arguments:

```json
{"version":1,"event":"tools/call","server":"docs","tool":"search_openai_docs","arguments":{"query":"streaming"}}
```

`server` is `null` in the single-server form. Exit status 0 before the time limit allows the call. The default is 5 seconds. Add `--policy-timeout SECONDS` with `--policy-command` directly after `mount` to allow more time, for example when the program asks a person to approve the call. The value can be fractional and must be positive and at most 300 seconds.

Any other status, a timeout or a failure to start the program blocks the call, and the server never receives the request. The tool then fails with `denied by policy:` and the first line of the program's stdout, up to 512 characters. The program does not see `MCPFS_BEARER_TOKEN` or the variables named by `--bearer-token-env`, and its stderr is discarded. Cancelling the tool call stops the program.

### Tool filters

Put filters after the mountpoint in the single-server form, before `--` for stdio. In the named form, put them after that server's `--server NAME URI` and before its `--command`.

- Repeat `--allow-tool PATTERN` to mount only tools that match at least one allow pattern.
- Repeat `--deny-tool PATTERN` to hide tools that match any deny pattern. Deny wins over allow.
- Use `--read-only-tools` once per server to mount only tools whose `annotations.readOnlyHint` is `true`. The server sets this hint, and mcpmount does not verify it. A server you do not trust can mark a write tool as read-only.

Patterns match the full MCP tool name before filename escaping. `*` matches any number of characters, including zero. `?` matches one Unicode scalar. All other characters are literal. Matching is case-sensitive, with no escaping or character classes. Quote patterns so the shell passes them as written.

```bash
mcpmount mount https://example.com/mcp /tmp/mcp --allow-tool 'list_*' --allow-tool 'get_*'
```

Filters decide which tools are mounted. Resources and skills are unchanged. `--policy-command` can still check each call.

## Serve a virtio-fs share

Install the `mcpfs` binary and Bash inside the Linux guest for executable tool and search scripts. On the host, run the virtio-fs backend with that guest binary's path and a socket in a private runtime directory.

```bash
socket="$XDG_RUNTIME_DIR/mcpfs.sock"
target/release/mcpfs-virtiofs \
  --guest-helper /usr/local/bin/mcpfs --uid 1000 --gid 1000 \
  https://developers.openai.com/mcp "$socket"
```

Pass the socket to a VMM's vhost-user virtio-fs device. For QEMU, these options add the device with the tag `mcpfs` to a VM configured with 2 GiB of RAM. Adjust the guest UID, GID, and memory size to fit your VM.

```text
-object memory-backend-memfd,id=mem,size=2G,share=on
-machine memory-backend=mem
-chardev socket,id=mcpfs,path=/path/to/mcpfs.sock
-device vhost-user-fs-pci,chardev=mcpfs,tag=mcpfs
```

Inside the guest, run `mount -t virtiofs -o ro mcpfs /mnt/mcp`. The backend uses the same single-server and named-server arguments as the FUSE CLI, with a socket path in place of the mountpoint. The guest UID and GID default to the daemon's effective IDs. A process that can execute the mounted tools can act with the backend's MCP credentials. [QEMU vhost-user backends](https://www.qemu.org/docs/master/system/devices/virtio/vhost-user.html)

Each daemon serves one VMM connection with a high-priority queue and a single request queue. Start a new daemon for a new connection. The guest validation used QEMU with shared memory and an externally managed socket.

For a resource whose size is learned on open, guest programs that use `sendfile` can see the initial zero size until the kernel refreshes its attributes. A direct read, such as `dd if=/mnt/mcp/resources/example`, fetches the bytes immediately.

## Crates

- `mcpfs` provides the common tool and search commands and the helper binary for guests.
- `mcpfs-fusefs` adapts the VFS to a local Linux FUSE mount.
- `mcpfs-virtiofs` adapts the VFS to guest filesystem requests on vhost-user queues.
- `mcpfs-vfs` owns MCP sessions, the namespace, resource and skill caches, open file handles, and tool result selection.
- `mcpfs-ioctl` maps the VFS to the Linux tool invocation ABI used by both adapters, to the DeviceIoControl ABI on Windows, and to the lookup-based call channel on macOS.
- `mcpmount` (directory `mcpmount/`) adapts the VFS to a WinFsp mount on Windows and to an NFS mount on macOS.

## Files and names

This section describes the Linux adapters. Windows escaping, metadata and limits are described in [docs/windows.md](docs/windows.md), and the macOS differences in [docs/macos.md](docs/macos.md).

For a server advertising `foo://a/b/c`, a `demo` skill, and a `do_stuff` tool:

```text
search
resources/foo/a/b/c
resources/skill/demo/SKILL.md
skills/demo/SKILL.md
skills/demo/references/guide.txt
tools/do_stuff
```

- **Resources** use cached bytes on open when available. A text response becomes UTF-8, a blob becomes its decoded bytes, and a multipart reply becomes a JSON array preserving the individual content blocks. An open fd keeps a consistent copy across seeks and partial reads. Until a file is opened, its size comes from the listing, or is zero if the server supplied none.
- **Skills** use the [MCP Skills extension](https://skills.extensions.modelcontextprotocol.io/). The driver follows paginated manifests, verifies advertised SHA-256 digests and sizes on open, and enumerates dynamic skills through `resources/directory/read` where available. Listed `skill://` resources are also visible under `skills/`. An extension-declared skill with another URI scheme lives at `skills/~scheme/<scheme>/…`. All skill files are ordinary, non-executable data.
- **Tools** are executable Bash scripts. Open one as text to read its name, description, and schemas in comments above the executable logic. Pass `--help` to print that information. Invocations write their result to stdout. A tool error or protocol error writes its result to stderr instead and exits with status 1, so stdout stays empty. Invalid input also yields a nonzero exit. In a Bash pipeline such as `tools/list_items | jq`, `set -o pipefail` keeps the tool's failure in the pipeline's exit status.
- **Names** preserve URI scheme, authority, and slash-separated path. Unsafe bytes, a literal percent or tilde, and dot segments use uppercase percent encoding. Empty components use `~empty`. Non-hierarchical URIs use `~opaque`. Query strings and fragments stay on the final component after `~suffix`. If a resource is also a parent (e.g. `foo://a/b` and `foo://a/b/c`), its own bytes live at `resources/foo/a/b/~value`. Overlong components and paths use SHA-256 names. The original URI and tool name are available as xattrs.
- **Discovery** runs once per server and follows pagination. Each of `resources/`, `skills/`, and `tools/` appears when it contains an entry. Remount to refresh names. Repeat `--resource URI` for concrete template instances. Prompts, sampling, interactive elicitation, and interactive OAuth flows have no filesystem mapping.

Discovery reserves space for up to 262,144 projected nodes across all servers in the mount. Each path reserves space for its parent directories and any merged view, so shared prefixes can make the estimate larger than the final inode count. If the catalog exceeds the limit, the mount fails during discovery.

All servers in a mount share a 64 MiB catalog budget. Discovery estimates the size of decoded entries and pagination cursors, and counts filesystem entries, generated tool scripts, and the search index against the same budget. If the catalog exceeds the budget, the mount fails to start. Total process memory can be higher while responses are in flight or temporary data is being built.

### Search the catalog

```bash
/tmp/mcp/search 'streaming'
/tmp/mcp/search --tools 'OpenAPI'
/tmp/mcp/search --resources --skills 'reference'
```

`search` matches a case-insensitive literal substring against names and advertised descriptions. It prints one path relative to the mount root per match. Scope flags can be combined, and the default searches all three namespaces. On a multi-server mount it prints paths from the merged views. Skills resolve to their `SKILL.md` files. Search reads the catalog snapshot locally, so it can run without making an MCP request. An empty result succeeds with no output.

### Tool arguments

Each tool's embedded help is limited to 64 KiB. If detailed help exceeds the limit, `--help` shows a short usage message. Named options have a separate limit. If their table is too large, pass a JSON object as an argument or on stdin.

These three commands send the same input to the search tool.

```bash
tool=/tmp/openai-docs/tools/search_openai_docs
"$tool" --query 'Responses API streaming' --limit=1
printf '%s\n' '{"query":"Responses API streaming","limit":1}' | "$tool"
"$tool" '{"query":"Responses API streaming","limit":1}'
```

Both `--name VALUE` and `--name=VALUE` work. String fields preserve their text, including leading zeroes. Pass numbers, booleans, nulls, arrays, and objects as JSON values. For example, `--items '[1,2]'` passes an array. Use `--name=--literal` for a value beginning with two dashes. For a field with no declared type, valid JSON becomes a JSON value and other text becomes a string.

For fields whose types depend on a schema pattern, reference, or conditional branch, pass a JSON object if help gives no named option.

With no arguments, a tool reads a JSON object from stdin. On a terminal it prompts you to enter JSON and press Ctrl-D. For a plain object schema with no declared parameters, such as `list_api_endpoints`, running the tool on a terminal or with empty stdin sends `{}`. Such a schema may still describe `additionalProperties` or set `maxProperties`, as long as it accepts an empty object. When `additionalProperties` also allows named options, help shows both the bare call and the call with options. Piped JSON still passes through. An explicit `-` always requires JSON on stdin.

A successful call prints `structuredContent` when present, including an explicit `null`. Otherwise it prints the `content` array. When that array contains only one unannotated text block, the script prints the text body verbatim. Tool and RPC errors print their JSON diagnostics.

JSON output defaults to one compact line. Add `--pretty` to indent it, or `--pretty=false` to select compact output. Both JSON modes preserve newlines inside strings as JSON escapes and end the document with a newline. Plain text keeps its original line endings.

Use `--` before a tool field named `help` or `pretty`. For example, `--pretty -- --pretty=false` indents output while sending `{"pretty":false}`, and `-- --help=topic` sends `{"help":"topic"}`.

### Mount cache

Each server keeps up to 256 entries and 16 MiB of resource and skill contents and MIME metadata in memory. Entries live for up to 30 seconds. A resource's shorter `ttlMs` takes precedence, including zero. Discovery builds each distinct skill file once per server. Its paths under `resources/` and `skills/` are hard links to the same inode. Repeated manifest declarations must agree on the file's digest and size. Each open file keeps its own snapshot across expiry and invalidation.

The driver updates a resource's modification time when an open observes different bytes. Reads of identical bytes preserve that timestamp, and they keep the last MIME type the server supplied when a later read omits it. Attribute lookups use the last observed metadata without fetching the resource.

Every tool invocation sends a separate MCP request. A tool call clears its server's cached resource and skill contents when it finishes. When a server supports resource subscriptions, the mount watches up to eight recently read, cacheable URIs per server. A resource update evicts that URI, and a resource list change clears the server's cache. The TTL governs freshness when a resource has no active watch. Remount to refresh names and tool schemas.

### Extended attributes

| Attribute | Value |
| --- | --- |
| `user.mcp.uri` | Original resource or skill-file URI |
| `user.mcp.mime_type` | Advertised MIME, updated by a read response when supplied |
| `user.mcp.name`, `user.mcp.description` | Advertised tool or resource name and optional description |
| `user.mcp.input_schema`, `user.mcp.output_schema` | JSON schemas; output schema when advertised |
| `user.mcp.frontmatter`, `user.mcp.digest` | Advertised skill entry metadata and per-file digest, where supplied |

`getfattr -d -m '^user\.mcp\.' PATH` lists metadata. Linux limits individual xattrs to 64 KiB.

## Invocation ABI

This section describes the Linux ioctl ABI. Windows uses DeviceIoControl, described in [docs/windows.md](docs/windows.md). macOS uses lookups and reads on the mount, described in [docs/macos.md](docs/macos.md).

Help is embedded in each script as literal data. Bash builtins handle help and split command-line options. The same local mcpfs binary encodes the values as one JSON object and opens the mounted script read-only. The daemon selects the tool by inode. Keep the binary at its original path while mounted.

| ioctl | Linux encoding | Operation |
| --- | --- | --- |
| APPEND | `_IOW('M', 0x70, char[4096])` | Append up to 4,092 JSON bytes. The first four bytes are a little-endian length. |
| RUN | `_IO('M', 0x71)` | Seal the arguments and resolve one invocation. Returns 1 for JSON success, 2 for a tool or RPC error, and 3 for verbatim text encoded as a JSON string. Older daemons return 0 with the status in the result JSON. |
| NEXT | `_IOR('M', 0x72, char[4096])` | Read the next framed chunk of compact JSON. A zero length means EOF. |

The kernel copies fixed-size frames between the helper and daemon. Arguments are limited to 8 MiB. Results span as many frames as needed. Independent opens have independent state. Reading or inspecting a script never invokes its tool. mcpfs starts cancelling an MCP resource read or tool call after the request timeout, 5 seconds by default, without a response. Cancellation is best effort: a timed-out tool may already have changed remote state, and a server that resumes reading may still run it. Streamable HTTP limits each JSON response body and SSE event to 16 MiB.

Tool invocations and resource fetches run independently of the FUSE request dispatcher. Directory listings, metadata, and reads from open files can proceed while an MCP request is pending. The server determines how it handles concurrent requests.

Each virtio-fs connection admits up to eight deferred opens and eight tool calls at once. It supports up to 1,024 open files, 64 MiB of open resource snapshots, and a separate 64 MiB for buffered tool input and output. A resource snapshot counts against the limit for each open handle, even when it shares cached bytes. The guest receives `EAGAIN` when deferred work slots are full, `EMFILE` when the open-file limit is reached, and `ENOSPC` when a byte budget is exhausted. Closing a file releases its snapshot and any unread tool output. Draining tool output also frees its buffer. `RUN` can return `ENOSPC` after the remote tool has executed if there is insufficient room to buffer its result.

## Tests

The test suite starts its own MCP servers with Python 3. Run the workspace tests and Rust checks from the repository root.

```bash
cargo test --workspace --locked
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
```

The virtio-fs integration test sends filesystem operations and a tool invocation through shared guest memory and real vhost-user queues. It runs without a VM. Run the live FUSE test separately on a host with `/dev/fuse` and `fusermount3`.

```bash
cargo test --locked -p mcpfs-fusefs --test linux_mount -- --ignored
```

On Windows, the same workspace commands run the portable tests. The live WinFsp tests need the WinFsp runtime, Python 3.11 through the `py` launcher, Git for Windows in `C:\Program Files\Git`, and a free drive letter from `M:` to `Z:`. Before the first mount they build `mcpfs.exe` and put it next to the adapter.

```powershell
cargo test --locked -p mcpmount --test windows_mount -- --ignored
```

On macOS, the workspace commands run the portable tests. The vendored NFS server is outside the workspace and has no lock file of its own, so its tests run with a separate command. The live NFS test needs Python 3 and builds `mcpfs` before the first mount.

```bash
cargo test --manifest-path third_party/nfs3_server/Cargo.toml
cargo test --locked -p mcpmount --test macos_mount -- --ignored
```

## Changes from upstream

mcpmount changes openai/mcpfs at commit [48b359f](https://github.com/openai/mcpfs/commit/48b359f59fb58b7d679594d42dadaa205fd2e62c) as follows. Fixes taken from open upstream pull requests link to them.

Windows only:

- `mcpmount` mounts servers on a drive letter or a new directory. `mcpmount unmount PID` stops a mount started in the background.
- `mcpfs.exe` is the tool and search shim. Tools run through the DeviceIoControl ABI described in [docs/windows.md](docs/windows.md).
- Names are made safe for Windows. Stdio servers are found through `PATH` and `PATHEXT` and run in a Job Object, so the whole process tree stops on unmount.
- `scripts/release-windows` builds the Windows zip and the source zip of a release.
- A stdio request cancelled before it was written is dropped from the write queue. A request already being written is followed by its cancellation.

macOS only:

- `mcpmount` mounts servers through the system NFS client. It serves a read-only NFSv3 export over a private Unix socket, as described in [docs/macos.md](docs/macos.md). `mcpmount unmount PID` stops a mount started in the background.
- `mcpfs` calls tools through lookups and reads on the mount instead of ioctl, so the Linux tool scripts and search work unchanged.
- The stdio transport handles cancellation as on Windows and runs the server in its own process group. Unmounting stops the processes left in that group.
- `third_party/nfs3_server` is a modified copy of nfs3_server 0.11.1. Its changes are listed in its MODIFICATIONS.md.
- `scripts/release-macos` builds the macOS zip of a release.

Shared code, which also changes Linux:

- Every mount command and `scripts/mount` accept `--request-timeout SECONDS`. The default stays 5 seconds. A missing, invalid or repeated value is rejected. A named server can set its own deadline among its options. In 0.2.0 that position set the deadline for the whole mount. Per-server deadlines are from [openai/mcpfs#31](https://github.com/openai/mcpfs/pull/31), for [openai/mcpfs#29](https://github.com/openai/mcpfs/issues/29).
- The request deadline also covers sending the request. A tool call, resource read or subscription returns at the deadline even when a stdio server stops reading its input. If the client has already queued a tool call or resource read, a timeout tries to send its cancellation in the background for up to 2 seconds.
- Startup handles a `server/discover` reply that arrives after the fallback to `initialize`. Only stdio reuses it to finish the handshake, as described in [Mount multiple servers](#mount-multiple-servers). When connection negotiation fails, a late `server/discover` error is added to its diagnostic, and closing the failed connection takes at most 3 seconds.
- Stopping a stdio server allows 3 seconds in total for closing its transport and for the process to exit, then kills the process. Upstream waits for the transport to close without a time limit.
- `search --help` reports a failed write to stdout as an error instead of panicking. Diagnostics from the shared VFS core ignore a closed stderr. The FUSE and virtio-fs adapters print as upstream, except that `mcpfs-fusefs`, like `mcpfs`, ignores a closed stderr when it prints the error it exits with.
- A server that declares the skills extension with empty settings mounts with `directoryRead` treated as false. Upstream panics during discovery.
- `.gitattributes` checks out text files with LF line endings, so the bash scripts also work from a Windows checkout.
- A resource read or tool call whose caller stops waiting, for example after an interrupted read, is cancelled as after a timeout. No cancellation is sent if the response has already arrived. The resource cache forgets a read that all its callers abandoned.
- A tool call clears the server's resource cache however it ends, including when its caller stops waiting. From [openai/mcpfs#19](https://github.com/openai/mcpfs/pull/19).
- `search` exits with status 0 when its reader closes the pipe while it prints matches, for example in `search query | head -1`. From [openai/mcpfs#13](https://github.com/openai/mcpfs/pull/13).
- Search matches a resource by its full URI as well as by its name, including after the resource moved to `~value`. From [openai/mcpfs#9](https://github.com/openai/mcpfs/pull/9).
- The tool helper flushes the result it prints, so a failed write changes its exit status. From [openai/mcpfs#6](https://github.com/openai/mcpfs/pull/6).
- When a tool's named options are derived from its schema, a local `$ref` is percent-decoded before the JSON Pointer lookup. From [openai/mcpfs#21](https://github.com/openai/mcpfs/pull/21).
- The HTTP transport matches the JSON and SSE media types of a response exactly and case-insensitively, with parameters allowed. From [openai/mcpfs#14](https://github.com/openai/mcpfs/pull/14).
- A `nextCursor` that is neither a string nor null fails the listing instead of ending it. From [openai/mcpfs#18](https://github.com/openai/mcpfs/pull/18).
- `--bearer-token-command PROGRAM` gets an HTTP server's bearer token from a program, keeps it until it expires and renews it after an HTTP 401, as described in [Bearer token command](#bearer-token-command). From [openai/mcpfs#26](https://github.com/openai/mcpfs/pull/26).
- `--policy-command PROGRAM` lets a program allow or block each tool call, as described in [Tool call policy](#tool-call-policy). Use `--policy-timeout SECONDS` to change the 5-second limit. The policy command comes from [openai/mcpfs#25](https://github.com/openai/mcpfs/pull/25).
- Per-server [tool filters](#tool-filters) control which tools appear on the mount.
- A tool error or protocol error prints its result to stderr instead of stdout, so a filter such as `jq` or `grep` in a pipeline never takes it for data. The exit status stays 1.
- The single-server form rejects `stdio://` without `-- PROGRAM` and a `--` after an HTTP URI, as the named form does. From [openai/mcpfs#17](https://github.com/openai/mcpfs/pull/17).
- A resource read whose bytes are unchanged keeps the MIME type of the previous read when the server omits it. From [openai/mcpfs#16](https://github.com/openai/mcpfs/pull/16).
- Named options are derived from a tool schema whose root is a local `$ref` and from `allOf` branches with compatible types. From [openai/mcpfs#23](https://github.com/openai/mcpfs/pull/23) and [openai/mcpfs#24](https://github.com/openai/mcpfs/pull/24).
- A tool whose schema declares no properties but accepts an empty object can be called without input, as described in [Tool arguments](#tool-arguments). Its help shows the bare call next to named options. From [openai/mcpfs#20](https://github.com/openai/mcpfs/pull/20) and [openai/mcpfs#22](https://github.com/openai/mcpfs/pull/22). Unlike [openai/mcpfs#20](https://github.com/openai/mcpfs/pull/20), a schema with declared optional properties still needs explicit input.
- rmcp is updated from 3.6.0 to 3.12.1, which no longer depends on `chrono`. mcpmount keeps its own HTTP response limits on every path and leaves automatic replacement of expired HTTP sessions off, so a tool call is never sent twice. A tool reply without `content` prints `[]`, as with rmcp's own client. As with 3.6.0, a server's SSE `retry` interval is at least one second, and an SSE reconnect that still gets HTTP 401 after `--bearer-token-command` renewed the token keeps retrying with backoff. From [openai/mcpfs#33](https://github.com/openai/mcpfs/pull/33).
- The test MCP server has extra modes behind explicit flags.

Linux adapters, scripts and examples:

- `mcpfs-fusefs mount --help`, `scripts/mount --help` and `scripts/unmount --help` print usage without mounting or unmounting. `mcpmount unmount --help` does the same on Windows and macOS. From [openai/mcpfs#5](https://github.com/openai/mcpfs/pull/5) and [openai/mcpfs#12](https://github.com/openai/mcpfs/pull/12).
- A local FUSE mount writes the Bash it found at mount time into the tool scripts' first line, so tools also work on systems without `/bin/bash`, such as NixOS. It uses `/bin/bash` when that exists and otherwise the first `bash` on `PATH`. If it finds neither, the mount still starts and scripts keep `/bin/bash`. virtio-fs scripts keep `/bin/bash`. From [openai/mcpfs#32](https://github.com/openai/mcpfs/pull/32), for [openai/mcpfs#30](https://github.com/openai/mcpfs/issues/30).
- `mcpfs-virtiofs` names the option whose value is missing in `--uid` and `--gid` errors, and accepts tool ioctls from 32-bit guests that set the compat flag. From [openai/mcpfs#7](https://github.com/openai/mcpfs/pull/7) and [openai/mcpfs#8](https://github.com/openai/mcpfs/pull/8).
- The QEMU demos use `-cpu max` and 1 GiB of memory. The FUSE demo checks its prerequisites before building, and the Cargo demo targets fail when their executable is missing or ambiguous. From [openai/mcpfs#28](https://github.com/openai/mcpfs/pull/28), for [openai/mcpfs#27](https://github.com/openai/mcpfs/issues/27), [openai/mcpfs#10](https://github.com/openai/mcpfs/pull/10) and [openai/mcpfs#11](https://github.com/openai/mcpfs/pull/11).

Modified upstream source and manifest files carry a one-line notice. `Cargo.lock` is generated, and this README describes its own changes.

## License

Copyright (c) 2026 OpenAI. mcpfs is licensed under the [Apache License, Version 2.0](LICENSE).

The changes in mcpmount, including the Windows and macOS adapters, are copyright (c) 2026 Xopoko and are licensed under the same license.

The Windows release executable `mcpmount.exe` statically links the [winfsp](https://crates.io/crates/winfsp) and [winfsp-sys](https://crates.io/crates/winfsp-sys) crates, which are licensed under GPL-3.0. That executable is therefore distributed under the GNU General Public License, version 3, in [LICENSE-GPL-3.0.txt](LICENSE-GPL-3.0.txt). Each [release](https://github.com/Xopoko/mcpmount/releases) offers `mcpmount-VERSION-source.zip` next to the Windows zip: the source at the release tag with every Rust dependency vendored, from which the executables are built offline as described in [Release build](docs/windows.md#release-build). `mcpmount.exe` and that source taken as a whole are distributed under GPL-3.0, and the mcpmount code in it keeps its Apache 2.0 license. Both zips include `THIRD-PARTY-NOTICES.txt` with the licenses of the Rust crates the executables are built from, and every vendored crate keeps its own license files in the source zip. The vendored `winfsp-sys` crate ships WinFsp DLLs, import libraries and headers, and that file links their WinFsp source release. `mcpfs.exe` does not link GPL code.

The macOS executables link no GPL code. They include a modified copy of [nfs3_server](https://github.com/Vaiz/nfs3), licensed under the BSD 3-Clause License in [third_party/nfs3_server/LICENSE](third_party/nfs3_server/LICENSE). The macOS zip includes `THIRD-PARTY-NOTICES.txt` for the crates it is built from.

WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos, [github.com/winfsp/winfsp](https://github.com/winfsp/winfsp). It is installed separately under its own license.
