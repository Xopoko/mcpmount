# nfs3_server 0.11.1

Source is the [crates.io release](https://crates.io/crates/nfs3_server/0.11.1), under BSD-3-Clause. The dependency on `nfs3_types` is pinned to 0.5.3.

- `NfsStreamServer` serves an accepted async stream so the caller can use a private Unix listener.
- Read-side handlers carry JUKEBOX and IO out of post-operation attribute collection. Read-only ACCESS preserves execute permission only on executable entries. MOUNT advertises AUTH_NULL only if the adapter accepts it.
- READ calls `read_with_attributes` for one coherent result. Its default retains the separate attribute and data calls, and `ReadOnlyAdapter` forwards overrides.
- Read-only exports return procedure-specific ROFS responses for all mutations before resolving any file handles or names, including LINK and MKNOD.
