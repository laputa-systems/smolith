//! Operating-system certificate trust for h12tiny HTTPS clients.
//!
//! The default verifier loads the host system trust store and refreshes it
//! when the store changes. Explicit root stores and caller-provided verifiers
//! stay under caller control and are never merged with system trust.
//!
//! The crate also owns generic TLS file policy for both clients: explicit PEM
//! CA file and directory loaders, PEM client identity loaders, SHA-256
//! SubjectPublicKeyInfo public-key pins, and an explicit dangerous
//! no-certificate-verification mode. File-backed loaders fail closed. Managed
//! system trust, configured pins, and disabled verification disable session
//! resumption; explicit root stores keep the caller's resumption policy
//! unless pins are configured.

use std::ffi::OsString;
use std::fmt;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use graviola::hashing::{Hash, HashOutput, Sha256};
use rustc_hash::FxHashMap;
use rustls::client::danger::{
    HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, Error as TlsError, SignatureScheme};

/// Rustls error message reported when the server leaf public key matches no pin.
pub const PIN_MISMATCH_MESSAGE: &str =
    "server certificate public key does not match a pinned public key";

/// Stable classification for a system-trust failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SystemTrustErrorKind {
    /// The verifier or trust state could not be accessed.
    Unavailable,
    /// A configured file or directory could not be read.
    Unreadable,
    /// The trust material was malformed or unusable.
    Invalid,
    /// The store contained no usable certificates.
    Empty,
    /// The requested TLS policy is unsupported by the provider.
    Unsupported,
}

/// Failure to load or refresh the operating-system trust store.
#[derive(Debug)]
pub struct SystemTrustError {
    kind: SystemTrustErrorKind,
    message: String,
    reload: bool,
}

impl SystemTrustError {
    fn new(kind: SystemTrustErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            reload: false,
        }
    }

    fn during_reload(mut self, reload: bool) -> Self {
        self.reload = reload;
        self
    }

    /// Returns the stable failure classification.
    pub fn kind(&self) -> SystemTrustErrorKind {
        self.kind
    }

    /// Reports whether this failure happened while refreshing an already
    /// loaded store rather than during its first load.
    pub fn is_reload(&self) -> bool {
        self.reload
    }

    /// Human-readable reason the store could not be used.
    pub fn message(&self) -> &str {
        &self.message
    }
}

/// Where a system-trust client configuration takes its roots from.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SystemTrustSource {
    /// Apple Security.framework evaluation, including platform distrust.
    Platform,
    /// PEM files selected by `SSL_CERT_FILE`/`SSL_CERT_DIR` or probing.
    Files {
        file: Option<PathBuf>,
        directories: Vec<PathBuf>,
    },
    /// The platform certificate store loaded by `rustls-native-certs`.
    NativeStore,
}

/// Trust source used by a finished client configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ClientTrustSource {
    /// Roots supplied explicitly by the caller.
    ExplicitRoots,
    /// Operating-system trust, with the resolved source.
    System(SystemTrustSource),
    /// Certificate chain verification was explicitly disabled.
    VerificationDisabled,
}

impl fmt::Display for SystemTrustError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "system trust store: {}", self.message)
    }
}

impl std::error::Error for SystemTrustError {}

impl From<SystemTrustError> for TlsError {
    fn from(error: SystemTrustError) -> Self {
        TlsError::General(error.to_string())
    }
}

/// SHA-256 pin over a server public key in SubjectPublicKeyInfo form.
///
/// A pin matches when its digest equals the SHA-256 of the leaf certificate's
/// SubjectPublicKeyInfo DER encoding. Several pins form an any-of set.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct SpkiPin {
    digest: [u8; 32],
}

impl SpkiPin {
    /// Builds a pin from an already computed SPKI SHA-256 digest.
    pub fn from_sha256_digest(digest: [u8; 32]) -> Self {
        Self { digest }
    }

    /// Builds a pin by hashing SubjectPublicKeyInfo DER bytes.
    pub fn from_spki_der(spki_der: &[u8]) -> Result<Self, SystemTrustError> {
        validate_spki_der(spki_der)?;
        Ok(Self {
            digest: sha256(spki_der),
        })
    }

    /// Parses one strict `sha256//<base64>` pin value.
    ///
    /// The `sha256//` prefix is required and the decoded digest must be
    /// exactly 32 bytes. Malformed encodings fail closed.
    pub fn parse_sha256_base64(value: &str) -> Result<Self, SystemTrustError> {
        let encoded = value.strip_prefix("sha256//").ok_or_else(|| {
            SystemTrustError::new(
                SystemTrustErrorKind::Invalid,
                "pinned public key must use the sha256// prefix",
            )
        })?;
        let decoded = base64::Engine::decode(
            &base64::engine::general_purpose::STANDARD,
            encoded.as_bytes(),
        )
        .map_err(|error| {
            SystemTrustError::new(
                SystemTrustErrorKind::Invalid,
                format!("pinned public key is not valid base64: {error}"),
            )
        })?;
        let digest: [u8; 32] = decoded.try_into().map_err(|_| {
            SystemTrustError::new(
                SystemTrustErrorKind::Invalid,
                "pinned public key digest must be 32 bytes",
            )
        })?;
        Ok(Self { digest })
    }

    /// Builds a pin from a PEM or DER SubjectPublicKeyInfo file.
    ///
    /// PEM input may hold a `PUBLIC KEY` block, an `RSA PUBLIC KEY` block, or
    /// a `CERTIFICATE` block whose SubjectPublicKeyInfo is pinned. DER input
    /// must be a SubjectPublicKeyInfo structure. Unreadable, empty, malformed,
    /// or ambiguous files fail closed.
    pub fn from_public_key_file(path: &Path) -> Result<Self, SystemTrustError> {
        let bytes = read_regular_file(path)?;
        let spki = spki_der_from_public_key_file(&bytes, path)?;
        Ok(Self {
            digest: sha256(&spki),
        })
    }

    /// Returns the SPKI SHA-256 digest bytes.
    pub fn digest(&self) -> &[u8; 32] {
        &self.digest
    }
}

/// Returns the SHA-256 digest of a certificate's SubjectPublicKeyInfo.
///
/// Fails closed when the certificate does not parse as an X.509 certificate
/// or its SubjectPublicKeyInfo is malformed.
pub fn certificate_spki_sha256(
    certificate_der: &[u8],
) -> Result<[u8; 32], SystemTrustError> {
    Ok(sha256(spki_der_from_certificate(certificate_der)?))
}

/// Reports whether a Rustls error is a public-key pin mismatch.
pub fn is_pin_mismatch(error: &TlsError) -> bool {
    matches!(
        error,
        TlsError::InvalidCertificate(rustls::CertificateError::Other(reason))
            if reason.0.downcast_ref::<PinMismatchError>().is_some()
    )
}

#[derive(Debug)]
struct PinMismatchError;

impl fmt::Display for PinMismatchError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(PIN_MISMATCH_MESSAGE)
    }
}

impl std::error::Error for PinMismatchError {}

fn pin_mismatch() -> TlsError {
    TlsError::InvalidCertificate(rustls::CertificateError::Other(rustls::OtherError(
        Arc::new(PinMismatchError),
    )))
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    match Sha256::hash(bytes) {
        HashOutput::Sha256(digest) => digest,
        _ => unreachable!("SHA-256 produces a 32-byte output"),
    }
}

#[derive(Debug)]
struct PemBlock {
    label: String,
    der: Vec<u8>,
}

fn invalid_material(path: &Path, detail: impl fmt::Display) -> SystemTrustError {
    SystemTrustError::new(
        SystemTrustErrorKind::Invalid,
        format!("{}: {detail}", path.display()),
    )
}

fn unreadable_file(path: &Path, error: io::Error) -> SystemTrustError {
    SystemTrustError::new(
        SystemTrustErrorKind::Unreadable,
        format!("{} is unreadable: {error}", path.display()),
    )
}

fn read_regular_file(path: &Path) -> Result<Vec<u8>, SystemTrustError> {
    let link = std::fs::symlink_metadata(path).map_err(|error| unreadable_file(path, error))?;
    if !link.file_type().is_file() {
        return Err(invalid_material(path, "not a regular file"));
    }
    let mut file = std::fs::File::open(path).map_err(|error| unreadable_file(path, error))?;
    let metadata = file.metadata().map_err(|error| unreadable_file(path, error))?;
    if !metadata.file_type().is_file() {
        return Err(invalid_material(path, "not a regular file"));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|error| unreadable_file(path, error))?;
    Ok(bytes)
}

