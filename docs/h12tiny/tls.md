# TLS configuration

TLS is selected with the `tls` feature on the client, server, or blocking
client role. The blocking client uses only synchronous Rustls and remains
HTTP/1.1-only.

## Client trust

Both clients verify HTTPS against the host operating-system trust store by
default. There is no embedded Mozilla root list. The default verifier is the
only layer that may change what a hostname validates against; private roots
and caller-supplied verifiers stay under caller control.

| Platform | Default backend | Distrust handling |
| --- | --- | --- |
| Linux and other Unix | System PEM store via `rustls-native-certs`, verified with rustls-webpki and the explicit Graviola provider | Certificate verification reloads changed stores; empty or unreadable stores fail closed |
| macOS | Native Security.framework evaluation via `rustls-platform-verifier` with the explicit Graviola provider, unless `SSL_CERT_FILE` or `SSL_CERT_DIR` selects PEM roots, which take precedence | Platform distrust and constraint decisions are honored as the OS reports them; an explicit file selection reloads on change and fails closed like Unix |

`openssl-probe` only locates the system CA paths. It is not a TLS or
cryptographic backend. Cryptography remains Rustls plus Graviola; the normal
dependency check still rejects `ring`, AWS-LC, OpenSSL, and native-TLS
backends.

A missing, unreadable, empty, or invalid system store fails the handshake
with a TLS error. The clients never silently fall back to embedded roots.

`ClientTlsConfigBuilder::build_with_trust_source()` reports whether explicit
roots won or which system source was used: native platform evaluation, PEM
files, or the platform certificate store. Direct users of
`h12tiny-tls-system` can classify failures with `SystemTrustError::kind()` and
distinguish a refresh from a first load with `is_reload()`. The async client
also records terminal request failures as `DebugEvent::ConnectionFailed` with
the error kind; like other debug events, it is a best-effort inspection hook,
not a metrics framework.

On Apple platforms a rejected hostname can include the requested name and
the leaf's alternative names. The system verifier enriches only a rejection
and preserves it even if the name check succeeds. It reports
`errSecNotTrusted` as Rustls `UnknownIssuer`. When the platform verifier
has discarded the reason for a missing issuer, an offline evaluation of
the same chain can recover the localized `errSecCreateChainFailed` message.
Only that code produces a `PlatformChainFailure` inside Rustls
`CertificateError::Other`. All other outcomes preserve the original failure.
Explicit roots and PEM verification skip this lookup.

With TLS enabled, the blocking
client's `Error::first_record_header()` returns the first five response bytes
of a failed handshake when available. Callers can distinguish a plaintext
HTTP reply without opening a second connection.

Trust sources have explicit authority. The designated certificate file
(`SSL_CERT_FILE` when set, otherwise the probed default) must parse to at
least one usable root: every `CERTIFICATE` block must base64-decode and
admission-test as a CA certificate, and the first failure rejects the whole
load. Discovered certificate directories are supplementary: entry failures
there are tolerated so one bad file cannot veto an otherwise valid store.
An empty aggregate store still fails closed.

Change detection compares path, modification time, and length plus, on
Unix, device, inode, and change time. The inode and change time close two
gaps in mtime/length comparison: atomic replacement (`rename` over the
bundle path) and symlink retargeting that preserve both, including
modification times forged with `utimensat` (change time cannot be forged).
For symlinks the link itself is fingerprinted, so retargeting is detected
even when the new target matches in size and mtime. Non-Unix platforms keep
the portable mtime/length comparison; that limitation is documented here
rather than papered over.

## Trust freshness

On a full handshake that invokes certificate verification, the PEM verifier
stats the selected store and reloads changed files. A failed reload fails
verification. There is no background polling thread. macOS native evaluation
consults the OS when verification runs instead of maintaining a PEM snapshot.

Managed system-trust configurations disable TLS 1.2 and TLS 1.3 session
resumption, including configurations with a client identity. Every new
connection runs certificate verification against current trust. Established
pooled connections keep serving. Configurations with public-key pins or
disabled verification also disable resumption. Explicit-root configurations
without pins and caller-supplied Rustls configurations retain the caller's
resumption policy.

`Client::new()` and `Connector::new()` load lazily so their constructors
stay infallible: the first handshake reports an unusable store as a TLS
error. `ClientTlsConfigBuilder::build()` loads eagerly and returns the
failure instead, which is the fail-fast path for callers that need it.

