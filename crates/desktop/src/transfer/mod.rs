pub mod atomic_file;
/// Offline verification of the server-minted device-to-device transfer token.
///
/// The sender presents it on the direct-connection handshake; the receiver
/// checks it against the backend's public key without calling the backend.
pub mod auth;
/// The durable chunk-write core, shared by the v1 HTTP handler and the v2
/// framed session. One implementation of the write order, so the two protocols
/// cannot drift apart on it.
pub mod chunk_sink;
pub mod chunker;
pub mod cleanup;
/// Per-chunk compression, applied after the chunk is read and before it is
/// sealed. Negotiated, so a peer that does not advertise it keeps the frozen v1
/// wire.
pub mod compression;
pub mod constants;
// The frozen v1 crypto and the v2 crypto beside it. Both carry their own
// module docs; what matters here is that they are two modules and not one with
// a flag, so that neither can reach into the other's key derivation.
pub mod crypto;
#[cfg(feature = "protocol-v2")]
pub mod crypto_v2;
pub mod errors;
/// The v2 wire framing. Gated with the rest of v2: it names the v2 AEAD's
/// nonce and tag widths, so it has nothing to say in a build that cannot
/// speak v2.
#[cfg(feature = "protocol-v2")]
pub mod frame;
/// Hex SHA-256 of bytes and files. One implementation for every side of a
/// transfer.
pub mod hash;
pub mod http_client;
pub mod integrity;
pub mod manager;
pub mod manifest;
pub mod merger;
/// The live network-path report written at start and kept current while a
/// transfer runs.
pub mod network_report;
pub mod persist;
pub mod progress;
/// The per-transfer performance report: what the transfer did, written down
/// once when it ends.
pub mod report;
mod report_store;
/// The end-to-end suite: the real sender against the real receiver, interrupted
/// every way it can be.
#[cfg(test)]
mod resumability_tests;
pub mod resume;
pub mod retry;
pub mod scanner;
pub mod scheduler;
/// The seam between the transfer engine and whichever protocol carries a
/// transfer. `LegacyV1Session` is the frozen v1 wire behind that seam.
pub mod session;
pub mod state;
mod state_persister;
/// The optional transport manifest on ACCEPT and the sender's choice of path
/// from it. Absent entirely from an old receiver, in which case the sender is
/// unchanged.
pub mod transport_manifest;
pub mod upload;
pub mod writer;