fn parse_pem_blocks(bytes: &[u8], path: &Path) -> Result<Vec<PemBlock>, SystemTrustError> {
    let text = std::str::from_utf8(bytes).map_err(|_| {
        invalid_material(path, "file is not UTF-8 PEM")
    })?;
    let mut blocks = Vec::new();
    let mut rest = text;
    loop {
        let Some(begin) = rest.find("-----BEGIN ") else {
            if rest.chars().any(|character| !character.is_ascii_whitespace()) {
                return Err(invalid_material(
                    path,
                    "unexpected non-PEM content outside a PEM block",
                ));
            }
            break;
        };
        if rest[..begin]
            .chars()
            .any(|character| !character.is_ascii_whitespace())
        {
            return Err(invalid_material(
                path,
                "unexpected non-PEM content outside a PEM block",
            ));
        }
        let after_begin = &rest[begin + "-----BEGIN ".len()..];
        let Some(label_end) = after_begin.find("-----") else {
            return Err(invalid_material(path, "unterminated PEM BEGIN line"));
        };
        let label = &after_begin[..label_end];
        if label.is_empty() || label.bytes().any(|byte| byte == b'\r' || byte == b'\n') {
            return Err(invalid_material(path, "malformed PEM label"));
        }
        let body = &after_begin[label_end + "-----".len()..];
        let body = body
            .strip_prefix("\r\n")
            .or_else(|| body.strip_prefix('\n'))
            .ok_or_else(|| invalid_material(path, "malformed PEM BEGIN line ending"))?;
        let end_marker = format!("-----END {label}-----");
        let Some(end) = body.find(&end_marker) else {
            return Err(invalid_material(
                path,
                format!("unterminated PEM {label} block"),
            ));
        };
        let content = &body[..end];
        if content.contains("-----BEGIN ") {
            return Err(invalid_material(path, "nested PEM BEGIN marker"));
        }
        let mut cleaned = String::with_capacity(content.len());
        for character in content.chars() {
            if character.is_ascii_whitespace() {
                continue;
            }
            if character.is_ascii() {
                cleaned.push(character);
            } else {
                return Err(invalid_material(path, "non-ASCII PEM body"));
            }
        }
        let der = base64::Engine::decode(
            &base64::engine::general_purpose::STANDARD,
            cleaned.as_bytes(),
        )
        .map_err(|error| invalid_material(path, format!("PEM body is not base64: {error}")))?;
        blocks.push(PemBlock {
            label: label.to_owned(),
            der,
        });
        rest = &body[end + end_marker.len()..];
    }
    Ok(blocks)
}

/// Loads explicit PEM CA roots from one file.
///
/// The path must be a regular file holding only PEM `CERTIFICATE` blocks that
/// decode and parse as trust anchors, and at least one certificate. Symlinks,
/// non-regular files, unreadable, empty, malformed, or non-certificate input
/// fails closed; system roots are never consulted or merged.
pub fn root_store_from_pem_file(
    path: &Path,
) -> Result<rustls::RootCertStore, SystemTrustError> {
    let bytes = read_regular_file(path)?;
    let blocks = parse_pem_blocks(&bytes, path)?;
    let mut roots = rustls::RootCertStore::empty();
    let mut certificates = 0usize;
    for block in blocks {
        if block.label != "CERTIFICATE" {
            return Err(invalid_material(
                path,
                format!("unexpected PEM {} block in a CA file", block.label),
            ));
        }
        roots.add(CertificateDer::from(block.der)).map_err(|error| {
            invalid_material(path, format!("unusable CA certificate: {error:?}"))
        })?;
        certificates += 1;
    }
    if certificates == 0 {
        return Err(SystemTrustError::new(
            SystemTrustErrorKind::Empty,
            format!("{} contains no certificates", path.display()),
        ));
    }
    Ok(roots)
}

/// Loads explicit PEM CA roots from every file in one directory.
///
/// Directory entries are processed in sorted order. Every entry must be a
/// regular file containing PEM certificates that parse completely;
/// unreadable directories or files, non-file entries, malformed PEM,
/// non-certificate blocks, and an empty aggregate store fail closed. System
/// roots are never consulted or merged.
pub fn root_store_from_pem_directory(
    path: &Path,
) -> Result<rustls::RootCertStore, SystemTrustError> {
    let entries = std::fs::read_dir(path).map_err(|error| {
        SystemTrustError::new(
            SystemTrustErrorKind::Unreadable,
            format!("CA directory {} is unreadable: {error}", path.display()),
        )
    })?;
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| {
            SystemTrustError::new(
                SystemTrustErrorKind::Unreadable,
                format!("CA directory {} is unreadable: {error}", path.display()),
            )
        })?;
        let entry_path = entry.path();
        let file_type = entry
            .file_type()
            .map_err(|error| unreadable_file(&entry_path, error))?;
        if file_type.is_file() {
            files.push(entry_path);
        } else {
            return Err(invalid_material(
                &entry_path,
                "CA directory entry is not a regular file",
            ));
        }
    }
    files.sort();
    let mut roots = rustls::RootCertStore::empty();
    for file in files {
        let loaded = root_store_from_pem_file(&file)?;
        roots.roots.extend(loaded.roots);
    }
    if roots.is_empty() {
        return Err(SystemTrustError::new(
            SystemTrustErrorKind::Empty,
            format!("CA directory {} contains no certificates", path.display()),
        ));
    }
    Ok(roots)
}

/// Loads a PEM client certificate chain and private key from files.
///
/// The certificate file must contain at least one `CERTIFICATE` block; a
/// combined PEM file may also hold the private key when `private_key` is
/// `None`. The key file must contain exactly one PKCS#8, PKCS#1 RSA, or SEC1
/// EC private key. Encrypted keys, missing material, malformed PEM, and
/// unreadable files fail closed.
pub fn client_identity_from_pem_files(
    certificate_chain_path: &Path,
    private_key_path: Option<&Path>,
) -> Result<
    (
        Vec<CertificateDer<'static>>,
        rustls::pki_types::PrivateKeyDer<'static>,
    ),
    SystemTrustError,
> {
    let certificate_bytes = read_regular_file(certificate_chain_path)?;
    let certificate_blocks = parse_pem_blocks(&certificate_bytes, certificate_chain_path)?;
    let mut chain = Vec::new();
    for block in &certificate_blocks {
        if block.label == "CERTIFICATE" {
            spki_der_from_certificate(&block.der)
                .map_err(|_| invalid_material(certificate_chain_path, "invalid certificate"))?;
            chain.push(CertificateDer::from(block.der.clone()));
        }
    }
    if chain.is_empty() {
        return Err(SystemTrustError::new(
            SystemTrustErrorKind::Empty,
            format!(
                "{} contains no certificates",
                certificate_chain_path.display()
            ),
        ));
    }

    let (key_blocks, key_path) = match private_key_path {
        Some(path) => {
            let bytes = read_regular_file(path)?;
            (parse_pem_blocks(&bytes, path)?, path)
        }
        None => {
            let blocks = parse_pem_blocks(&certificate_bytes, certificate_chain_path)?;
            (blocks, certificate_chain_path)
        }
    };
    let mut key = None;
    for block in key_blocks {
        let parsed = match block.label.as_str() {
            "CERTIFICATE" => continue,
            "PRIVATE KEY" => {
                validate_pkcs8_private_key(&block.der)
                    .map_err(|detail| invalid_material(key_path, detail))?;
                rustls::pki_types::PrivateKeyDer::Pkcs8(
                    rustls::pki_types::PrivatePkcs8KeyDer::from(block.der),
                )
            }
            "RSA PRIVATE KEY" => {
                validate_pkcs1_private_key(&block.der)
                    .map_err(|detail| invalid_material(key_path, detail))?;
                rustls::pki_types::PrivateKeyDer::Pkcs1(
                    rustls::pki_types::PrivatePkcs1KeyDer::from(block.der),
                )
            }
            "EC PRIVATE KEY" => {
                validate_sec1_private_key(&block.der)
                    .map_err(|detail| invalid_material(key_path, detail))?;
                rustls::pki_types::PrivateKeyDer::Sec1(
                    rustls::pki_types::PrivateSec1KeyDer::from(block.der),
                )
            }
            "ENCRYPTED PRIVATE KEY" => {
                return Err(SystemTrustError::new(
                    SystemTrustErrorKind::Unsupported,
                    format!(
                        "{} contains an encrypted private key",
                        key_path.display()
                    ),
                ));
            }
            other => {
                return Err(invalid_material(
                    key_path,
                    format!("unexpected PEM {other} block in a key file"),
                ));
            }
        };
        if key.replace(parsed).is_some() {
            return Err(invalid_material(key_path, "multiple private keys"));
        }
    }
    let key = key.ok_or_else(|| {
        SystemTrustError::new(
            SystemTrustErrorKind::Empty,
            format!("{} contains no private key", key_path.display()),
        )
    })?;
    Ok((chain, key))
}