## Custom trust

The async and blocking client configuration builders start with system
trust. Callers can:

- Replace the store with `root_certificates(...)`. Replacement never merges
  with system roots.
- Snapshot system trust plus one anchor with `add_root_certificate(...)`.
  The snapshot is taken by that call while system trust is selected, before
  `build()`; later system changes do not affect it.
- Replace the whole Rustls configuration with
  `Builder::tls_config(...)` or `ConnectorBuilder::tls_config(...)`,
  including a private verifier. Custom configurations remain the caller's
  responsibility.
- Select an explicit provider with `with_provider(...)` or
  `Connector::with_tls_provider(...)` while keeping system trust. Neither
  installs nor reads Rustls' process-global provider.

`Protocol::Http1Only` restricts the client builder's ALPN to HTTP/1.1,
including a caller-built TLS configuration. `Protocol::Http2Only` requires h2
from the configured offerings rather than replacing them. Selecting
`Protocol::Auto` removes the HTTP/1.1 restriction; other custom ALPN
offerings remain explicit caller policy.

## Explicit roots, identities, and pinning

`h12tiny-tls-system` owns the generic file-backed TLS policy shared by both
clients, so callers do not parse PEM or write custom verifiers:

- `root_store_from_pem_file(path)` and `root_store_from_pem_directory(path)`
  load explicit CA roots. Every path must be a regular file (symlinks and
  non-regular files are rejected) containing only PEM `CERTIFICATE` blocks
  that parse as trust anchors; unreadable, empty, malformed, or
  non-certificate input fails closed. System roots are never consulted or
  merged. `SystemClientConfigBuilder` and both client TLS
  builders expose `root_certificates_from_pem_file` and
  `root_certificates_from_pem_directory`.
- `client_identity_from_pem_files(certificate_chain, private_key)` loads a
  PEM certificate chain and exactly one PKCS#8, PKCS#1 RSA, or SEC1 EC private
  key. `private_key` defaults to the certificate file for combined PEM files.
  Encrypted, missing, malformed, or ambiguous material fails closed. Both
  client TLS builders expose `client_auth_from_pem_files`.
- `SpkiPin` represents a SHA-256 SubjectPublicKeyInfo pin. It can be built
  from a raw digest, from one strict `sha256//<base64>` value whose decoded
  digest is 32 bytes, from SubjectPublicKeyInfo DER, or from a public-key file
  containing a PEM `PUBLIC KEY`, `RSA PUBLIC KEY`, or `CERTIFICATE` block, or
  DER SubjectPublicKeyInfo. `certificate_spki_sha256` computes the digest of a
  certificate leaf. A pin list is an any-of set: `pinned_public_keys(...)` on
  the builders fails closed on an empty list, verifies pins after chain
  validation when verification is on, verifies pins alone when verification is
  off, and disables session resumption so every new connection checks the
  presented key. A mismatch fails the handshake with
  `PIN_MISMATCH_MESSAGE`; `is_pin_mismatch` classifies the Rustls error and the
  blocking client reports `ErrorKind::Pin`.
- `danger_no_certificate_verification()` is the explicit dangerous opt-in for
  callers that must turn certificate chain and hostname verification off. It
  still uses the provider's TLS signature checks, still enforces configured
  pins, never consults system or explicit roots, and disables session
  resumption. `ClientTrustSource::VerificationDisabled` reports it from
  `build_with_trust_source()`.

HTTPS SNI, certificate hostname verification, and IP-literal SAN verification
use the request URI host, never a caller-supplied `Host` header.

## Distrusted intermediates

Removing a root does not reject an intermediate that chains to another trusted
anchor. The workspace requires `rustls-webpki 0.103.16` or later, whose verifier
rejects the distrusted intermediate public keys covered by the
[system-trust fixtures](../../crates/h12tiny/tests/support/tls_system.rs). Host-store updates
and verifier updates remain separate requirements.

## Server side

Server applications provide their own Rustls server configuration and
`TlsAcceptor`; advertise only `http/1.1`, because the server does not serve
HTTP/2 and refuses a connection that negotiates `h2`.
Select a crypto provider per Rustls configuration. h12tiny does not install or
consult a process-global provider.

Rustls certificate validation remains part of the TLS stack.
See [dependency policy](architecture.md#dependency-constraints).
