use super::*;

const CUSTOM: Profile = Profile::External(TrustRoots::Operator);

#[test]
fn client_offers_pure_first_even_without_a_managed_root() {
    let config = CUSTOM.config(None).unwrap();
    let mut client =
        rustls::ClientConnection::new(config, ServerName::try_from("service.example").unwrap())
            .unwrap();
    let mut bytes = Vec::new();
    client.write_tls(&mut bytes).unwrap();
    let mut acceptor = rustls::server::Acceptor::default();
    acceptor.read_tls(&mut bytes.as_slice()).unwrap();
    let accepted = acceptor.accept().unwrap().unwrap();
    let hello = accepted.client_hello();
    assert_eq!(
        hello.named_groups().unwrap(),
        &[
            rustls::NamedGroup::MLKEM768,
            rustls::NamedGroup::X25519MLKEM768
        ]
    );
    assert_eq!(
        hello.signature_schemes(),
        EXTERNAL_SIGNATURES.supported_schemes()
    );
}