fn spki_der_from_public_key_file(
    bytes: &[u8],
    path: &Path,
) -> Result<Vec<u8>, SystemTrustError> {
    if bytes.is_empty() {
        return Err(SystemTrustError::new(
            SystemTrustErrorKind::Empty,
            format!("{} is empty", path.display()),
        ));
    }
    if std::str::from_utf8(bytes).is_ok_and(|text| text.contains("-----BEGIN ")) {
        let blocks = parse_pem_blocks(bytes, path)?;
        let mut candidates = Vec::new();
        for block in blocks {
            match block.label.as_str() {
                "PUBLIC KEY" => {
                    validate_spki_der(&block.der)
                        .map_err(|_| invalid_material(path, "invalid PUBLIC KEY block"))?;
                    candidates.push(block.der);
                }
                "RSA PUBLIC KEY" => {
                    validate_pkcs1_rsa_public_key(&block.der)
                        .map_err(|_| invalid_material(path, "invalid RSA PUBLIC KEY block"))?;
                    let spki = wrap_pkcs1_rsa_public_key(&block.der);
                    validate_spki_der(&spki)
                        .map_err(|_| invalid_material(path, "invalid RSA PUBLIC KEY block"))?;
                    candidates.push(spki);
                }
                "CERTIFICATE" => {
                    candidates.push(spki_der_from_certificate(&block.der)?.to_vec());
                }
                _ => {}
            }
        }
        return match candidates.len() {
            0 => Err(SystemTrustError::new(
                SystemTrustErrorKind::Unsupported,
                format!("{} has no supported public key block", path.display()),
            )),
            1 => Ok(candidates.remove(0)),
            _ => Err(invalid_material(path, "multiple public key candidates")),
        };
    }
    validate_spki_der(bytes).map_err(|_| invalid_material(path, "invalid DER public key"))?;
    Ok(bytes.to_vec())
}

fn der_tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(content.len() + 6);
    out.push(tag);
    let len = content.len();
    if len < 0x80 {
        out.push(len as u8);
    } else {
        let bytes = len.to_be_bytes();
        let first = bytes.iter().position(|byte| *byte != 0).unwrap_or(bytes.len() - 1);
        out.push(0x80 | (bytes.len() - first) as u8);
        out.extend_from_slice(&bytes[first..]);
    }
    out.extend_from_slice(content);
    out
}

fn wrap_pkcs1_rsa_public_key(pkcs1: &[u8]) -> Vec<u8> {
    let algorithm = [
        0x30, 0x0d, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01, 0x05,
        0x00,
    ];
    let mut bit_string = Vec::with_capacity(pkcs1.len() + 1);
    bit_string.push(0);
    bit_string.extend_from_slice(pkcs1);
    let mut body = algorithm.to_vec();
    body.extend(der_tlv(0x03, &bit_string));
    der_tlv(0x30, &body)
}

#[derive(Clone, Copy)]
struct DerTlv {
    tag: u8,
    start: usize,
    content: usize,
    len: usize,
    end: usize,
}

fn read_der_tlv(bytes: &[u8], offset: usize, limit: usize) -> Option<DerTlv> {
    if offset >= limit || limit > bytes.len() {
        return None;
    }
    let tag = bytes[offset];
    if tag & 0x1f == 0x1f {
        return None;
    }
    let first = *bytes.get(offset + 1)?;
    let (len, header) = if first < 0x80 {
        (usize::from(first), 2usize)
    } else {
        let count = usize::from(first & 0x7f);
        if count == 0 || count > 4 || offset + 2 + count > limit {
            return None;
        }
        let mut len = 0usize;
        for index in 0..count {
            len = len.checked_mul(256)?.checked_add(usize::from(bytes[offset + 2 + index]))?;
        }
        if len < 0x80 {
            return None;
        }
        (len, 2 + count)
    };
    let content = offset.checked_add(header)?;
    let end = content.checked_add(len)?;
    if end > limit {
        return None;
    }
    Some(DerTlv {
        tag,
        start: offset,
        content,
        len,
        end,
    })
}

fn validate_spki_der(spki_der: &[u8]) -> Result<(), SystemTrustError> {
    let invalid = || {
        SystemTrustError::new(
            SystemTrustErrorKind::Invalid,
            "public key is not a SubjectPublicKeyInfo DER sequence",
        )
    };
    let outer = read_der_tlv(spki_der, 0, spki_der.len()).ok_or_else(invalid)?;
    if outer.tag != 0x30 || outer.end != spki_der.len() {
        return Err(invalid());
    }
    let algorithm = read_der_tlv(spki_der, outer.content, outer.end).ok_or_else(invalid)?;
    if algorithm.tag != 0x30 || algorithm.len == 0 {
        return Err(invalid());
    }
    let mut algorithm_offset = algorithm.content;
    let oid = read_der_tlv(spki_der, algorithm_offset, algorithm.end).ok_or_else(invalid)?;
    if oid.tag != 0x06 || oid.len == 0 {
        return Err(invalid());
    }
    algorithm_offset = oid.end;
    while algorithm_offset < algorithm.end {
        let parameter = read_der_tlv(spki_der, algorithm_offset, algorithm.end).ok_or_else(invalid)?;
        algorithm_offset = parameter.end;
    }
    let key = read_der_tlv(spki_der, algorithm.end, outer.end).ok_or_else(invalid)?;
    if key.tag != 0x03 || key.len < 2 || key.end != outer.end {
        return Err(invalid());
    }
    if spki_der[key.content] != 0 {
        return Err(invalid());
    }
    Ok(())
}

fn validate_pkcs1_rsa_public_key(der: &[u8]) -> Result<(), &'static str> {
    const INVALID: &str = "invalid PKCS#1 RSA public key";
    let outer = read_der_tlv(der, 0, der.len()).ok_or(INVALID)?;
    if outer.tag != 0x30 || outer.end != der.len() {
        return Err(INVALID);
    }
    let modulus = read_der_tlv(der, outer.content, outer.end).ok_or(INVALID)?;
    if modulus.tag != 0x02 || modulus.len == 0 || der[modulus.content] & 0x80 != 0 {
        return Err(INVALID);
    }
    let exponent = read_der_tlv(der, modulus.end, outer.end).ok_or(INVALID)?;
    if exponent.tag != 0x02
        || exponent.len == 0
        || der[exponent.content] & 0x80 != 0
        || exponent.end != outer.end
    {
        return Err(INVALID);
    }
    Ok(())
}

fn validate_pkcs8_private_key(der: &[u8]) -> Result<(), &'static str> {
    const INVALID: &str = "invalid PKCS#8 private key";
    let outer = read_der_tlv(der, 0, der.len()).ok_or(INVALID)?;
    if outer.tag != 0x30 || outer.end != der.len() {
        return Err(INVALID);
    }
    let version = read_der_tlv(der, outer.content, outer.end).ok_or(INVALID)?;
    if version.tag != 0x02 || version.len != 1 || der[version.content] > 1 {
        return Err(INVALID);
    }
    let algorithm = read_der_tlv(der, version.end, outer.end).ok_or(INVALID)?;
    if algorithm.tag != 0x30 || algorithm.len == 0 {
        return Err(INVALID);
    }
    let oid = read_der_tlv(der, algorithm.content, algorithm.end).ok_or(INVALID)?;
    if oid.tag != 0x06 || oid.len == 0 {
        return Err(INVALID);
    }
    let mut algorithm_offset = oid.end;
    while algorithm_offset < algorithm.end {
        let parameter = read_der_tlv(der, algorithm_offset, algorithm.end).ok_or(INVALID)?;
        algorithm_offset = parameter.end;
    }
    let key = read_der_tlv(der, algorithm.end, outer.end).ok_or(INVALID)?;
    if key.tag != 0x04 || key.len == 0 {
        return Err(INVALID);
    }
    let mut offset = key.end;
    while offset < outer.end {
        let optional = read_der_tlv(der, offset, outer.end).ok_or(INVALID)?;
        offset = optional.end;
    }
    Ok(())
}

fn validate_pkcs1_private_key(der: &[u8]) -> Result<(), &'static str> {
    const INVALID: &str = "invalid PKCS#1 private key";
    let outer = read_der_tlv(der, 0, der.len()).ok_or(INVALID)?;
    if outer.tag != 0x30 || outer.end != der.len() {
        return Err(INVALID);
    }
    let version = read_der_tlv(der, outer.content, outer.end).ok_or(INVALID)?;
    if version.tag != 0x02 || version.len != 1 || der[version.content] != 0 {
        return Err(INVALID);
    }
    let mut offset = version.end;
    for _ in 0..8 {
        let integer = read_der_tlv(der, offset, outer.end).ok_or(INVALID)?;
        if integer.tag != 0x02 || integer.len == 0 || der[integer.content] & 0x80 != 0 {
            return Err(INVALID);
        }
        offset = integer.end;
    }
    if offset != outer.end {
        return Err(INVALID);
    }
    Ok(())
}

fn validate_sec1_private_key(der: &[u8]) -> Result<(), &'static str> {
    const INVALID: &str = "invalid SEC1 private key";
    let outer = read_der_tlv(der, 0, der.len()).ok_or(INVALID)?;
    if outer.tag != 0x30 || outer.end != der.len() {
        return Err(INVALID);
    }
    let version = read_der_tlv(der, outer.content, outer.end).ok_or(INVALID)?;
    if version.tag != 0x02 || version.len != 1 || der[version.content] != 1 {
        return Err(INVALID);
    }
    let key = read_der_tlv(der, version.end, outer.end).ok_or(INVALID)?;
    if key.tag != 0x04 || key.len == 0 {
        return Err(INVALID);
    }
    let mut offset = key.end;
    if offset < outer.end {
        let parameters = read_der_tlv(der, offset, outer.end).ok_or(INVALID)?;
        if parameters.tag != 0xa0 {
            return Err(INVALID);
        }
        offset = parameters.end;
    }
    if offset < outer.end {
        let public_key = read_der_tlv(der, offset, outer.end).ok_or(INVALID)?;
        if public_key.tag != 0xa1 {
            return Err(INVALID);
        }
        let bit_string = read_der_tlv(der, public_key.content, public_key.end).ok_or(INVALID)?;
        if bit_string.tag != 0x03 || bit_string.len < 2 || bit_string.end != public_key.end {
            return Err(INVALID);
        }
        offset = public_key.end;
    }
    if offset != outer.end {
        return Err(INVALID);
    }
    Ok(())
}

