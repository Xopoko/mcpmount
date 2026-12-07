# mcpmount on macOS

On macOS mcpmount uses the NFS client built into the system. `mcpmount` serves a read-only NFSv3 export over a private Unix socket and mounts it with `/sbin/mount_nfs` as the current user. It needs no kernel extension, no macFUSE and no administrator rights. Mounting needs macOS 26 or later, the first release with `funmount`. It was tested on macOS 27 on Apple silicon. The layout, the Bash tool scripts and the search command are the Linux ones.

## Pieces

| Piece | Linux | macOS |
| --- | --- | --- |
| Filesystem adapter | `mcpfs-fusefs`, `mcpfs-virtiofs` | `mcpmount` (crate `mcpmount/`) serving NFSv3 to the system client |
| Tool file | Bash script that calls the helper | the same Bash script |
| Tool invocation | `ioctl` APPEND / RUN / NEXT on the opened script | lookups and reads under the hidden `.~call` directory of the same mount |
| Helper | `mcpfs` helper, or the adapter binary itself | `mcpfs`, located next to `mcpmount` |
| Names | POSIX naming | POSIX naming, case-sensitive |

The NFS server is a modified copy of [nfs3_server](https://github.com/Vaiz/nfs3) 0.11.1 in `third_party/nfs3_server`, licensed under BSD-3-Clause. Its changes are listed in [MODIFICATIONS.md](../third_party/nfs3_server/MODIFICATIONS.md).

## Mounting

```bash
mcpmount mount https://developers.openai.com/mcp ~/openai-docs
mcpmount mount ~/mcp --server docs https://developers.openai.com/mcp --server local stdio:// --command python3 server.py
```

- Keep `mcpfs` next to `mcpmount`. The tool scripts call `mcpfs` by its absolute path, so leave both files in place while a mount is active.
- The mountpoint is an empty directory owned by the current user, or a new directory inside an existing one. mcpmount creates a missing directory and removes it after unmounting if it is still the same directory. If opening the newly created directory fails, it is left in place. A symbolic link is rejected. mcpmount checks the directory's device and inode right before mounting, mounts with `nofollow` and verifies that the volume covers the checked directory.
- The mount is read-only and runs in the foreground. Ctrl+C, SIGTERM, SIGHUP, `mcpmount unmount PID` or `umount MOUNTPOINT` stops it. When the volume is ready, mcpmount writes `Mounted PATH (PID N)` to stderr. If the volume is unmounted from outside, mcpmount notices and exits.
- Arguments after the mountpoint are the same as on Linux and are parsed by the shared `parse_mount`. Put `--request-timeout SECONDS` after `mount` to set the default deadline for `resources/read` and `tools/call` (5 seconds). Within a named server's options, put the flag before `--command` to override the default for that server.
- An HTTP server can use `--bearer-token-command PROGRAM` to refresh its bearer token. Put it after the URI and mountpoint, or in one named server's options. The program takes no arguments or stdin and prints a token or `{"token":"…","expires_in":SECONDS}`. It has ten seconds to exit successfully. The mount stops its process group on exit, timeout or cancellation, reads up to 64 KiB of stdout and discards stderr so credentials written there stay out of diagnostics.
- Put `--policy-command PROGRAM` after `mount` and before the URI or mountpoint to check every tool call. The policy runs in its own process group and reads one JSON document on stdin, bounded to 8 MiB including the call metadata. The complete write and a successful exit must finish within five seconds by default. Add `--policy-timeout SECONDS` with the policy command to change the limit. Fractional seconds are allowed up to 300. A nonzero exit can report a reason on the first line of stdout. Closing the tool handle while the policy is running stops the process group. The mounting process's bearer-token variables are removed from the policy environment.
- Put `--allow-tool PATTERN`, `--deny-tool PATTERN` and `--read-only-tools` after the mountpoint and before `--`, or after a named server's URI and before `--command`.
- Each mount has a private runtime directory `mcpmount-PID.XXXXXX` under `$TMPDIR` (or the system temporary directory if unset), created with mode 0700. mcpmount falls back to `/tmp` (shown as `/private/tmp`) only if the full path to `control.sock` under the canonical temporary directory exceeds 103 bytes. Other failures under `$TMPDIR` are errors. The directory holds `nfs.sock` for NFS and `control.sock` for `mcpmount unmount PID`, both with mode 0600, and is removed on exit. The unmount client and the daemon check that the other side runs as the same user. There is no TCP listener.
- The NFS server accepts only `AUTH_SYS` requests whose UID is the mounting user's or 0. Together with the private socket this keeps other local users out.
- The volume is mounted with `vers=3,proto=ticotsord,ro,nobrowse,nofollow,locallocks,rdirplus,soft,intr,timeo=10,retrans=5,deadtimeout=10,retrycnt=0,actimeo=1,mutejukebox`. `nobrowse` keeps it out of the Finder sidebar. It appears in `mount` as an `nfs` volume whose source is the socket path.
- Stdio servers run in their own process group. Shutdown refuses new MCP calls, cancels running work and fails pending resource reads before unmounting through a checked descriptor of the volume root. mcpmount retries while the volume is still mounted, with one unmount call at a time and an ordinary attempt before a forced one. The NFS server stays up until the volume is gone. A further Ctrl+C, SIGTERM or SIGHUP after a failed attempt stops the retries and exits. mcpmount then closes the MCP sessions. If a stdio server has not exited 3 seconds after its input is closed, mcpmount kills the server and its process group. Processes that the server moved to another process group or session are the server's to stop.

## Layout and names

The layout and names match Linux: `search`, `tools/`, `resources/`, `skills/`, and per-server directories in named mounts. Differences:

- Names are case-sensitive on the volume, even when the disk around it is case-insensitive APFS.
- Extended attributes are not exposed, since NFSv3 has none. A tool's name, description and schemas are in its script text and in `--help`.
- Every directory entry is its own file. A skill file that Linux exposes as hard links under `resources/` and `skills/` appears here as two files with the same content.
- The root holds a hidden directory `.~call` for tool calls. It is never listed and cannot clash with a published name, because the POSIX naming escapes `~`.

## Files and sizes

The macOS NFS client reads a file only up to the size it was told and never reads a file whose size is zero. Many MCP servers list resources without a size, so mcpmount reads a resource when the client asks for its attributes and reports the exact size of that snapshot.

- An attribute request for a resource or skill file fetches its contents unless a recent snapshot exists. A snapshot is reused while it is less than a second old or was read within the last second. Reads keep using a snapshot for 2 seconds after the reply that reported its size was sent. If a newer snapshot is fetched meanwhile, mcpmount reports it only after that hold ends. Later reads use the new snapshot, including reads through file descriptors that were already open.
- The client caches attributes for one second. Directory listings include a resource's attributes only when the current snapshot can be reused and no older snapshot's size is still held. Otherwise the client asks for the attributes.
- Up to six resources are fetched at once and up to 24 more wait for a slot. Up to six requests at a time wait for a snapshot. The server answers "try again later" (`NFS3ERR_JUKEBOX`) when it cannot keep waiting or the fetch queue is full. An accepted fetch can continue until its server's request timeout, capped at 34 seconds including the wait for a slot. When the queue is full, a later retry can start the fetch.
- A resource attribute request waits up to 3 seconds for a snapshot or for the previous size hold to end, capped by its server's request timeout. A "try again later" reply in either case opens an 18-second reuse window for a ready snapshot while the reply is queued and renews it for 18 seconds after the reply is sent. The client retries after 4, 8 and 16 seconds and can give up sooner. In tests, some reads failed with "Operation timed out" after about 20 seconds. For a server that takes about 16 seconds, use `mcpmount mount --request-timeout 25 URI MOUNTPOINT`. A failed fetch returns an I/O error.
- Directories and generated scripts are served locally. Tool and search scripts use the full NFS snapshot window.

## Tool calls

A tool script runs `mcpfs invoke "$0"` with the encoded arguments, as on Linux. On macOS the helper calls the tool through file system operations on the same mount, so tools also work in sandboxes that allow reading the mount but deny network and Unix socket access. This was checked with `codex sandbox`.

The helper opens the script, takes its file ID and the mount root from `fstat` and `fstatfs`, and looks up names under `<root>/.~call`:

1. `<file-id>.<32 hex digits>` opens a session for that tool. Repeating the lookup is harmless.
2. `<k>.<base64url>` appends the k-th chunk of the JSON arguments. A repeated chunk is ignored and a gap is an error. Arguments are limited to 8 MiB.
3. `run.<count>` seals the arguments and starts the call. Invalid JSON ends the call with status `2`.
4. `wait.<i>`, with a new `i` each time, waits up to 500 ms. "No such file" means the call is still running.
5. Reading `result` returns a little-endian `i32` status followed by the result. The statuses are the Linux RUN statuses.
6. `close` ends the session.

A mount allows 128 sessions and 8 running calls. A running call whose helper stops waiting for 2 seconds, for example after Ctrl+C, is cancelled. A finished or idle session expires after 10 seconds. Tool calls use their server's request timeout, independently of the NFS retry window. Output formatting, `--pretty` and exit codes come from the shared Linux helper code.

### Limits

The 64 MiB budget covers buffered arguments and results. Over stdio, parsed arguments count until the write completes or is skipped. The serialized JSON-RPC buffer is outside the budget. A write to a stdio server that stops reading keeps its reservation and memory until the server reads it or the mount stops. Such servers can use up the budget. Over HTTP, the MCP client library also keeps a copy of the arguments and the serialized request body while the POST is in flight, outside the budget. Decoded MCP responses are counted once written into the result buffer.

## Build and test

The build needs Rust stable and the Xcode command line tools. Mounting needs Python 3 only for the test server.

```bash
cargo build --locked --release -p mcpmount -p mcpfs
cargo test --workspace --locked
cargo test --manifest-path third_party/nfs3_server/Cargo.toml        # vendored NFS server
cargo test --locked -p mcpmount --test macos_mount -- --ignored   # live NFS mount
```

The vendored NFS server is outside the workspace and has no lock file of its own, so its tests run with a separate command. The live test builds `mcpfs`, mounts the bundled test server in a temporary directory, runs tools, reads resources and unmounts. The FUSE and virtio-fs binaries compile to stubs on macOS.

## Release build

`scripts/release-macos VERSION COMMIT OUTDIR` builds the macOS zip on a Mac from a git checkout. It exports the commit, vendors every Rust dependency, writes `THIRD-PARTY-NOTICES.txt` for the macOS target and builds both executables offline for `aarch64-apple-darwin`. The zip contains `mcpmount`, `mcpfs`, `LICENSE`, `NOTICE`, `README.md`, this note, `THIRD-PARTY-NOTICES.txt`, and the license and change list of nfs3_server under `third_party/nfs3_server/`, with a SHA-256 file next to it. The script publishes both files without replacing existing ones. The source zip of a release comes from `scripts/release-windows` and is the same for both platforms.

The executables are signed ad hoc and are not notarized. A zip downloaded with a browser is quarantined, and macOS then refuses to run the binaries. Download it with `curl -LO`, or run `xattr -d com.apple.quarantine mcpmount mcpfs` after unpacking.
