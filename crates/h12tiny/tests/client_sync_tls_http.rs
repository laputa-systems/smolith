#![cfg(all(feature = "client-sync", feature = "tls"))]

use std::io::{Read, Write};
use std::net::IpAddr;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use h12tiny::client_sync::{
    Client, ClientTlsConfigBuilder, ClientTrustSource, ErrorKind, Proxy, SpkiPin,
    SystemTrustErrorKind, certificate_spki_sha256, client_identity_from_pem_files,
    root_store_from_pem_directory, root_store_from_pem_file,
};
use http::Request;
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose, SanType,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::RootCertStore;

#[path = "support/sync_server.rs"]
mod sync_server;

struct GeneratedCert {
    chain_der: Vec<Vec<u8>>,
    key_der: Vec<u8>,
    cert_pem: String,
    key_pem: String,
    public_key_pem: String,
}

struct GeneratedCa {
    issuer: Issuer<'static, KeyPair>,
    cert_der: Vec<u8>,
    cert_pem: String,
}

fn dn(common_name: &str) -> DistinguishedName {
    let mut name = DistinguishedName::new();
    name.push(DnType::CommonName, common_name);
    name
}

fn generate_ca(common_name: &str) -> GeneratedCa {
    let key = KeyPair::generate().expect("CA key");
    let mut params = CertificateParams::new(Vec::new()).expect("CA params");
    params.distinguished_name = dn(common_name);
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    let cert = params.self_signed(&key).expect("CA certificate");
    let cert_der = cert.der().to_vec();
    let cert_pem = cert.pem();
    let issuer = Issuer::new(params, key);
    GeneratedCa {
        issuer,
        cert_der,
        cert_pem,
    }
}

fn generate_leaf(
    common_name: &str,
    san: Vec<SanType>,
    client_auth: bool,
    issuer: &Issuer<'static, KeyPair>,
) -> GeneratedCert {
    let key = KeyPair::generate().expect("leaf key");
    let mut params = CertificateParams::new(Vec::new()).expect("leaf params");
    params.distinguished_name = dn(common_name);
    params.subject_alt_names = san;
    params.is_ca = IsCa::NoCa;
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = if client_auth {
        vec![ExtendedKeyUsagePurpose::ClientAuth]
    } else {
        vec![ExtendedKeyUsagePurpose::ServerAuth]
    };
    let key_pem = key.serialize_pem();
    let key_der = key.serialize_der();
    let public_key_pem = key.public_key_pem();
    let cert = params.signed_by(&key, issuer).expect("leaf certificate");
    GeneratedCert {
        chain_der: vec![cert.der().to_vec()],
        key_der,
        cert_pem: cert.pem(),
        key_pem,
        public_key_pem,
    }
}

fn self_signed_leaf(common_name: &str, san: Vec<SanType>) -> GeneratedCert {
    let key = KeyPair::generate().expect("leaf key");
    let mut params = CertificateParams::new(Vec::new()).expect("leaf params");
    params.distinguished_name = dn(common_name);
    params.subject_alt_names = san;
    params.is_ca = IsCa::NoCa;
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let key_pem = key.serialize_pem();
    let key_der = key.serialize_der();
    let public_key_pem = key.public_key_pem();
    let cert = params.self_signed(&key).expect("self-signed leaf");
    GeneratedCert {
        chain_der: vec![cert.der().to_vec()],
        key_der,
        cert_pem: cert.pem(),
        key_pem,
        public_key_pem,
    }
}

fn roots_from_der(certs: &[Vec<u8>]) -> RootCertStore {
    let mut roots = RootCertStore::empty();
    for cert in certs {
        roots.add(CertificateDer::from(cert.clone())).unwrap();
    }
    roots
}

fn server_config(
    chain: &[Vec<u8>],
    key_der: &[u8],
    client_roots: Option<RootCertStore>,
) -> rustls::ServerConfig {
    let provider = Arc::new(rustls_graviola::default_provider());
    let builder = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .unwrap();
    let builder = match client_roots {
        Some(roots) => builder.with_client_cert_verifier(
            rustls::server::WebPkiClientVerifier::builder_with_provider(
                Arc::new(roots),
                provider,
            )
            .build()
            .unwrap(),
        ),
        None => builder.with_no_client_auth(),
    };
    let chain = chain
        .iter()
        .map(|cert| CertificateDer::from(cert.clone()))
        .collect::<Vec<_>>();
    let key = PrivateKeyDer::try_from(key_der.to_vec()).unwrap();
    let mut config = builder.with_single_cert(chain, key).unwrap();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    config
}

fn read_head<R: Read>(reader: &mut R) -> Vec<u8> {
    let mut head = Vec::new();
    let mut byte = [0_u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        let count = reader.read(&mut byte).expect("request head reads");
        assert_ne!(count, 0, "connection closed before request head completed");
        head.push(byte[0]);
    }
    head
}