fn spki_der_from_certificate(certificate: &[u8]) -> Result<&[u8], SystemTrustError> {
    let invalid = || {
        SystemTrustError::new(
            SystemTrustErrorKind::Invalid,
            "certificate is not a DER X.509 structure",
        )
    };
    let outer = read_der_tlv(certificate, 0, certificate.len()).ok_or_else(invalid)?;
    if outer.tag != 0x30 || outer.end != certificate.len() {
        return Err(invalid());
    }
    let tbs = read_der_tlv(certificate, outer.content, outer.end).ok_or_else(invalid)?;
    if tbs.tag != 0x30 {
        return Err(invalid());
    }
    let mut offset = tbs.content;
    let first = read_der_tlv(certificate, offset, tbs.end).ok_or_else(invalid)?;
    if first.tag == 0xa0 {
        offset = first.end;
    }
    for _ in 0..5 {
        let field = read_der_tlv(certificate, offset, tbs.end).ok_or_else(invalid)?;
        offset = field.end;
    }
    let spki = read_der_tlv(certificate, offset, tbs.end).ok_or_else(invalid)?;
    if spki.tag != 0x30 {
        return Err(invalid());
    }
    let bytes = &certificate[spki.start..spki.end];
    validate_spki_der(bytes)?;
    Ok(bytes)
}

/// Default HTTPS verifier backed by the host operating-system trust store.
///
/// On Apple platforms this delegates to the native Security.framework
/// evaluation, preserving platform distrust decisions, unless `SSL_CERT_FILE`
/// or `SSL_CERT_DIR` selects explicit PEM roots. An explicit selection takes
/// precedence and behaves like other platforms: it verifies through
/// rustls-webpki, reloads when the selected files change, and fails closed
/// when they are missing, unreadable, empty, or invalid. Elsewhere it verifies
/// against PEM system roots through rustls-webpki and reloads them when the
/// store changes. A failed reload fails the handshake rather than reusing
/// stale trust.
///
/// On Unix, change detection compares device, inode, and change time, so an
/// atomic replacement or a symlink retarget is observed even when modification
/// time and length are preserved. Other platforms compare only modification
/// time and length, so a replacement that preserves both is not detected
/// before the process restarts.
#[derive(Debug)]
pub struct SystemVerifier {
    provider: Arc<CryptoProvider>,
    state: Mutex<State>,
}

#[derive(Debug)]
enum State {
    #[cfg(target_vendor = "apple")]
    Platform {
        verifier: Option<Arc<rustls_platform_verifier::Verifier>>,
    },
    #[cfg(target_vendor = "apple")]
    File {
        cached: Option<CachedVerifier>,
    },
    #[cfg(not(target_vendor = "apple"))]
    Native {
        cached: Option<CachedVerifier>,
    },
}

#[derive(Debug)]
struct CachedVerifier {
    verifier: Arc<rustls::client::WebPkiServerVerifier>,
    fingerprint: TrustFingerprint,
}

impl SystemVerifier {
    /// Creates a verifier that loads system trust on first use.
    ///
    /// Construction never touches the filesystem so infallible client
    /// constructors stay infallible. The first handshake loads the store and
    /// fails closed when it is missing, unreadable, empty, or invalid.
    pub fn new(provider: Arc<CryptoProvider>) -> Self {
        Self {
            provider,
            state: Mutex::new(State::initial()),
        }
    }

    /// Loads system trust now, failing closed when unavailable.
    ///
    /// Builders that return `Result` call this to surface configuration
    /// failures at build time instead of on first use.
    pub fn preload(&self) -> Result<(), SystemTrustError> {
        self.loaded_state().map(drop)
    }

    /// Reports the trusted source after loading the store.
    ///
    /// On Apple platforms this distinguishes native evaluation from PEM files
    /// selected through `SSL_CERT_FILE` or `SSL_CERT_DIR`.
    pub fn trust_source(&self) -> Result<SystemTrustSource, SystemTrustError> {
        Ok(self.loaded_state()?.source())
    }

    fn loaded_state(&self) -> Result<std::sync::MutexGuard<'_, State>, SystemTrustError> {
        let mut state = self.state.lock().map_err(|_| {
            SystemTrustError::new(
                SystemTrustErrorKind::Unavailable,
                "system trust state is unavailable",
            )
        })?;
        state.ensure_loaded(&self.provider)?;
        Ok(state)
    }

    fn verifier_for_handshake(&self) -> Result<Arc<dyn ServerCertVerifier>, SystemTrustError> {
        Ok(self.loaded_state()?.active_verifier())
    }
}

impl State {
    fn initial() -> Self {
        #[cfg(target_vendor = "apple")]
        {
            State::Platform { verifier: None }
        }
        #[cfg(not(target_vendor = "apple"))]
        {
            State::Native { cached: None }
        }
    }

    fn ensure_loaded(&mut self, provider: &Arc<CryptoProvider>) -> Result<(), SystemTrustError> {
        match self {
            #[cfg(target_vendor = "apple")]
            State::Platform { .. } | State::File { .. } => {
                if env_override_active() {
                    if matches!(self, State::Platform { .. }) {
                        *self = State::File { cached: None };
                    }
                    let State::File { cached } = self else {
                        unreachable!("env override uses file trust");
                    };
                    let was_loaded = cached.is_some();
                    let fingerprint = TrustFingerprint::capture()
                        .map_err(|error| error.during_reload(was_loaded))?;
                    let fresh = match cached.as_ref() {
                        Some(current) if current.fingerprint == fingerprint => return Ok(()),
                        _ => true,
                    };
                    if fresh {
                        let (verifier, fingerprint) = load_native_verifier(provider, fingerprint)
                            .map_err(|error| error.during_reload(was_loaded))?;
                        *cached = Some(CachedVerifier {
                            verifier,
                            fingerprint,
                        });
                    }
                    Ok(())
                } else {
                    if matches!(self, State::File { .. }) {
                        *self = State::Platform { verifier: None };
                    }
                    let State::Platform { verifier } = self else {
                        unreachable!("platform trust uses native evaluation");
                    };
                    if verifier.is_none() {
                        let native =
                            rustls_platform_verifier::Verifier::new(provider.clone()).map_err(
                                |error| {
                                    SystemTrustError::new(
                                        SystemTrustErrorKind::Unavailable,
                                        format!("native verification is unavailable: {error}"),
                                    )
                                },
                            )?;
                        *verifier = Some(Arc::new(native));
                    }
                    Ok(())
                }
            }
            #[cfg(not(target_vendor = "apple"))]
            State::Native { cached } => {
                let was_loaded = cached.is_some();
                let fingerprint = TrustFingerprint::capture()
                    .map_err(|error| error.during_reload(was_loaded))?;
                let fresh = match cached.as_ref() {
                    Some(current) if current.fingerprint == fingerprint => return Ok(()),
                    _ => true,
                };
                if fresh {
                    let (verifier, fingerprint) = load_native_verifier(provider, fingerprint)
                        .map_err(|error| error.during_reload(was_loaded))?;
                    *cached = Some(CachedVerifier {
                        verifier,
                        fingerprint,
                    });
                }
                Ok(())
            }
        }
    }

    fn source(&self) -> SystemTrustSource {
        #[cfg(target_vendor = "apple")]
        {
            match self {
                State::Platform { .. } => SystemTrustSource::Platform,
                State::File { cached } => match cached {
                    Some(cached) => SystemTrustSource::Files {
                        file: cached
                            .fingerprint
                            .file
                            .as_ref()
                            .map(|tracked| tracked.path.clone()),
                        directories: cached
                            .fingerprint
                            .dirs
                            .iter()
                            .map(|tracked| tracked.path.clone())
                            .collect(),
                    },
                    None => SystemTrustSource::Files {
                        file: None,
                        directories: Vec::new(),
                    },
                },
            }
        }
        #[cfg(not(target_vendor = "apple"))]
        {
            SystemTrustSource::NativeStore
        }
    }

    fn active_verifier(&self) -> Arc<dyn ServerCertVerifier> {
        match self {
            #[cfg(target_vendor = "apple")]
            State::Platform { verifier } => verifier
                .as_ref()
                .expect("system trust is loaded before use")
                .clone()
                as Arc<dyn ServerCertVerifier>,
            #[cfg(target_vendor = "apple")]
            State::File { cached } => cached
                .as_ref()
                .map(|current| current.verifier.clone() as Arc<dyn ServerCertVerifier>)
                .expect("system trust is loaded before use"),
            #[cfg(not(target_vendor = "apple"))]
            State::Native { cached } => cached
                .as_ref()
                .map(|current| current.verifier.clone() as Arc<dyn ServerCertVerifier>)
                .expect("system trust is loaded before use"),
        }
    }
}

