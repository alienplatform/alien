//! The TLS provider this crate selects prefers the hybrid X25519MLKEM768 key exchange and still
//! completes a handshake with a peer that only offers X25519.

use std::sync::Arc;

use rustls::{
    crypto::{aws_lc_rs, CryptoProvider},
    pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName},
    ClientConfig, ClientConnection, NamedGroup, RootCertStore, ServerConfig, ServerConnection,
};

fn server_config(provider: CryptoProvider) -> (ServerConfig, CertificateDer<'static>) {
    let key = rcgen::KeyPair::generate().unwrap();
    let certificate = rcgen::CertificateParams::new(vec!["localhost".into()])
        .unwrap()
        .self_signed(&key)
        .unwrap();
    let config = ServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![certificate.der().clone()],
            PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
        )
        .unwrap();
    (config, certificate.der().clone())
}

/// Runs a TLS handshake in memory and returns the key exchange group the client negotiated.
fn negotiated_group(server_provider: CryptoProvider) -> NamedGroup {
    let (server, root) = server_config(server_provider);
    let mut roots = RootCertStore::empty();
    roots.add(root).unwrap();
    let client = ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();

    let mut client =
        ClientConnection::new(Arc::new(client), ServerName::try_from("localhost").unwrap())
            .unwrap();
    let mut server = ServerConnection::new(Arc::new(server)).unwrap();
    while client.is_handshaking() || server.is_handshaking() {
        let mut buffer = Vec::new();
        client.write_tls(&mut buffer).unwrap();
        if !buffer.is_empty() {
            server.read_tls(&mut buffer.as_slice()).unwrap();
            server.process_new_packets().unwrap();
        }
        let mut buffer = Vec::new();
        server.write_tls(&mut buffer).unwrap();
        if !buffer.is_empty() {
            client.read_tls(&mut buffer.as_slice()).unwrap();
            client.process_new_packets().unwrap();
        }
    }
    client.negotiated_key_exchange_group().unwrap().name()
}

#[test]
fn provider_prefers_the_hybrid_group() {
    let provider = aws_lc_rs::default_provider();
    assert_eq!(provider.kx_groups[0].name(), NamedGroup::X25519MLKEM768);
}

#[test]
fn handshake_with_a_post_quantum_server_uses_the_hybrid_group() {
    assert_eq!(
        negotiated_group(aws_lc_rs::default_provider()),
        NamedGroup::X25519MLKEM768
    );
}

#[test]
fn handshake_with_a_classical_server_falls_back_to_x25519() {
    let mut classical = aws_lc_rs::default_provider();
    classical.kx_groups.retain(|group| {
        !matches!(
            group.name(),
            NamedGroup::X25519MLKEM768 | NamedGroup::secp256r1MLKEM768 | NamedGroup::MLKEM768
        )
    });
    assert_eq!(negotiated_group(classical), NamedGroup::X25519);
}
