# h12tiny-tls-system

Operating-system certificate trust for h12tiny HTTPS clients. The default
verifier loads the host trust store and refreshes it when the store changes.
Explicit root stores and caller-provided verifiers stay under caller control and
are never merged with system trust. Managed system-trust configurations disable
session resumption so every new connection checks current trust.

The crate also owns generic TLS file policy: explicit PEM CA file and
CA-directory loaders, PEM client certificate and key loaders, SHA-256
SubjectPublicKeyInfo public-key pinning, and an explicit dangerous
no-verification mode. File-backed loaders fail closed. Managed system trust,
configured pins, and disabled verification disable session resumption;
explicit root stores keep the caller's resumption policy unless pins are
configured.

See the [TLS guide](../../docs/h12tiny/tls.md).