/// Native description of a rejected chain missing an issuer. Available by
/// downcasting the source of Rustls `CertificateError::Other`.
#[derive(Debug)]
pub struct PlatformChainFailure(String);

impl fmt::Display for PlatformChainFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PlatformChainFailure {}

#[cfg(target_vendor = "apple")]
fn chain_failure(
    leaf: &CertificateDer<'_>,
    intermediates: &[CertificateDer<'_>],
    name: &ServerName<'_>,
) -> Option<PlatformChainFailure> {
    use security_framework::certificate::SecCertificate;
    use security_framework::policy::SecPolicy;
    use security_framework::secure_transport::SslProtocolSide;
    use security_framework::trust::SecTrust;

    // rustls-platform-verifier drops the CFError for errSecCreateChainFailed.
    // Recover only the description, offline, after the original rejection.
    let chain = std::iter::once(leaf)
        .chain(intermediates)
        .map(|cert| SecCertificate::from_der(cert.as_ref()))
        .collect::<Result<Vec<_>, _>>().ok()?;
    let policy = SecPolicy::create_ssl(SslProtocolSide::SERVER, Some(&name.to_str()));
    let mut trust = SecTrust::create_with_certificates(&chain, &[policy]).ok()?;
    trust.set_network_fetch_allowed(false).ok()?;
    let reason = trust.evaluate_with_error().err()?;
    (reason.code() == -25318).then(|| PlatformChainFailure(reason.to_string()))
}

#[cfg(any(target_vendor = "apple", test))]
fn platform_diagnostic(
    error: TlsError,
    leaf: &CertificateDer<'_>,
    name: &ServerName<'_>,
) -> TlsError {
    use rustls::CertificateError;
    use rustls::Error::InvalidCertificate;

    match &error {
        InvalidCertificate(CertificateError::NotValidForName) => {
            if let Ok(cert) = rustls::server::ParsedCertificate::try_from(leaf) {
                if let Err(detail @ InvalidCertificate(CertificateError::NotValidForNameContext { .. })) =
                    rustls::client::verify_server_name(&cert, name)
                {
                    return detail;
                }
            }
        }
        // rustls-platform-verifier retains errSecNotTrusted only as a suffix.
        InvalidCertificate(CertificateError::Other(reason))
            if reason.to_string().ends_with(": -67843") =>
        {
            return InvalidCertificate(CertificateError::UnknownIssuer);
        }
        _ => {}
    }
    error
}

impl ServerCertVerifier for SystemVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        let state = self.loaded_state().map_err(TlsError::from)?;
        #[cfg(target_vendor = "apple")]
        let platform = matches!(*state, State::Platform { .. });
        let verifier = state.active_verifier();
        drop(state);
        let result = verifier.verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now);
        #[cfg(target_vendor = "apple")]
        if platform {
            return result.map_err(|error| {
                if matches!(error, TlsError::InvalidCertificate(rustls::CertificateError::UnknownIssuer)) {
                    if let Some(detail) = chain_failure(end_entity, intermediates, server_name) {
                        return TlsError::InvalidCertificate(rustls::CertificateError::Other(
                            rustls::OtherError(Arc::new(detail)),
                        ));
                    }
                }
                platform_diagnostic(error, end_entity, server_name)
            });
        }
        result
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        let verifier = self
            .verifier_for_handshake()
            .map_err(TlsError::from)?;
        verifier.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        let verifier = self
            .verifier_for_handshake()
            .map_err(TlsError::from)?;
        verifier.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Builds a client configuration that verifies against system trust.
///
/// The verifier refreshes the store as it changes. Explicit roots and
/// caller-provided verifiers must use another constructor.
/// Session resumption is disabled so every new connection verifies current trust.
pub fn system_client_config(
    provider: Arc<CryptoProvider>,
    alpn_protocols: Vec<Vec<u8>>,
    protocol_versions: Option<Vec<&'static rustls::SupportedProtocolVersion>>,
) -> Result<rustls::ClientConfig, SystemTrustError> {
    system_client_config_with_source(provider, alpn_protocols, protocol_versions)
        .map(|(config, _)| config)
}

/// Builds a system-trust client configuration and reports the source used.
pub fn system_client_config_with_source(
    provider: Arc<CryptoProvider>,
    alpn_protocols: Vec<Vec<u8>>,
    protocol_versions: Option<Vec<&'static rustls::SupportedProtocolVersion>>,
) -> Result<(rustls::ClientConfig, SystemTrustSource), SystemTrustError> {
    let verifier = Arc::new(SystemVerifier::new(provider.clone()));
    verifier.preload()?;
    let source = verifier.trust_source()?;
    Ok((
        finish_system_config(provider, verifier, alpn_protocols, protocol_versions)?,
        source,
    ))
}

/// Builds a system-trust configuration without touching the filesystem.
///
/// The first handshake loads the store and fails closed when it is missing,
/// unreadable, empty, or invalid. This constructor stays infallible: a
/// provider that rejects Rustls' safe default protocol versions panics.
/// Fallible builders report that rejection as
/// [`SystemTrustErrorKind::Unsupported`].
pub fn system_client_config_lazy(
    provider: Arc<CryptoProvider>,
    alpn_protocols: Vec<Vec<u8>>,
) -> rustls::ClientConfig {
    let verifier = Arc::new(SystemVerifier::new(provider.clone()));
    finish_system_config(provider, verifier, alpn_protocols, None)
        .expect("safe default TLS protocol versions are supported")
}

fn client_builder_for_versions(
    provider: Arc<CryptoProvider>,
    protocol_versions: Option<Vec<&'static rustls::SupportedProtocolVersion>>,
) -> Result<rustls::ConfigBuilder<rustls::ClientConfig, rustls::WantsVerifier>, SystemTrustError>
{
    let builder = rustls::ClientConfig::builder_with_provider(provider);
    match protocol_versions {
        Some(versions) => builder.with_protocol_versions(&versions),
        None => builder.with_safe_default_protocol_versions(),
    }
    .map_err(|error| {
        SystemTrustError::new(
            SystemTrustErrorKind::Unsupported,
            format!("TLS protocol versions are unsupported: {error}"),
        )
    })
}

fn finish_system_config(
    provider: Arc<CryptoProvider>,
    verifier: Arc<SystemVerifier>,
    alpn_protocols: Vec<Vec<u8>>,
    protocol_versions: Option<Vec<&'static rustls::SupportedProtocolVersion>>,
) -> Result<rustls::ClientConfig, SystemTrustError> {
    let builder = client_builder_for_versions(provider, protocol_versions)?;
    let mut config = builder
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    config.alpn_protocols = alpn_protocols;
    config.resumption = rustls::client::Resumption::disabled();
    Ok(config)
}

/// Builds a client configuration with system trust and mutual TLS identity.
pub fn system_client_config_with_auth(
    provider: Arc<CryptoProvider>,
    alpn_protocols: Vec<Vec<u8>>,
    protocol_versions: Option<Vec<&'static rustls::SupportedProtocolVersion>>,
    certificate_chain: Vec<CertificateDer<'static>>,
    private_key: rustls::pki_types::PrivateKeyDer<'static>,
) -> Result<rustls::ClientConfig, SystemTrustError> {
    system_client_config_with_auth_and_source(
        provider,
        alpn_protocols,
        protocol_versions,
        certificate_chain,
        private_key,
    )
    .map(|(config, _)| config)
}

/// Builds a system-trust configuration with a client identity and reports
/// the trust source used.
pub fn system_client_config_with_auth_and_source(
    provider: Arc<CryptoProvider>,
    alpn_protocols: Vec<Vec<u8>>,
    protocol_versions: Option<Vec<&'static rustls::SupportedProtocolVersion>>,
    certificate_chain: Vec<CertificateDer<'static>>,
    private_key: rustls::pki_types::PrivateKeyDer<'static>,
) -> Result<(rustls::ClientConfig, SystemTrustSource), SystemTrustError> {
    let verifier = Arc::new(SystemVerifier::new(provider.clone()));
    verifier.preload()?;
    let source = verifier.trust_source()?;
    let builder = client_builder_for_versions(provider, protocol_versions)?;
    let mut config = builder
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(certificate_chain, private_key)
        .map_err(|error| {
            SystemTrustError::new(
                SystemTrustErrorKind::Invalid,
                format!("client identity is invalid: {error}"),
            )
        })?;
    config.alpn_protocols = alpn_protocols;
    config.resumption = rustls::client::Resumption::disabled();
    Ok((config, source))
}

/// Builds a Rustls client configuration with system trust or explicit roots.
///
/// This is the shared policy used by both h12tiny clients: Graviola or an
/// explicit provider is selected by the caller, system trust loads eagerly and
/// refreshes on later handshakes, and explicit roots are never merged with it.
pub struct SystemClientConfigBuilder {
    provider: Arc<CryptoProvider>,
    trust: ClientTrust,
    alpn_protocols: Vec<Vec<u8>>,
    protocol_versions: Option<Vec<&'static rustls::SupportedProtocolVersion>>,
    client_auth: ClientAuthentication,
    pins: Option<Vec<SpkiPin>>,
}

