# Architectural Decisions

## Tauri for the desktop shell
React provides the UI while Rust owns privileged process, key, filesystem, and large-file operations. This is appropriate for desktop constraints, but the IPC façade should remain narrow.

## Clerk for user identity
The frontend delegates user sessions to Clerk and mirrors the access token into Rust for WebSocket and transfer-related control. This avoids implementing password auth locally, but creates two token consumers and requires consistent refresh/revocation handling.

## Cloudflared for remote reachability
Remote transfer uses a bundled Cloudflared tunnel process. This simplifies NAT traversal but introduces sidecar lifecycle, credential, update, and observability concerns.

## X25519 plus AES-GCM for transfer payloads
The implementation uses ephemeral sender X25519, receiver device X25519, HKDF-SHA256, and per-chunk AES-GCM nonces. This is a reasonable payload-protection primitive set, but peer/session authentication and replay binding remain incomplete in visible code.

## SQLite for local transfer metadata
SQLite stores file paths and sizes in app data. This supports restart-independent metadata lookup but does not yet persist active transfer state or chunk completion.

## No fsync on the chunk acknowledgement path
A chunk is acknowledged once its `.part` is written and its entry is recorded in memory. The `.part` is a plain write (no temporary, no rename, no fsync), and the journal line's fsync happens in the background, batched. This trades "ack means durable" for "ack means written and recorded, re-verified before the chunk counts": a crash or power loss costs a resend of the chunks that did not reach the disk, never a chunk that is counted without its bytes. Because an unsynced write can leave a full-length file whose data was lost, the mtime fast path is not persisted — replayed entries are hashed. The manifest and all state files keep temp+fsync+rename.

## Completion check gated on the file's last chunk
`accept` reports whether the chunk brought the file's recorded count to its total, and v1 calls `finish` — which takes the per-transfer lock — only for that chunk. Every other ACK skips it. The count is the manifest's O(1) per-file `recorded_counts`, maintained under the same lock as the entries, and the gate uses `>=` so a rewritten duplicate of a counted index still drives repairs.

## Steady-state chunk ACK micro-costs
On the per-chunk path: the parts directory is created once per file (remembered on the download state) instead of `create_dir_all` per chunk; `write_part` returns the mtime read from its own handle instead of a second `metadata` call; the telemetry headers are sampled (first chunk, then every 8th) instead of built every chunk, which also removes a manifest lock per chunk; and the "assembly refused" latch is a per-transfer `AtomicBool` instead of a lock on a process-wide set. SHA-256 stays on v1 because the v1 manifest records SHA-256 digests; BLAKE3 would require a v2 manifest format.

## Recommended decisions to record next

Define the receiver authentication protocol, transfer expiry/replay model, shutdown contract, filesystem containment policy, supported resource packaging matrix, and test ownership between frontend, Rust, and external backend teams.
