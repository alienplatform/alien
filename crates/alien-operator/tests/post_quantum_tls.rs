//! The TLS provider this crate selects prefers the hybrid X25519MLKEM768 key exchange.

use rustls::{crypto::aws_lc_rs, NamedGroup};

#[test]
fn provider_prefers_the_hybrid_group() {
    let provider = aws_lc_rs::default_provider();
    assert_eq!(provider.kx_groups[0].name(), NamedGroup::X25519MLKEM768);
}