enum ClientTrust {
    System,
    Explicit(rustls::RootCertStore),
    Disabled,
}

enum ClientAuthentication {
    None,
    Certificates {
        certificate_chain: Vec<CertificateDer<'static>>,
        private_key: rustls::pki_types::PrivateKeyDer<'static>,
    },
}

impl SystemClientConfigBuilder {
    /// Starts with system trust and the supplied ALPN offerings.
    pub fn new(provider: Arc<CryptoProvider>, alpn_protocols: Vec<Vec<u8>>) -> Self {
        Self {
            provider,
            trust: ClientTrust::System,
            alpn_protocols,
            protocol_versions: None,
            client_auth: ClientAuthentication::None,
            pins: None,
        }
    }

    /// Replaces the system trust store with an explicit one.
    ///
    /// Replacement never merges with system roots.
    pub fn root_certificates(mut self, roots: rustls::RootCertStore) -> Self {
        self.trust = ClientTrust::Explicit(roots);
        self
    }

    /// Replaces system trust with roots loaded from one PEM file.
    ///
    /// Loading fails closed on unreadable, empty, malformed, or
    /// non-certificate input and never merges system roots.
    pub fn root_certificates_from_pem_file(
        mut self,
        path: &Path,
    ) -> Result<Self, SystemTrustError> {
        self.trust = ClientTrust::Explicit(root_store_from_pem_file(path)?);
        Ok(self)
    }

    /// Replaces system trust with roots loaded from PEM files in one
    /// directory.
    ///
    /// Loading fails closed on unreadable, empty, malformed, or
    /// non-certificate input and never merges system roots.
    pub fn root_certificates_from_pem_directory(
        mut self,
        path: &Path,
    ) -> Result<Self, SystemTrustError> {
        self.trust = ClientTrust::Explicit(root_store_from_pem_directory(path)?);
        Ok(self)
    }

    /// Adds one trust anchor, snapshotting system roots first when needed.
    pub fn add_root_certificate(
        mut self,
        certificate: CertificateDer<'static>,
    ) -> Result<Self, SystemTrustError> {
        let roots = match &mut self.trust {
            ClientTrust::Explicit(roots) => roots,
            ClientTrust::Disabled => {
                return Err(SystemTrustError::new(
                    SystemTrustErrorKind::Invalid,
                    "cannot add a root certificate after certificate verification is disabled",
                ));
            }
            ClientTrust::System => {
                let snapshot = system_roots_snapshot(&self.provider)?;
                self.trust = ClientTrust::Explicit(snapshot);
                let ClientTrust::Explicit(roots) = &mut self.trust else {
                    unreachable!("trust was just replaced");
                };
                roots
            }
        };
        roots.add(certificate).map_err(|error| {
            SystemTrustError::new(
                SystemTrustErrorKind::Invalid,
                format!("trust anchor is unusable: {error}"),
            )
        })?;
        Ok(self)
    }

    /// Replaces the ALPN offerings sent during TLS negotiation.
    pub fn alpn_protocols(mut self, protocols: impl IntoIterator<Item = Vec<u8>>) -> Self {
        self.alpn_protocols = protocols.into_iter().collect();
        self
    }

    /// Restricts TLS negotiation to exactly these protocol versions.
    pub fn protocol_versions(
        mut self,
        versions: impl IntoIterator<Item = &'static rustls::SupportedProtocolVersion>,
    ) -> Self {
        self.protocol_versions = Some(versions.into_iter().collect());
        self
    }

    /// Configures no TLS client authentication, which is the default.
    pub fn no_client_auth(mut self) -> Self {
        self.client_auth = ClientAuthentication::None;
        self
    }

    /// Configures a certificate chain and private key for mutual TLS.
    pub fn client_auth(
        mut self,
        certificate_chain: Vec<CertificateDer<'static>>,
        private_key: rustls::pki_types::PrivateKeyDer<'static>,
    ) -> Self {
        self.client_auth = ClientAuthentication::Certificates {
            certificate_chain,
            private_key,
        };
        self
    }

    /// Loads a client certificate chain and private key from PEM files.
    ///
    /// `private_key` defaults to the certificate file when `None`, which
    /// supports combined PEM files. Loading fails closed on unreadable, empty,
    /// malformed, encrypted, or ambiguous input.
    pub fn client_auth_from_pem_files(
        mut self,
        certificate_chain: &Path,
        private_key: Option<&Path>,
    ) -> Result<Self, SystemTrustError> {
        let (certificate_chain, private_key) =
            client_identity_from_pem_files(certificate_chain, private_key)?;
        self.client_auth = ClientAuthentication::Certificates {
            certificate_chain,
            private_key,
        };
        Ok(self)
    }

    /// Requires the server leaf public key to match at least one pin.
    ///
    /// Pinning is enforced after certificate validation when verification is
    /// enabled, and alone when verification is disabled. An empty pin list
    /// fails closed. Configurations with pins disable session resumption so
    /// every new connection verifies the presented public key.
    pub fn pinned_public_keys(
        mut self,
        pins: impl IntoIterator<Item = SpkiPin>,
    ) -> Result<Self, SystemTrustError> {
        let pins: Vec<SpkiPin> = pins.into_iter().collect();
        if pins.is_empty() {
            return Err(SystemTrustError::new(
                SystemTrustErrorKind::Invalid,
                "at least one pinned public key is required",
            ));
        }
        self.pins = Some(pins);
        Ok(self)
    }

    /// Disables server certificate chain and hostname verification.
    ///
    /// This is an explicit, dangerous opt-in for callers that require
    /// certificate verification to be off. TLS handshake signature checks
    /// still use the configured provider, and configured public-key pins are
    /// still enforced. System and explicit roots are not used. Session
    /// resumption is disabled so each new connection runs the configured
    /// checks.
    pub fn danger_no_certificate_verification(mut self) -> Self {
        self.trust = ClientTrust::Disabled;
        self
    }

    /// Finishes the Rustls configuration.
    pub fn build(self) -> Result<rustls::ClientConfig, SystemTrustError> {
        self.build_with_trust_source().map(|(config, _)| config)
    }

    /// Finishes the Rustls configuration and reports the trust source used.
    pub fn build_with_trust_source(
        self,
    ) -> Result<(rustls::ClientConfig, ClientTrustSource), SystemTrustError> {
        let Self {
            provider,
            trust,
            alpn_protocols,
            protocol_versions,
            client_auth,
            pins,
        } = self;
        match (trust, client_auth, pins) {
            (ClientTrust::System, ClientAuthentication::None, None) => {
                let (config, source) = system_client_config_with_source(
                    provider,
                    alpn_protocols,
                    protocol_versions,
                )?;
                Ok((config, ClientTrustSource::System(source)))
            }
            (
                ClientTrust::System,
                ClientAuthentication::Certificates {
                    certificate_chain,
                    private_key,
                },
                None,
            ) => {
                let (config, source) = system_client_config_with_auth_and_source(
                    provider,
                    alpn_protocols,
                    protocol_versions,
                    certificate_chain,
                    private_key,
                )?;
                Ok((config, ClientTrustSource::System(source)))
            }
            (ClientTrust::System, client_auth, Some(pins)) => {
                let verifier = Arc::new(SystemVerifier::new(provider.clone()));
                verifier.preload()?;
                let source = verifier.trust_source()?;
                let verifier: Arc<dyn ServerCertVerifier> = verifier;
                let config = finish_config_with_verifier(
                    provider,
                    protocol_versions,
                    alpn_protocols,
                    Arc::new(PinnedServerVerifier {
                        inner: verifier,
                        pins,
                    }),
                    client_auth,
                )?;
                Ok((config, ClientTrustSource::System(source)))
            }
            (ClientTrust::Explicit(roots), client_auth, None) => {
                let builder = client_builder_for_versions(provider, protocol_versions)?;
                let mut config = match client_auth {
                    ClientAuthentication::None => {
                        builder.with_root_certificates(roots).with_no_client_auth()
                    }
                    ClientAuthentication::Certificates {
                        certificate_chain,
                        private_key,
                    } => builder
                        .with_root_certificates(roots)
                        .with_client_auth_cert(certificate_chain, private_key)
                        .map_err(invalid_client_identity)?,
                };
                config.alpn_protocols = alpn_protocols;
                Ok((config, ClientTrustSource::ExplicitRoots))
            }
            (ClientTrust::Explicit(roots), client_auth, Some(pins)) => {
                let verifier = rustls::client::WebPkiServerVerifier::builder_with_provider(
                    Arc::new(roots),
                    provider.clone(),
                )
                .build()
                .map_err(|error| {
                    SystemTrustError::new(
                        SystemTrustErrorKind::Unavailable,
                        format!("explicit root verifier failed to build: {error}"),
                    )
                })?;
                let verifier: Arc<dyn ServerCertVerifier> = verifier;
                let config = finish_config_with_verifier(
                    provider,
                    protocol_versions,
                    alpn_protocols,
                    Arc::new(PinnedServerVerifier {
                        inner: verifier,
                        pins,
                    }),
                    client_auth,
                )?;
                Ok((config, ClientTrustSource::ExplicitRoots))
            }
            (ClientTrust::Disabled, client_auth, pins) => {
                let verifier: Arc<dyn ServerCertVerifier> =
                    Arc::new(NoCertificateVerification { provider: provider.clone() });
                let verifier: Arc<dyn ServerCertVerifier> = match pins {
                    Some(pins) => Arc::new(PinnedServerVerifier {
                        inner: verifier,
                        pins,
                    }),
                    None => verifier,
                };
                let config = finish_config_with_verifier(
                    provider,
                    protocol_versions,
                    alpn_protocols,
                    verifier,
                    client_auth,
                )?;
                Ok((config, ClientTrustSource::VerificationDisabled))
            }
        }
    }
}

