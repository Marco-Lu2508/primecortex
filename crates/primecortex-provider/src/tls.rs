//! One crypto library for every encrypted connection of the process.
//!
//! The dependencies bring two of them (`ring` and `aws-lc-rs`), and rustls
//! then refuses to pick one: it panics at the first `wss://` connection.
//! `reqwest` chooses for itself, so only WebSockets are affected.

/// Choose the crypto library. Cheap to call again; every function that
/// opens a WebSocket calls it, so no program can forget it.
pub fn choose_tls() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        // An error means that the program chose one before.
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    });
}
