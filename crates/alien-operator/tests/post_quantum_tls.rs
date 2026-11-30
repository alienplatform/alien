//! The process-wide TLS provider selected at startup prefers the hybrid X25519MLKEM768 key exchange.

use rustls::{crypto::CryptoProvider, NamedGroup};

#[test]
fn startup_provider_prefers_the_hybrid_group() {
    alien_operator::cli::install_tls_provider();
    let provider = CryptoProvider::get_default().expect("a default provider is installed");
    assert_eq!(provider.kx_groups[0].name(), NamedGroup::X25519MLKEM768);
}