fn invalid_client_identity(error: TlsError) -> SystemTrustError {
    SystemTrustError::new(
        SystemTrustErrorKind::Invalid,
        format!("client identity is invalid: {error}"),
    )
}

fn finish_config_with_verifier(
    provider: Arc<CryptoProvider>,
    protocol_versions: Option<Vec<&'static rustls::SupportedProtocolVersion>>,
    alpn_protocols: Vec<Vec<u8>>,
    verifier: Arc<dyn ServerCertVerifier>,
    client_auth: ClientAuthentication,
) -> Result<rustls::ClientConfig, SystemTrustError> {
    let builder = client_builder_for_versions(provider, protocol_versions)?;
    let builder = builder
        .dangerous()
        .with_custom_certificate_verifier(verifier);
    let mut config = match client_auth {
        ClientAuthentication::None => builder.with_no_client_auth(),
        ClientAuthentication::Certificates {
            certificate_chain,
            private_key,
        } => builder
            .with_client_auth_cert(certificate_chain, private_key)
            .map_err(invalid_client_identity)?,
    };
    config.alpn_protocols = alpn_protocols;
    config.resumption = rustls::client::Resumption::disabled();
    Ok(config)
}

#[derive(Debug)]
struct PinnedServerVerifier {
    inner: Arc<dyn ServerCertVerifier>,
    pins: Vec<SpkiPin>,
}