fn serve_https(
    config: rustls::ServerConfig,
    response: &'static [u8],
) -> (std::net::SocketAddr, sync_server::Server<Vec<u8>>) {
    sync_server::spawn(sync_server::bind(), move |listener, stop| {
        let Some(stream) = sync_server::accept(&listener, &stop) else {
            return Vec::new();
        };
        let session = rustls::ServerConnection::new(Arc::new(config)).unwrap();
        let mut tls = rustls::StreamOwned::new(session, stream);
        let head = read_head(&mut tls);
        tls.write_all(response).unwrap();
        tls.flush().unwrap();
        head
    })
}

fn builder_with_roots(roots: RootCertStore) -> Client {
    Client::builder()
        .connect_timeout(Duration::from_secs(3))
        .unwrap()
        .tls_config(
            ClientTlsConfigBuilder::new()
                .root_certificates(roots)
                .build()
                .unwrap(),
        )
        .build()
}

fn localhost_san() -> Vec<SanType> {
    vec![
        SanType::DnsName("localhost".try_into().unwrap()),
        SanType::IpAddress(IpAddr::from([127, 0, 0, 1])),
    ]
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "h12tiny-client-sync-tls-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Deref for TempDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn temp_dir(name: &str) -> TempDir {
    TempDir::new(name)
}

fn write(path: &Path, contents: impl AsRef<[u8]>) {
    std::fs::write(path, contents).unwrap();
}

#[test]
fn https_via_http_proxy_connects_then_speaks_tls_without_leaking_proxy_auth() {
    let ca = generate_ca("Proxy Test CA");
    let leaf = generate_leaf("localhost", localhost_san(), false, &ca.issuer);
    let config = server_config(&leaf.chain_der, &leaf.key_der, None);
    let (proxy_address, proxy) = sync_server::spawn(sync_server::bind(), move |listener, stop| {
        let Some(mut stream) = sync_server::accept(&listener, &stop) else {
            return (Vec::new(), Vec::new());
        };
        let connect_head = read_head(&mut stream);
        stream
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .unwrap();
        stream.flush().unwrap();
        let session = rustls::ServerConnection::new(Arc::new(config)).unwrap();
        let mut tls = rustls::StreamOwned::new(session, stream);
        let origin_head = read_head(&mut tls);
        tls.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
            .unwrap();
        tls.flush().unwrap();
        (connect_head, origin_head)
    });
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(3))
        .unwrap()
        .proxy(
            Proxy::http("127.0.0.1", proxy_address.port())
                .authorization(http::HeaderValue::from_static("Basic cHJveHk6c2VjcmV0")),
        )
        .tls_config(
            ClientTlsConfigBuilder::new()
                .root_certificates(roots_from_der(&[ca.cert_der.clone()]))
                .build()
                .unwrap(),
        )
        .build();
    let request = Request::builder()
        .uri("https://localhost:8443/repo.git/info/refs?service=git-upload-pack")
        .header("Proxy-Authorization", "Basic bGVha2VkOnNlY3JldA==")
        .body(Vec::new())
        .unwrap();
    let mut response = client
        .request_with_timeout(request, Some(Duration::from_secs(3)))
        .expect("tunnelled TLS request succeeds");
    assert_eq!(response.status(), 200);
    let mut body = Vec::new();
    response.body_mut().read_to_end(&mut body).unwrap();
    assert_eq!(body, b"ok");
    let (connect_head, origin_head) = proxy.join().unwrap();
    let connect = String::from_utf8_lossy(&connect_head);
    assert!(connect.starts_with("CONNECT localhost:8443 HTTP/1.1\r\n"), "{connect:?}");
    let connect_lower = connect.to_ascii_lowercase();
    assert!(connect_lower.contains("host: localhost:8443"));
    assert!(connect_lower.contains("proxy-authorization: basic chjvehk6c2vjcmv0"));
    let origin = String::from_utf8_lossy(&origin_head);
    assert!(
        origin.starts_with("GET /repo.git/info/refs?service=git-upload-pack HTTP/1.1\r\n"),
        "{origin:?}"
    );
    assert!(!origin.to_ascii_lowercase().contains("proxy-authorization"));
}

