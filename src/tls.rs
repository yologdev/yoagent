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

/// The certificates added so far, and a SHA-256 of each text they came from
/// (so the same text added twice is kept once; the text itself is not kept).
#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
struct Added {
    certificates: Vec<reqwest::Certificate>,
    sources: Vec<[u8; 32]>,
}

#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
static ADDED: RwLock<Added> = RwLock::new(Added {
    certificates: Vec::new(),
    sources: Vec::new(),
});

/// Why [`add_root_certificates`] added nothing. Its text never quotes the
/// input.
#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
#[cfg_attr(docsrs, doc(cfg(feature = "native")))]
#[derive(Debug, Clone)]
pub struct RootCertificatesError {
    message: String,
}

#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
impl std::fmt::Display for RootCertificatesError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
impl std::error::Error for RootCertificatesError {}

/// Trust the CA certificates in `pem` (one or more `-----BEGIN
/// CERTIFICATE-----` blocks, e.g. the contents of a `ca-certificates.crt`),
/// **in addition to** the system's store, in every HTTPS client yoagent
/// builds from now on. Returns how many certificates `pem` holds.
///
/// Process-wide, and meant to be called once at startup, before building
/// decision models, MCP HTTP clients or OpenAPI tools: those keep the client
/// they were built with, while provider requests pick the certificates up at
/// their next request. Adding the same bytes again changes nothing (and
/// returns the same count). There is no way to remove a certificate, and
/// none to stop trusting the system's store.
///
/// With certificates added, an empty system store is no longer an error: on
/// Linux a client could not be built there, and now trusts the added ones
/// alone.
///
/// Every certificate given becomes a trust anchor, whether or not it is
/// marked as a CA: pass only certificates you mean to trust. All or nothing:
/// text with no certificate in it, with a certificate that does not parse,
/// or with any other PEM block (a private key pasted along, or OpenSSL's
/// `TRUSTED CERTIFICATE`) is an error and adds nothing. The check is the
/// platform's own: where it cannot take extra roots at all (Android), every
/// call is an error.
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
    // The PEM reader skips blocks that are not certificates. A key in the
    // text is more likely a mistake than something to ignore: refuse it.
    if has_other_blocks(pem) {
        return Err(error(
            "the text holds a PEM block other than `CERTIFICATE` (a private key, a \
             `TRUSTED CERTIFICATE`, a CRL); pass plain certificates only"
                .into(),
        ));
    }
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
    // A certificate that does not parse would fail every client built
    // afterwards. Building one that trusts only these finds it now, whatever
    // the system's store holds.
    let unusable = |e: reqwest::Error| {
        error(format!(
            "a certificate cannot be used as a root ({})",
            crate::provider::with_causes(&e)
        ))
    };
    reqwest::Client::builder()
        .tls_certs_only(certificates.clone())
        .build()
        .map_err(unusable)?;

    let count = certificates.len();
    let digest: [u8; 32] = {
        use sha2::Digest;
        sha2::Sha256::digest(pem).into()
    };
    let mut added = ADDED.write().unwrap_or_else(|e| e.into_inner());
    if added.sources.contains(&digest) {
        return Ok(count);
    }
    // Then the way later clients will be built (beside the system's store,
    // through the platform's verifier, which on macOS and Windows parses
    // certificates itself), when that is possible at all: with the new ones
    // left out, a failure is not theirs (an empty store on Linux).
    let merged = |certificates: Vec<reqwest::Certificate>| {
        reqwest::Client::builder()
            .tls_certs_merge(certificates)
            .build()
    };
    let mut all = added.certificates.clone();
    all.extend(certificates.iter().cloned());
    if let Err(e) = merged(all) {
        if added.certificates.is_empty() || merged(added.certificates.clone()).is_ok() {
            return Err(unusable(e));
        }
    }
    added.certificates.extend(certificates);
    added.sources.push(digest);
    tracing::info!(
        added = count,
        total = added.certificates.len(),
        "HTTPS clients now also trust root certificates added by the host"
    );
    Ok(count)
}

/// Whether `pem` holds a `-----BEGIN …-----` line for anything but a
/// certificate.
#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
fn has_other_blocks(pem: &[u8]) -> bool {
    pem.split(|b| *b == b'\n').any(|line| {
        let line = line.trim_ascii();
        line.strip_prefix(b"-----BEGIN ")
            .and_then(|rest| rest.strip_suffix(b"-----"))
            .is_some_and(|label| label != b"CERTIFICATE")
    })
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

#[cfg(all(test, feature = "native", not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    #[test]
    fn only_certificate_blocks_are_accepted() {
        assert!(!has_other_blocks(b""));
        assert!(!has_other_blocks(
            b"# roots\n-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n"
        ));
        assert!(!has_other_blocks(
            b"  -----BEGIN CERTIFICATE-----\r\nAAAA\r\n"
        ));
        for label in ["PRIVATE KEY", "RSA PRIVATE KEY", "X509 CRL", ""] {
            let text = format!(
                "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n\
                 -----BEGIN {label}-----\nAAAA\n-----END {label}-----\n"
            );
            assert!(has_other_blocks(text.as_bytes()), "{label}");
        }
    }
}