impl ServerCertVerifier for PinnedServerVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        let verified = self.inner.verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        )?;
        let digest = certificate_spki_sha256(end_entity.as_ref()).map_err(|error| {
            TlsError::General(format!(
                "server certificate public key cannot be pinned: {}",
                error.message()
            ))
        })?;
        if self.pins.iter().any(|pin| pin.digest == digest) {
            Ok(verified)
        } else {
            Err(pin_mismatch())
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

#[derive(Debug)]
struct NoCertificateVerification {
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for NoCertificateVerification {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Snapshots the current system roots into an explicit store.
///
/// Used when a caller adds anchors to the default trust. The snapshot
/// boundary is the build; later system changes do not affect it.
pub fn system_roots_snapshot(
    provider: &Arc<CryptoProvider>,
) -> Result<rustls::RootCertStore, SystemTrustError> {
    let _ = provider;
    require_designated_file_usable(designated_bundle_file().as_deref())?;
    let result = rustls_native_certs::load_native_certs();
    if result.certs.is_empty() {
        let detail = result
            .errors
            .first()
            .map(|error| error.to_string())
            .unwrap_or_else(|| "no CA certificates found".to_string());
        return Err(SystemTrustError::new(
            SystemTrustErrorKind::Empty,
            format!("no usable CA certificates: {detail}"),
        ));
    }
    let mut roots = rustls::RootCertStore::empty();
    let _ = roots.add_parsable_certificates(result.certs);
    if roots.is_empty() {
        return Err(SystemTrustError::new(
            SystemTrustErrorKind::Empty,
            "no parsable CA certificates in the system store",
        ));
    }
    Ok(roots)
}

#[cfg(target_vendor = "apple")]
fn env_override_active() -> bool {
    if std::env::var_os(openssl_probe::ENV_CERT_FILE).is_some() {
        return true;
    }
    match std::env::var_os(openssl_probe::ENV_CERT_DIR) {
        Some(dirs) => std::env::split_paths(&dirs).any(|path| !path.as_os_str().is_empty()),
        None => false,
    }
}

/// Explicit bundle file the aggregate load treats as authoritative.
///
/// `SSL_CERT_FILE` when set, otherwise the probed default certificate file.
/// Discovered directories are supplementary: entry failures there are
/// tolerated, but the designated file must parse to at least one usable root
/// or loading fails closed instead of silently serving a partial store.
fn designated_bundle_file() -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os(openssl_probe::ENV_CERT_FILE) {
        return Some(PathBuf::from(explicit));
    }
    openssl_probe::probe().cert_file
}

/// Requires the designated bundle file, when one is configured, to parse to
/// at least one usable root. Every `CERTIFICATE` block must base64-decode
/// and admission-test as a CA certificate; the first failure rejects the
/// file. Supplementary directory entries keep the aggregate loader's
/// leniency.
fn require_designated_file_usable(designated: Option<&Path>) -> Result<(), SystemTrustError> {
    let Some(path) = designated else {
        return Ok(());
    };
    let bytes = std::fs::read(path).map_err(|error| {
        SystemTrustError::new(
            SystemTrustErrorKind::Unreadable,
            format!("designated CA file {} is unreadable: {error}", path.display()),
        )
    })?;
    let text = std::str::from_utf8(&bytes).map_err(|_| {
        SystemTrustError::new(
            SystemTrustErrorKind::Invalid,
            format!("designated CA file {} is not UTF-8 PEM", path.display()),
        )
    })?;
    let mut blocks = 0;
    let mut usable = 0;
    let mut rest = text;
    while let Some(begin) = rest.find("-----BEGIN CERTIFICATE-----") {
        let after_begin = &rest[begin + "-----BEGIN CERTIFICATE-----".len()..];
        let Some(end) = after_begin.find("-----END CERTIFICATE-----") else {
            return Err(SystemTrustError::new(
                SystemTrustErrorKind::Invalid,
                format!(
                    "designated CA file {} has an unterminated CERTIFICATE block",
                    path.display()
                ),
            ));
        };
        blocks += 1;
        let encoded: String = after_begin[..end]
            .chars()
            .filter(|character| !character.is_ascii_whitespace())
            .collect();
        let der = base64::Engine::decode(
            &base64::engine::general_purpose::STANDARD,
            encoded.as_bytes(),
        )
        .map_err(|error| {
            SystemTrustError::new(
                SystemTrustErrorKind::Invalid,
                format!(
                    "designated CA file {} has an undecodable CERTIFICATE block: {error}",
                    path.display()
                ),
            )
        })?;
        let mut probe = rustls::RootCertStore::empty();
        probe.add(CertificateDer::from(der)).map_err(|error| {
            SystemTrustError::new(
                SystemTrustErrorKind::Invalid,
                format!(
                    "designated CA file {} has an unusable root: {error:?}",
                    path.display()
                ),
            )
        })?;
        usable += 1;
        rest = &after_begin[end + "-----END CERTIFICATE-----".len()..];
    }
    if blocks == 0 || usable == 0 {
        return Err(SystemTrustError::new(
            SystemTrustErrorKind::Empty,
            format!(
                "designated CA file {} contains no usable certificates",
                path.display()
            ),
        ));
    }
    Ok(())
}

fn load_native_verifier(
    provider: &Arc<CryptoProvider>,
    fingerprint: TrustFingerprint,
) -> Result<(Arc<rustls::client::WebPkiServerVerifier>, TrustFingerprint), SystemTrustError> {
    require_designated_file_usable(
        fingerprint
            .file
            .as_ref()
            .map(|tracked| tracked.path.as_path()),
    )?;
    let result = rustls_native_certs::load_native_certs();
    if result.certs.is_empty() {
        let detail = result
            .errors
            .first()
            .map(|error| error.to_string())
            .unwrap_or_else(|| "no CA certificates found".to_string());
        return Err(SystemTrustError::new(
            SystemTrustErrorKind::Empty,
            format!("no usable CA certificates: {detail}"),
        ));
    }
    let mut roots = rustls::RootCertStore::empty();
    let (added, _ignored) = roots.add_parsable_certificates(result.certs);
    if roots.is_empty() {
        return Err(SystemTrustError::new(
            SystemTrustErrorKind::Empty,
            format!("no parsable CA certificates ({added} decoded, none usable)"),
        ));
    }
    let verifier = rustls::client::WebPkiServerVerifier::builder_with_provider(
        Arc::new(roots),
        provider.clone(),
    )
    .build()
    .map_err(|error| SystemTrustError::new(
        SystemTrustErrorKind::Unavailable,
        format!("system verifier failed to build: {error}"),
    ))?;
    Ok((verifier, fingerprint))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TrustFingerprint {
    env_file: Option<OsString>,
    env_dir: Option<OsString>,
    file: Option<TrackedFile>,
    dirs: Vec<TrackedDir>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TrackedFile {
    path: PathBuf,
    modified: Option<SystemTime>,
    size: u64,
    identity: Option<FileIdentity>,
}

/// Filesystem identity that survives mtime/size preservation.
///
/// Modification time and length miss atomic replacement (`rename` over the
/// path) and symlink retargeting when the replacement keeps both. The device
/// plus inode names the exact object, and the change time advances on every
/// content or metadata mutation, including ones that preserve mtime and size:
/// `utimensat` can forge mtime/atime but never ctime.
///
/// Both identities are recorded when the path is a symlink: the link itself
/// (retargeting replaces the link) and the fully resolved target (a nested
/// retarget further down the chain replaces the final object while every
/// outer link stays untouched, as when Laputa flips `active` beneath the
/// canonical bundle symlink). A non-symlink records only its own identity.
/// Dangling or looping links record the link identity with no target.
///
/// Non-Unix platforms keep the portable mtime/length fingerprint: atomic
/// replacement or retargeting that preserves both is not detected there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileIdentity {
    device: u64,
    inode: u64,
    change_sec: i64,
    change_nsec: i64,
    is_symlink: bool,
    target: Option<ResolvedTarget>,
}

/// Identity of the fully resolved file behind a symlink chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ResolvedTarget {
    device: u64,
    inode: u64,
    change_sec: i64,
    change_nsec: i64,
}

#[cfg(unix)]
fn file_identity(path: &Path) -> Option<FileIdentity> {
    use std::os::unix::fs::MetadataExt as _;
    let link = std::fs::symlink_metadata(path).ok()?;
    if !link.is_symlink() {
        let target = std::fs::metadata(path).ok()?;
        return Some(FileIdentity {
            device: target.dev(),
            inode: target.ino(),
            change_sec: target.ctime(),
            change_nsec: target.ctime_nsec(),
            is_symlink: false,
            target: None,
        });
    }
    let resolved = std::fs::metadata(path).ok().map(|target| ResolvedTarget {
        device: target.dev(),
        inode: target.ino(),
        change_sec: target.ctime(),
        change_nsec: target.ctime_nsec(),
    });
    Some(FileIdentity {
        device: link.dev(),
        inode: link.ino(),
        change_sec: link.ctime(),
        change_nsec: link.ctime_nsec(),
        is_symlink: true,
        target: resolved,
    })
}

#[cfg(not(unix))]
fn file_identity(_path: &Path) -> Option<FileIdentity> {
    None
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TrackedDir {
    path: PathBuf,
    modified: Option<SystemTime>,
    identity: Option<FileIdentity>,
    entries: FxHashMap<OsString, TrackedFile>,
}

impl TrustFingerprint {
    fn capture() -> Result<Self, SystemTrustError> {
        let env_file = std::env::var_os(openssl_probe::ENV_CERT_FILE);
        let env_dir = std::env::var_os(openssl_probe::ENV_CERT_DIR);
        let (file, dirs) = match (&env_file, &env_dir) {
            (None, None) => {
                let found = openssl_probe::probe();
                (found.cert_file, found.cert_dir)
            }
            _ => (
                env_file.as_ref().map(PathBuf::from),
                env_dir
                    .as_ref()
                    .map(|dirs| {
                        std::env::split_paths(dirs)
                            .filter(|path| !path.as_os_str().is_empty())
                            .collect()
                    })
                    .unwrap_or_default(),
            ),
        };
        let file = file.map(Self::track_file).transpose()?;
        let mut tracked_dirs = Vec::with_capacity(dirs.len());
        for dir in dirs {
            tracked_dirs.push(Self::track_dir(&dir)?);
        }
        Ok(Self {
            env_file,
            env_dir,
            file,
            dirs: tracked_dirs,
        })
    }

    fn track_file(path: PathBuf) -> Result<TrackedFile, SystemTrustError> {
        let metadata = std::fs::metadata(&path).map_err(|error| {
            SystemTrustError::new(
            SystemTrustErrorKind::Unreadable,
            format!("trust file {} is unreadable: {error}", path.display()),
        )
        })?;
        if !metadata.is_file() {
            return Err(SystemTrustError::new(
                SystemTrustErrorKind::Invalid,
                format!("trust path {} is not a file", path.display()),
            ));
        }
        Ok(TrackedFile {
            path: path.clone(),
            modified: metadata.modified().ok(),
            size: metadata.len(),
            identity: file_identity(&path),
        })
    }

    fn track_dir(path: &Path) -> Result<TrackedDir, SystemTrustError> {
        let metadata = std::fs::metadata(path).map_err(|error| {
            SystemTrustError::new(
                SystemTrustErrorKind::Unreadable,
                format!("trust directory {} is unreadable: {error}", path.display()),
            )
        })?;
        if !metadata.is_dir() {
            return Err(SystemTrustError::new(
                SystemTrustErrorKind::Invalid,
                format!("trust path {} is not a directory", path.display()),
            ));
        }
        let mut entries = FxHashMap::default();
        let listing = std::fs::read_dir(path).map_err(|error| {
            SystemTrustError::new(
                SystemTrustErrorKind::Unreadable,
                format!("trust directory {} cannot be listed: {error}", path.display()),
            )
        })?;
        for entry in listing {
            let entry = entry.map_err(|error| {
                SystemTrustError::new(
                    SystemTrustErrorKind::Unreadable,
                    format!(
                        "trust directory {} has an unreadable entry: {error}",
                        path.display()
                    ),
                )
            })?;
            let entry_path = entry.path();
            let entry_metadata = std::fs::metadata(&entry_path).map_err(|error| {
                SystemTrustError::new(
                    SystemTrustErrorKind::Unreadable,
                    format!("trust entry {} is unreadable: {error}", entry_path.display()),
                )
            })?;
            if !entry_metadata.is_file() {
                continue;
            }
            let entry_identity = file_identity(&entry_path);
            entries.insert(
                entry.file_name(),
                TrackedFile {
                    path: entry_path,
                    modified: entry_metadata.modified().ok(),
                    size: entry_metadata.len(),
                    identity: entry_identity,
                },
            );
        }
        Ok(TrackedDir {
            path: path.to_path_buf(),
            modified: metadata.modified().ok(),
            identity: file_identity(path),
            entries,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platform_name_detail_cannot_overrule_a_rejection() {
        use rustls::CertificateError::{NotValidForName, NotValidForNameContext, Revoked};
        use rustls::Error::InvalidCertificate;

        let leaf = CertificateDer::from(include_bytes!("../../h12tiny/tests/fixtures/tls/cert.der").as_slice());
        let other = ServerName::try_from("other.example").unwrap();
        let local = ServerName::try_from("localhost").unwrap();
        let rejected = InvalidCertificate(NotValidForName);
        assert!(matches!(
            platform_diagnostic(rejected.clone(), &leaf, &other),
            InvalidCertificate(NotValidForNameContext { expected, presented })
                if expected == other && presented.iter().any(|s| s.contains("localhost"))
        ));
        assert_eq!(platform_diagnostic(rejected.clone(), &leaf, &local), rejected);
        assert_eq!(platform_diagnostic(InvalidCertificate(Revoked), &leaf, &other), InvalidCertificate(Revoked));
    }

    #[test]
    fn only_the_platform_untrusted_code_maps_to_unknown_issuer() {
        use rustls::{CertificateError, OtherError};
        let leaf = CertificateDer::from(&[][..]);
        let name = ServerName::try_from("localhost").unwrap();
        let classify = |message: &'static str| {
            let reason = OtherError(Arc::new(std::io::Error::other(message)));
            platform_diagnostic(TlsError::InvalidCertificate(CertificateError::Other(reason)), &leaf, &name)
        };
        assert_eq!(classify("untrusted: -67843"), TlsError::InvalidCertificate(CertificateError::UnknownIssuer));
        assert!(matches!(classify("other: -678430"), TlsError::InvalidCertificate(CertificateError::Other(_))));
    }

    #[test]
    fn designated_bundle_failures_are_classified() {
        let directory = std::env::temp_dir().join(format!(
            "h12tiny-tls-system-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&directory).unwrap();

        let missing = directory.join("missing.pem");
        let error = require_designated_file_usable(Some(&missing)).unwrap_err();
        assert_eq!(error.kind(), SystemTrustErrorKind::Unreadable);

        let malformed = directory.join("malformed.pem");
        std::fs::write(
            &malformed,
            "-----BEGIN CERTIFICATE-----\n!!!not-base64!!!\n-----END CERTIFICATE-----\n",
        )
        .unwrap();
        let error = require_designated_file_usable(Some(&malformed)).unwrap_err();
        assert_eq!(error.kind(), SystemTrustErrorKind::Invalid);

        let empty = directory.join("empty.pem");
        std::fs::write(&empty, "").unwrap();
        let error = require_designated_file_usable(Some(&empty)).unwrap_err();
        assert_eq!(error.kind(), SystemTrustErrorKind::Empty);

        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn reload_classification_is_explicit() {
        let first_load =
            SystemTrustError::new(SystemTrustErrorKind::Unavailable, "first load");
        assert!(!first_load.is_reload());
        assert_eq!(first_load.kind(), SystemTrustErrorKind::Unavailable);

        let reload = SystemTrustError::new(SystemTrustErrorKind::Unreadable, "reload")
            .during_reload(true);
        assert!(reload.is_reload());
        assert_eq!(reload.kind(), SystemTrustErrorKind::Unreadable);
    }
}
