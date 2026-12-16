//! Root certificates a host adds to the ones the system trusts.
//!
//! yoagent builds its own HTTPS clients (providers, decision backends, the
//! MCP HTTP transport, OpenAPI tools, the price fetch), and each trusts the
//! operating system's certificate store. Two kinds of host need more than
//! that: one running where the store is empty (a slim container image
//! without `ca-certificates`), where on Linux no client can be built at all,
//! and one reaching a server signed by a private CA.
//! [`add_root_certificates`] covers both, for every client built after it.
//!
//! yoagent ships no certificates of its own: which roots to trust is the
//! host's choice.

#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
use std::sync::RwLock;

/// The certificates added so far, and the PEM texts they came from (so the
/// same text added twice is kept once).
#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
struct Added {
    certificates: Vec<reqwest::Certificate>,
    sources: Vec<Vec<u8>>,
}

#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
static ADDED: RwLock<Added> = RwLock::new(Added {
    certificates: Vec::new(),
    sources: Vec::new(),
});

/// Why [`add_root_certificates`] added nothing. Its text never quotes the
/// input.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RootCertificatesError {
    message: String,
}

impl std::fmt::Display for RootCertificatesError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RootCertificatesError {}

/// Trust the CA certificates in `pem` (one or more `-----BEGIN
/// CERTIFICATE-----` blocks, e.g. the contents of a `ca-certificates.crt`),
/// **in addition to** the system's store, in every HTTPS client yoagent
/// builds from now on. Returns how many certificates `pem` holds.
///
/// Process-wide, and meant to be called once at startup, before building
/// agents: provider requests pick the certificates up at their next request,
/// while a decision backend, an MCP HTTP transport or an OpenAPI tool keeps
/// the client it was built with. Adding the same bytes again changes nothing.
/// There is no way to remove a certificate, and none to stop trusting the
/// system's store.
///
/// With certificates added, an empty system store is no longer an error: on
/// Linux a client could not be built there, and now trusts the added ones
/// alone.
///
/// Nothing is added unless every block is a certificate usable as a root:
/// text with no certificate in it, or one that does not parse, is an error.
///
/// ```no_run
/// let pem = std::fs::read("/etc/my-app/roots.pem")?;
/// let added = yoagent::tls::add_root_certificates(&pem)?;
/// println!("trusting {added} more root certificates");
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
#[cfg_attr(docsrs, doc(cfg(feature = "native")))]
pub fn add_root_certificates(pem: &[u8]) -> Result<usize, RootCertificatesError> {
    let error = |message: String| RootCertificatesError { message };
    let certificates = reqwest::Certificate::from_pem_bundle(pem).map_err(|e| {
        error(format!(
            "the root certificates are not valid PEM ({})",
            crate::provider::with_causes(&e)
        ))
    })?;
    if certificates.is_empty() {
        return Err(error(
            "no certificate found: expected PEM text with at least one \
             `-----BEGIN CERTIFICATE-----` block"
                .into(),
        ));
    }
    // A block that is PEM but not a usable root would fail every client
    // built afterwards. Building one that trusts only these finds it now,
    // whatever the system's store holds.
    reqwest::Client::builder()
        .tls_certs_only(certificates.clone())
        .build()
        .map_err(|e| {
            error(format!(
                "a certificate cannot be used as a root ({})",
                crate::provider::with_causes(&e)
            ))
        })?;

    let count = certificates.len();
    let mut added = ADDED.write().unwrap_or_else(|e| e.into_inner());
    if added.sources.iter().any(|source| source == pem) {
        return Ok(count);
    }
    added.certificates.extend(certificates);
    added.sources.push(pem.to_vec());
    tracing::info!(
        added = count,
        total = added.certificates.len(),
        "HTTPS clients now also trust root certificates added by the host"
    );
    Ok(count)
}

/// `builder`, also trusting the certificates added by
/// [`add_root_certificates`]. Every HTTPS client the crate builds goes
/// through this. A no-op without the `native` feature (no TLS in that build)
/// and on wasm32 (the host's `fetch` does TLS).
pub(crate) fn with_added_roots(builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    #[cfg(all(feature = "native", not(target_arch = "wasm32")))]
    {
        let added = ADDED.read().unwrap_or_else(|e| e.into_inner());
        if !added.certificates.is_empty() {
            return builder.tls_certs_merge(added.certificates.clone());
        }
    }
    builder
}
