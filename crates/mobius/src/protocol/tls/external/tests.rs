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

#[test]
fn github_git_exception_requires_the_canonical_https_origin() {
    assert!(github_git_origin("GitHub.com", 443));
    for (host, port) in [
        ("github.com", 8443),
        ("codeberg.org", 443),
        ("gist.github.com", 443),
        ("github.com.example", 443),
    ] {
        assert!(!github_git_origin(host, port));
    }
}

#[test]
fn only_the_official_registry_uses_public_compatibility_tls_for_downloads() {
    let missing = Some(Path::new("absent-operator-test-ca.pem"));
    for (registry, allowed) in [
        ("https://registry.npmjs.org:443/", true),
        ("https://registry.npmjs.org:8443/", false),
        ("http://registry.npmjs.org/", false),
        ("https://registry.npmjs.org/mirror/", false),
        ("https://registry.npmjs.org.example/", false),
        ("https://registry.npmjs.org@packages.example/", false),
    ] {
        let registry = reqwest::Url::parse(registry).unwrap();
        assert_eq!(
            download_http_client_builder(missing, Some(&registry)).is_ok(),
            allowed
        );
    }
    assert!(download_http_client_builder(missing, None).is_err());
}