#[test]
fn ip_literal_https_origin_verifies_the_ip_san() {
    let ca = generate_ca("IP Test CA");
    let leaf = generate_leaf("127.0.0.1", localhost_san(), false, &ca.issuer);
    let config = server_config(&leaf.chain_der, &leaf.key_der, None);
    let (address, server) = serve_https(config, b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nip");
    let client = builder_with_roots(roots_from_der(&[ca.cert_der.clone()]));
    let request = Request::builder()
        .uri(format!("https://127.0.0.1:{}/ip", address.port()))
        .body(Vec::new())
        .unwrap();
    let response = client
        .request_with_timeout(request, Some(Duration::from_secs(3)))
        .expect("IP SAN verifies");
    assert_eq!(response.status(), 200);
    assert!(String::from_utf8_lossy(&server.join().unwrap()).contains("GET /ip "));

    let wrong_ca = generate_ca("Other CA");
    let wrong_leaf = generate_leaf(
        "localhost",
        vec![SanType::DnsName("localhost".try_into().unwrap())],
        false,
        &wrong_ca.issuer,
    );
    let config = server_config(&wrong_leaf.chain_der, &wrong_leaf.key_der, None);
    let (address, server) = serve_https(config, b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nno");
    let client = builder_with_roots(roots_from_der(&[wrong_ca.cert_der.clone()]));
    let request = Request::builder()
        .uri(format!("https://127.0.0.1:{}/ip", address.port()))
        .body(Vec::new())
        .unwrap();
    let error = client
        .request_with_timeout(request, Some(Duration::from_secs(3)))
        .expect_err("DNS-only certificate must not verify an IP literal");
    assert_eq!(error.kind(), ErrorKind::Tls);
    assert!(error.is_tls());
    let _ = server.join();
}

#[test]
fn tls_verification_uses_the_uri_host_not_the_host_header() {
    let ca = generate_ca("Host Header CA");
    let leaf = generate_leaf("localhost", localhost_san(), false, &ca.issuer);
    let config = server_config(&leaf.chain_der, &leaf.key_der, None);
    let (address, server) = serve_https(config, b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
    let client = builder_with_roots(roots_from_der(&[ca.cert_der.clone()]));
    let request = Request::builder()
        .uri(format!("https://localhost:{}/host", address.port()))
        .header("Host", "unrelated.invalid")
        .body(Vec::new())
        .unwrap();
    let response = client
        .request_with_timeout(request, Some(Duration::from_secs(3)))
        .expect("URI host drives SNI and verification");
    assert_eq!(response.status(), 200);
    let head = String::from_utf8_lossy(&server.join().unwrap()).into_owned();
    assert!(head.to_ascii_lowercase().contains("host: unrelated.invalid"));
}

#[test]
fn explicit_pem_root_loaders_verify_and_fail_closed() {
    let ca = generate_ca("Explicit Root CA");
    let leaf = generate_leaf("localhost", localhost_san(), false, &ca.issuer);
    let directory = temp_dir("roots");
    let ca_file = directory.join("ca.pem");
    write(&ca_file, &ca.cert_pem);

    let roots = root_store_from_pem_file(&ca_file).expect("PEM CA file loads");
    assert_eq!(roots.len(), 1);
    let config = server_config(&leaf.chain_der, &leaf.key_der, None);
    let (address, server) = serve_https(config, b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
    let (client_config, source) = ClientTlsConfigBuilder::new()
        .root_certificates_from_pem_file(&ca_file)
        .expect("builder loads the CA file")
        .build_with_trust_source()
        .unwrap();
    assert_eq!(source, ClientTrustSource::ExplicitRoots);
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(3))
        .unwrap()
        .tls_config(client_config)
        .build();
    let request = Request::builder()
        .uri(format!("https://localhost:{}/rooted", address.port()))
        .body(Vec::new())
        .unwrap();
    let response = client
        .request_with_timeout(request, Some(Duration::from_secs(3)))
        .expect("explicit root verifies the server");
    assert_eq!(response.status(), 200);
    server.join().unwrap();

    let directory_roots = root_store_from_pem_directory(&directory).expect("CA directory loads");
    assert_eq!(directory_roots.len(), 1);

    let missing = directory.join("missing.pem");
    assert_eq!(
        root_store_from_pem_file(&missing).unwrap_err().kind(),
        SystemTrustErrorKind::Unreadable
    );
    let empty = directory.join("empty.pem");
    write(&empty, "");
    assert_eq!(
        root_store_from_pem_file(&empty).unwrap_err().kind(),
        SystemTrustErrorKind::Empty
    );
    let malformed = directory.join("malformed.pem");
    write(&malformed, "-----BEGIN CERTIFICATE-----\n!!!\n-----END CERTIFICATE-----\n");
    assert_eq!(
        root_store_from_pem_file(&malformed).unwrap_err().kind(),
        SystemTrustErrorKind::Invalid
    );
    let wrong_block = directory.join("key.pem");
    write(&wrong_block, &leaf.key_pem);
    assert_eq!(
        root_store_from_pem_file(&wrong_block).unwrap_err().kind(),
        SystemTrustErrorKind::Invalid
    );
    let trailing = directory.join("trailing.pem");
    write(&trailing, format!("{}ignored trailing text\n", ca.cert_pem));
    assert_eq!(
        root_store_from_pem_file(&trailing).unwrap_err().kind(),
        SystemTrustErrorKind::Invalid
    );

    let bad_directory = temp_dir("bad-roots");
    write(&bad_directory.join("good.pem"), &ca.cert_pem);
    write(
        &bad_directory.join("bad.pem"),
        "-----BEGIN CERTIFICATE-----\n!!!\n-----END CERTIFICATE-----\n",
    );
    assert_eq!(
        root_store_from_pem_directory(&bad_directory).unwrap_err().kind(),
        SystemTrustErrorKind::Invalid
    );
    let empty_directory = temp_dir("empty-roots");
    assert_eq!(
        root_store_from_pem_directory(&empty_directory).unwrap_err().kind(),
        SystemTrustErrorKind::Empty
    );
    #[cfg(unix)]
    {
        let linked_directory = temp_dir("linked-roots");
        std::os::unix::fs::symlink(&ca_file, linked_directory.join("link.pem")).unwrap();
        assert_eq!(
            root_store_from_pem_directory(&linked_directory)
                .unwrap_err()
                .kind(),
            SystemTrustErrorKind::Invalid
        );
        }

    let other_ca = generate_ca("Other Explicit CA");
    let other_file = directory.join("other.pem");
    write(&other_file, &other_ca.cert_pem);
    let other_roots = root_store_from_pem_file(&other_file).unwrap();
    let client = builder_with_roots(other_roots);
    let config = server_config(&leaf.chain_der, &leaf.key_der, None);
    let (address, server) = serve_https(config, b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nno");
    let request = Request::builder()
        .uri(format!("https://localhost:{}/untrusted", address.port()))
        .body(Vec::new())
        .unwrap();
    let error = client
        .request_with_timeout(request, Some(Duration::from_secs(3)))
        .expect_err("explicit roots never fall back to system trust");
    assert_eq!(error.kind(), ErrorKind::Tls);
    let _ = server.join();

}

fn pem_der_bytes(pem: &str) -> Vec<u8> {
    let mut body = String::new();
    for line in pem.lines() {
        if line.starts_with("-----") {
            continue;
        }
        body.push_str(line);
    }
    base64::engine::general_purpose::STANDARD
        .decode(body)
        .expect("PEM payload is base64")
}

fn sha256_pin_value(cert_der: &[u8]) -> SpkiPin {
    let digest = certificate_spki_sha256(cert_der).expect("certificate SPKI digests");
    let encoded = base64::engine::general_purpose::STANDARD.encode(digest);
    SpkiPin::parse_sha256_base64(&format!("sha256//{encoded}")).expect("strict pin parses")
}

#[test]
fn public_key_pins_match_and_mismatch_with_and_without_verification() {
    let ca = generate_ca("Pin CA");
    let leaf = generate_leaf("localhost", localhost_san(), false, &ca.issuer);
    let directory = temp_dir("pins");
    let cert_file = directory.join("leaf.pem");
    write(&cert_file, &leaf.cert_pem);
    let public_key_file = directory.join("leaf.pub.pem");
    write(&public_key_file, &leaf.public_key_pem);
    let der_file = directory.join("leaf.spki.der");
    write(&der_file, pem_der_bytes(&leaf.public_key_pem));

    let cert_pin = SpkiPin::from_public_key_file(&cert_file).unwrap();
    let pem_pin = SpkiPin::from_public_key_file(&public_key_file).unwrap();
    let der_pin = SpkiPin::from_public_key_file(&der_file).unwrap();
    let parsed_pin = sha256_pin_value(&leaf.chain_der[0]);
    assert_eq!(cert_pin, pem_pin);
    assert_eq!(cert_pin, der_pin);
    assert_eq!(cert_pin, parsed_pin);

    let other = self_signed_leaf("localhost", localhost_san());
    let other_cert_file = directory.join("other.pem");
    write(&other_cert_file, &other.cert_pem);
    let mismatched_pin = SpkiPin::from_public_key_file(&other_cert_file).unwrap();
    assert_ne!(cert_pin, mismatched_pin);

    for pins in [vec![cert_pin.clone()], vec![mismatched_pin.clone(), cert_pin.clone()]] {
        let config = server_config(&leaf.chain_der, &leaf.key_der, None);
        let (address, server) =
            serve_https(config, b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
        let tls = ClientTlsConfigBuilder::new()
            .root_certificates(roots_from_der(&[ca.cert_der.clone()]))
            .pinned_public_keys(pins)
            .expect("pin list accepted")
            .build()
            .unwrap();
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(3))
            .unwrap()
            .tls_config(tls)
            .build();
        let request = Request::builder()
            .uri(format!("https://localhost:{}/pinned", address.port()))
            .body(Vec::new())
            .unwrap();
        let response = client
            .request_with_timeout(request, Some(Duration::from_secs(3)))
            .expect("matching pin verifies");
        assert_eq!(response.status(), 200);
        server.join().unwrap();
    }

    for verify in [true, false] {
        let config = server_config(&leaf.chain_der, &leaf.key_der, None);
        let (address, server) =
            serve_https(config, b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
        let mut builder = ClientTlsConfigBuilder::new();
        if verify {
            builder = builder.root_certificates(roots_from_der(&[ca.cert_der.clone()]));
        } else {
            builder = builder.danger_no_certificate_verification();
        }
        let tls = builder
            .pinned_public_keys([mismatched_pin.clone()])
            .unwrap()
            .build()
            .unwrap();
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(3))
            .unwrap()
            .tls_config(tls)
            .build();
        let request = Request::builder()
            .uri(format!("https://localhost:{}/mismatch", address.port()))
            .body(Vec::new())
            .unwrap();
        let error = client
            .request_with_timeout(request, Some(Duration::from_secs(3)))
            .expect_err("mismatched pin must fail closed");
        assert_eq!(error.kind(), ErrorKind::Pin);
        assert!(error.is_pin_mismatch());
        assert!(error.is_tls());
        let _ = server.join();
    }

    let config = server_config(&leaf.chain_der, &leaf.key_der, None);
    let (address, server) = serve_https(config, b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
    let tls = ClientTlsConfigBuilder::new()
        .danger_no_certificate_verification()
        .build()
        .unwrap();
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(3))
        .unwrap()
        .tls_config(tls)
        .build();
    let request = Request::builder()
        .uri(format!("https://localhost:{}/insecure", address.port()))
        .body(Vec::new())
        .unwrap();
    let response = client
        .request_with_timeout(request, Some(Duration::from_secs(3)))
        .expect("explicit disabled verification accepts an untrusted chain");
    assert_eq!(response.status(), 200);
    server.join().unwrap();

    let config = server_config(&leaf.chain_der, &leaf.key_der, None);
    let (address, server) = serve_https(config, b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
    let tls = ClientTlsConfigBuilder::new()
        .danger_no_certificate_verification()
        .pinned_public_keys([cert_pin.clone()])
        .unwrap()
        .build()
        .unwrap();
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(3))
        .unwrap()
        .tls_config(tls)
        .build();
    let request = Request::builder()
        .uri(format!("https://localhost:{}/pin-alone", address.port()))
        .body(Vec::new())
        .unwrap();
    let response = client
        .request_with_timeout(request, Some(Duration::from_secs(3)))
        .expect("pinning alone accepts a matching untrusted key");
    assert_eq!(response.status(), 200);
    server.join().unwrap();

    let (_, source) = ClientTlsConfigBuilder::new()
        .danger_no_certificate_verification()
        .build_with_trust_source()
        .unwrap();
    assert_eq!(source, ClientTrustSource::VerificationDisabled);

    let empty = ClientTlsConfigBuilder::new()
        .pinned_public_keys(Vec::<SpkiPin>::new())
        .err()
        .expect("empty pin list must be rejected");
    assert_eq!(empty.kind(), SystemTrustErrorKind::Invalid);
    assert_eq!(
        SpkiPin::parse_sha256_base64("not-prefixed").unwrap_err().kind(),
        SystemTrustErrorKind::Invalid
    );
    assert_eq!(
        SpkiPin::parse_sha256_base64("sha256//AAAA").unwrap_err().kind(),
        SystemTrustErrorKind::Invalid
    );
    assert_eq!(
        SpkiPin::parse_sha256_base64("sha256//!!!").unwrap_err().kind(),
        SystemTrustErrorKind::Invalid
    );
    let empty_file = directory.join("empty.bin");
    write(&empty_file, "");
    assert_eq!(
        SpkiPin::from_public_key_file(&empty_file).unwrap_err().kind(),
        SystemTrustErrorKind::Empty
    );
    let missing_file = directory.join("missing.pub");
    assert_eq!(
        SpkiPin::from_public_key_file(&missing_file).unwrap_err().kind(),
        SystemTrustErrorKind::Unreadable
    );
    let malformed_file = directory.join("bad.pub");
    write(&malformed_file, "not a public key");
    assert_eq!(
        SpkiPin::from_public_key_file(&malformed_file).unwrap_err().kind(),
        SystemTrustErrorKind::Invalid
    );
    let bad_rsa = directory.join("bad-rsa.pub");
    write(
        &bad_rsa,
        "-----BEGIN RSA PUBLIC KEY-----\nAAAA\n-----END RSA PUBLIC KEY-----\n",
    );
    assert_eq!(
        SpkiPin::from_public_key_file(&bad_rsa).unwrap_err().kind(),
        SystemTrustErrorKind::Invalid
    );
    let bad_spki = directory.join("bad-spki.der");
    write(&bad_spki, [0x30, 0x00]);
    assert_eq!(
        SpkiPin::from_public_key_file(&bad_spki).unwrap_err().kind(),
        SystemTrustErrorKind::Invalid
    );
}

#[test]
fn rsa_pkcs1_and_sec1_key_files_load_and_pin_equivalently() {
    let directory = temp_dir("rsa-ec");
    let cert_file = directory.join("cert.pem");
    write(
        &cert_file,
        include_str!("fixtures/tls/cert.pem"),
    );
    let rsa_key = directory.join("rsa.key");
    write(&rsa_key, include_bytes!("fixtures/tls/rsa-pkcs1.key"));
    let ec_key = directory.join("ec.key");
    write(&ec_key, include_bytes!("fixtures/tls/ec-sec1.key"));
    client_identity_from_pem_files(&cert_file, Some(&rsa_key))
        .expect("PKCS#1 RSA private key loads");
    client_identity_from_pem_files(&cert_file, Some(&ec_key))
        .expect("SEC1 EC private key loads");

    let rsa_spki = directory.join("rsa.spki.pem");
    write(&rsa_spki, include_bytes!("fixtures/tls/rsa-spki.pub.pem"));
    let rsa_pkcs1 = directory.join("rsa.pkcs1.pub.pem");
    write(&rsa_pkcs1, include_bytes!("fixtures/tls/rsa-pkcs1.pub.pem"));
    let ec_spki = directory.join("ec.spki.pem");
    write(&ec_spki, include_bytes!("fixtures/tls/ec-spki.pub.pem"));
    let from_spki = SpkiPin::from_public_key_file(&rsa_spki).unwrap();
    let from_pkcs1 = SpkiPin::from_public_key_file(&rsa_pkcs1).unwrap();
    let spki_der = pem_der_bytes(include_str!("fixtures/tls/rsa-spki.pub.pem"));
    let from_der = SpkiPin::from_spki_der(&spki_der).unwrap();
    assert_eq!(from_spki, from_pkcs1);
    assert_eq!(from_spki, from_der);
    let ec_pin = SpkiPin::from_public_key_file(&ec_spki).unwrap();
    assert_ne!(from_spki, ec_pin);
}

#[test]
fn client_identity_files_support_mtls_and_fail_closed() {
    let server_ca = generate_ca("mTLS Server CA");
    let client_ca = generate_ca("mTLS Client CA");
    let server_leaf = generate_leaf("localhost", localhost_san(), false, &server_ca.issuer);
    let client_leaf = generate_leaf("client", Vec::new(), true, &client_ca.issuer);
    let directory = temp_dir("identity");
    let cert_file = directory.join("client.crt");
    let key_file = directory.join("client.key");
    let combined_file = directory.join("combined.pem");
    write(&cert_file, &client_leaf.cert_pem);
    write(&key_file, &client_leaf.key_pem);
    write(
        &combined_file,
        format!("{}{}", client_leaf.cert_pem, client_leaf.key_pem),
    );

    let (chain, key) = client_identity_from_pem_files(&cert_file, Some(&key_file))
        .expect("separate PEM identity loads");
    assert_eq!(chain.len(), 1);
    let _ = key;

    for (cert, key) in [
        (cert_file.clone(), Some(key_file.clone())),
        (combined_file.clone(), None),
    ] {
        let config = server_config(
            &server_leaf.chain_der,
            &server_leaf.key_der,
            Some(roots_from_der(&[client_ca.cert_der.clone()])),
        );
        let (address, server) =
            serve_https(config, b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nmtls!");
        let tls = ClientTlsConfigBuilder::new()
            .root_certificates(roots_from_der(&[server_ca.cert_der.clone()]))
            .client_auth_from_pem_files(&cert, key.as_deref())
            .expect("identity files load into the builder")
            .build()
            .unwrap();
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(3))
            .unwrap()
            .tls_config(tls)
            .build();
        let request = Request::builder()
            .uri(format!("https://localhost:{}/mtls", address.port()))
            .body(Vec::new())
            .unwrap();
        let mut response = client
            .request_with_timeout(request, Some(Duration::from_secs(3)))
            .expect("mTLS succeeds with a client identity");
        assert_eq!(response.status(), 200);
        let mut body = Vec::new();
        response.body_mut().read_to_end(&mut body).unwrap();
        assert_eq!(body, b"mtls!");
        server.join().unwrap();
    }

    let config = server_config(
        &server_leaf.chain_der,
        &server_leaf.key_der,
        Some(roots_from_der(&[client_ca.cert_der.clone()])),
    );
    let (address, server) = serve_https(config, b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nmtls!");
    let tls = ClientTlsConfigBuilder::new()
        .root_certificates(roots_from_der(&[server_ca.cert_der.clone()]))
        .build()
        .unwrap();
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(3))
        .unwrap()
        .tls_config(tls)
        .build();
    let request = Request::builder()
        .uri(format!("https://localhost:{}/no-identity", address.port()))
        .body(Vec::new())
        .unwrap();
    let error = client
        .request_with_timeout(request, Some(Duration::from_secs(3)))
        .expect_err("a server requiring a client identity rejects no identity");
    assert!(
        matches!(error.kind(), ErrorKind::Tls | ErrorKind::Response),
        "unexpected kind {:?}",
        error.kind()
    );
    let _ = server.join();

    let cert_only = directory.join("cert-only.pem");
    write(&cert_only, &client_leaf.cert_pem);
    assert_eq!(
        client_identity_from_pem_files(&cert_only, None).unwrap_err().kind(),
        SystemTrustErrorKind::Empty
    );
    let missing = directory.join("missing.pem");
    assert_eq!(
        client_identity_from_pem_files(&missing, None).unwrap_err().kind(),
        SystemTrustErrorKind::Unreadable
    );
    let empty = directory.join("empty.pem");
    write(&empty, "");
    assert_eq!(
        client_identity_from_pem_files(&empty, None).unwrap_err().kind(),
        SystemTrustErrorKind::Empty
    );
    let encrypted = directory.join("encrypted.key");
    write(
        &encrypted,
        "-----BEGIN ENCRYPTED PRIVATE KEY-----\nAAAA\n-----END ENCRYPTED PRIVATE KEY-----\n",
    );
    assert_eq!(
        client_identity_from_pem_files(&cert_file, Some(&encrypted)).unwrap_err().kind(),
        SystemTrustErrorKind::Unsupported
    );
    let malformed = directory.join("malformed.key");
    write(&malformed, "-----BEGIN PRIVATE KEY-----\n!!!\n-----END PRIVATE KEY-----\n");
    assert_eq!(
        client_identity_from_pem_files(&cert_file, Some(&malformed)).unwrap_err().kind(),
        SystemTrustErrorKind::Invalid
    );
    let structural = directory.join("structural.key");
    write(
        &structural,
        "-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n",
    );
    assert_eq!(
        client_identity_from_pem_files(&cert_file, Some(&structural)).unwrap_err().kind(),
        SystemTrustErrorKind::Invalid
    );
    let bad_chain = directory.join("bad-chain.pem");
    write(&bad_chain, "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n");
    assert_eq!(
        client_identity_from_pem_files(&bad_chain, None).unwrap_err().kind(),
        SystemTrustErrorKind::Invalid
    );
    let double = directory.join("double.key");
    write(&double, format!("{}{}", client_leaf.key_pem, client_leaf.key_pem));
    assert_eq!(
        client_identity_from_pem_files(&cert_file, Some(&double)).unwrap_err().kind(),
        SystemTrustErrorKind::Invalid
    );
}

#[test]
fn https_proxy_carries_the_request_after_a_verified_tls_handshake() {
    let ca = generate_ca("HTTPS Proxy CA");
    let proxy_leaf = generate_leaf("localhost", localhost_san(), false, &ca.issuer);
    let origin_leaf = generate_leaf("localhost", localhost_san(), false, &ca.issuer);
    let proxy_config = server_config(&proxy_leaf.chain_der, &proxy_leaf.key_der, None);
    let origin_config = server_config(&origin_leaf.chain_der, &origin_leaf.key_der, None);
    let (proxy_address, proxy) = sync_server::spawn(sync_server::bind(), move |listener, stop| {
        let Some(stream) = sync_server::accept(&listener, &stop) else {
            return (Vec::new(), Vec::new());
        };
        let session = rustls::ServerConnection::new(Arc::new(proxy_config)).unwrap();
        let mut proxy_tls = rustls::StreamOwned::new(session, stream);
        let connect_head = read_head(&mut proxy_tls);
        proxy_tls
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .unwrap();
        proxy_tls.flush().unwrap();
        let session = rustls::ServerConnection::new(Arc::new(origin_config)).unwrap();
        let mut origin_tls = rustls::StreamOwned::new(session, proxy_tls);
        let origin_head = read_head(&mut origin_tls);
        origin_tls
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
            .unwrap();
        origin_tls.flush().unwrap();
        (connect_head, origin_head)
    });
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(3))
        .unwrap()
        .proxy(
            Proxy::https("localhost", proxy_address.port())
                .authorization(http::HeaderValue::from_static("Basic cHJveHk6c2VjcmV0")),
        )
        .tls_config(
            ClientTlsConfigBuilder::new()
                .root_certificates(roots_from_der(&[ca.cert_der.clone()]))
                .build()
                .unwrap(),
        )
        .build();
    let request = Request::builder()
        .uri("https://localhost:8443/repo.git/info/refs")
        .body(Vec::new())
        .unwrap();
    let mut response = client
        .request_with_timeout(request, Some(Duration::from_secs(3)))
        .expect("request through an HTTPS proxy succeeds");
    assert_eq!(response.status(), 200);
    let mut body = Vec::new();
    response.body_mut().read_to_end(&mut body).unwrap();
    assert_eq!(body, b"ok");
    let (connect_head, origin_head) = proxy.join().unwrap();
    let connect = String::from_utf8_lossy(&connect_head);
    assert!(connect.starts_with("CONNECT localhost:8443 HTTP/1.1\r\n"), "{connect:?}");
    let connect_lower = connect.to_ascii_lowercase();
    assert!(connect_lower.contains("host: localhost:8443"));
    assert!(connect_lower.contains("proxy-authorization: basic chjvehk6c2vjcmv0"));
    let origin = String::from_utf8_lossy(&origin_head);
    assert!(origin.starts_with("GET /repo.git/info/refs HTTP/1.1\r\n"), "{origin:?}");
    assert!(!origin.to_ascii_lowercase().contains("proxy-authorization"));
}

#[test]
fn http_origin_through_an_https_proxy_sends_absolute_form_over_tls() {
    let ca = generate_ca("HTTPS Proxy Absolute CA");
    let proxy_leaf = generate_leaf("localhost", localhost_san(), false, &ca.issuer);
    let proxy_config = server_config(&proxy_leaf.chain_der, &proxy_leaf.key_der, None);
    let (proxy_address, proxy) = sync_server::spawn(sync_server::bind(), move |listener, stop| {
        let Some(stream) = sync_server::accept(&listener, &stop) else {
            return Vec::new();
        };
        let session = rustls::ServerConnection::new(Arc::new(proxy_config)).unwrap();
        let mut proxy_tls = rustls::StreamOwned::new(session, stream);
        let head = read_head(&mut proxy_tls);
        proxy_tls
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nvia!")
            .unwrap();
        proxy_tls.flush().unwrap();
        head
    });
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(3))
        .unwrap()
        .proxy(Proxy::https("localhost", proxy_address.port()))
        .tls_config(
            ClientTlsConfigBuilder::new()
                .root_certificates(roots_from_der(&[ca.cert_der.clone()]))
                .build()
                .unwrap(),
        )
        .build();
    let request = Request::builder()
        .uri("http://origin.example:8080/thing?x=1")
        .body(Vec::new())
        .unwrap();
    let mut response = client
        .request_with_timeout(request, Some(Duration::from_secs(3)))
        .expect("plain HTTP origin through an HTTPS proxy succeeds");
    assert_eq!(response.status(), 200);
    let mut body = Vec::new();
    response.body_mut().read_to_end(&mut body).unwrap();
    assert_eq!(body, b"via!");
    let head = String::from_utf8_lossy(&proxy.join().unwrap()).into_owned();
    assert!(
        head.starts_with("GET http://origin.example:8080/thing?x=1 HTTP/1.1\r\n"),
        "request line was {head:?}"
    );
    assert!(head.to_ascii_lowercase().contains("host: origin.example:8080"));
}

#[test]
fn https_proxy_with_an_untrusted_certificate_fails_before_sending_connect() {
    let other = generate_ca("Untrusted Proxy CA");
    let proxy_leaf = generate_leaf("localhost", localhost_san(), false, &other.issuer);
    let proxy_config = server_config(&proxy_leaf.chain_der, &proxy_leaf.key_der, None);
    let (proxy_address, proxy) = sync_server::spawn(sync_server::bind(), move |listener, stop| {
        let Some(stream) = sync_server::accept(&listener, &stop) else {
            return 1_usize;
        };
        let session = rustls::ServerConnection::new(Arc::new(proxy_config)).unwrap();
        let mut proxy_tls = rustls::StreamOwned::new(session, stream);
        let mut buf = [0_u8; 64];
        proxy_tls.read(&mut buf).unwrap_or(0)
    });
    let good = generate_ca("Trusted Proxy CA");
    let client = builder_with_roots(roots_from_der(&[good.cert_der.clone()]));
    let error = match client.connect_tunnel(
        &Proxy::https("localhost", proxy_address.port()),
        "origin.example",
        443,
        Some(Duration::from_secs(3)),
    ) {
        Ok(_) => panic!("an untrusted proxy certificate must fail the tunnel"),
        Err(error) => error,
    };
    assert_eq!(error.kind(), ErrorKind::Tls);
    assert!(error.is_tls());
    assert_eq!(proxy.join().expect("proxy joins"), 0, "no CONNECT arrives over the failed session");
}

#[test]
fn https_proxy_never_sends_connect_in_plaintext_to_a_tls_proxy() {
    let (proxy_address, proxy) = sync_server::spawn(sync_server::bind(), move |listener, stop| {
        let Some(mut stream) = sync_server::accept(&listener, &stop) else {
            return Vec::new();
        };
        let mut first = [0_u8; 16];
        let count = stream.read(&mut first).unwrap_or(0);
        first[..count].to_vec()
    });
    let client = Client::new();
    let error = match client.connect_tunnel(
        &Proxy::https("127.0.0.1", proxy_address.port()),
        "origin.example",
        443,
        Some(Duration::from_secs(3)),
    ) {
        Ok(_) => panic!("a plaintext proxy cannot accept a TLS proxy endpoint"),
        Err(error) => error,
    };
    assert!(error.is_tls(), "unexpected error {error:?}");
    let first = proxy.join().expect("proxy joins");
    assert_eq!(first.first(), Some(&0x16), "first bytes were {first:?}");
    assert!(!first.windows(7).any(|window| window == b"CONNECT"));
}
