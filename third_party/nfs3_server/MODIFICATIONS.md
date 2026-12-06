# nfs3_server 0.11.1

Source is the [crates.io release](https://crates.io/crates/nfs3_server/0.11.1), under BSD-3-Clause. The dependency on `nfs3_types` is pinned to 0.5.3.

- `NfsStreamServer` serves an accepted async stream so the caller can use a private Unix listener.
- Incoming RPC records and encoded replies are limited to 2 MiB each. This leaves room for the default 1 MiB NFS data transfer plus protocol headers. An oversized record closes the connection as soon as its fragment header is read. READ, READDIR and READDIRPLUS also limit how much data they request or collect.
- The RPC decoder checks opaque authentication fields and AUTH_SYS data against the remaining bytes before allocating. RFC 5531 limits each authentication body to 400 bytes, the machine name to 255 bytes and the group array to 16 entries. NFS and MOUNT validate opaque arguments before calling the `nfs3_types` decoders. MOUNT paths follow the 1024-byte limit in RFC 1813.
- Unsupported credential or verifier flavors receive `MSG_DENIED/AUTH_ERROR` with the original XID. `AUTH_TOOWEAK` indicates that the server does not accept the requested authentication mechanism (RFC 5531 §9). MOUNT advertises AUTH_NULL only if the adapter accepts it.
- Each connection has 16 request slots, held through reply transmission. The reader can buffer one additional record while waiting for a slot. Handlers run within `serve`, with a separate bounded reply queue so reading can continue during writes. A write error or a 5-second frame write deadline closes the stream. At read EOF, any partial record is discarded. Accepted requests and their replies have up to 10 seconds total, leaving time for mcpmount's resource fetch wait and the final write.
- Read-side handlers carry JUKEBOX and IO out of post-operation attribute collection. Read-only ACCESS preserves execute permission only on executable entries and returns STALE when its attribute lookup finds a stale handle. READLINK obtains attributes only after a successful link read.
- READ calls `read_with_attributes` for one coherent result. The `read_with_attributes` and `fsinfo` defaults preserve upstream's optional attribute behavior. The mcpmount adapter overrides both and propagates NFS3ERR_IO. `ReadOnlyAdapter` forwards the overrides.
- Read-only exports validate mutation arguments before returning the procedure-specific ROFS result. Invalid arguments receive RPC GARBAGE_ARGS. Valid arguments never reach a filesystem mutation or file handle lookup on a read-only export.
- Removed dead commented-out code from the READDIRPLUS and filesystem utility implementations.
- Connection deadline tests use Tokio's virtual clock.
