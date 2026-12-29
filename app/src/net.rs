/// ureq is built without a TLS provider (aws-lc embeds build paths): install `ring` once.
#[allow(deprecated)]
pub fn ensure_tls() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}
