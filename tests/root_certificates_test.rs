//! `yoagent::tls::add_root_certificates`: every HTTPS client the crate
//! builds also trusts the certificates a host adds (#475).
//!
//! An HTTPS server signed by a CA made here stands in for a server behind a
//! private CA, and — on Linux, where `SSL_CERT_FILE` naming an empty file
//! empties the store — for any server reached from a machine without CA
//! certificates: no client can be built there at all, which is what stopped
//! agents in slim container images. The server answers every request with a 401, so "the
//! TLS handshake passed" reads as an HTTP error and "it did not" as anything
//! else.
//!
//! Covered: the providers, the price fetch, MCP, a decision model and the
//! OpenAPI spec fetch (not an OpenAPI tool's own call client, built the same
//! way).
//!
//! Its own binary with one test: the certificates and `SSL_CERT_FILE` are
//! process-wide.

use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio_rustls::rustls;
use tokio_util::sync::CancellationToken;
use yoagent::mcp::McpClient;
use yoagent::provider::{
    AnthropicProvider, ModelConfig, OpenAiCompatProvider, PriceSource, PriceTable, ProviderError,
    StreamConfig, StreamProvider,
};
use yoagent::tls::add_root_certificates;
use yoagent::Message;

/// A CA certificate (PEM) and an HTTPS server on 127.0.0.1 whose certificate
/// it signed. Returns the PEM and the server's base URL.
async fn https_server() -> (String, String) {
    use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};

    let ca_key = KeyPair::generate().unwrap();
    let mut ca = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca_pem = ca.self_signed(&ca_key).unwrap().pem();

    let key = KeyPair::generate().unwrap();
    let leaf = CertificateParams::new(vec!["127.0.0.1".to_string()])
        .unwrap()
        .signed_by(&key, &Issuer::new(ca, ca_key))
        .unwrap();

    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![leaf.der().clone()],
            rustls::pki_types::PrivateKeyDer::try_from(key.serialize_der()).unwrap(),
        )
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!(
        "https://127.0.0.1:{}",
        listener.local_addr().unwrap().port()
    );

    tokio::spawn(async move {
        loop {
            let Ok((socket, _)) = listener.accept().await else {
                return;
            };
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                // A client that does not trust the CA ends the handshake.
                let Ok(mut stream) = acceptor.accept(socket).await else {
                    return;
                };
                // The whole request before answering: closing on unread
                // bytes could reset the connection under the client.
                let mut request = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let Ok(n) = stream.read(&mut chunk).await else {
                        return;
                    };
                    request.extend_from_slice(&chunk[..n]);
                    if n == 0 || whole_request(&request) {
                        break;
                    }
                }
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 401 Unauthorized\r\ncontent-type: application/json\r\n\
                          content-length: 2\r\nconnection: close\r\n\r\n{}",
                    )
                    .await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (ca_pem, base)
}

/// Whether `request` holds its head and the body its `content-length` names.
fn whole_request(request: &[u8]) -> bool {
    let Some(head_end) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
        return false;
    };
    let head = String::from_utf8_lossy(&request[..head_end]).to_ascii_lowercase();
    let body = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .and_then(|n| n.trim().parse::<usize>().ok())
        .unwrap_or(0);
    request.len() >= head_end + 4 + body
}

async fn send(provider: &dyn StreamProvider, mut config: ModelConfig, base: &str) -> ProviderError {
    config.base_url = base.into();
    let mut stream = StreamConfig::new(config.id.clone(), "key");
    stream.messages = vec![Message::user("say ok")];
    stream.model_config = Some(config);
    let (tx, _rx) = mpsc::unbounded_channel();
    provider
        .stream(stream, tx, CancellationToken::new())
        .await
        .expect_err("the server answers 401")
}

async fn provider_errors(base: &str) -> [ProviderError; 2] {
    [
        send(
            &AnthropicProvider,
            ModelConfig::anthropic("claude-x", "x"),
            base,
        )
        .await,
        send(
            &OpenAiCompatProvider,
            ModelConfig::openai("gpt-x", "x"),
            base,
        )
        .await,
    ]
}

#[tokio::test]
async fn added_root_certificates_are_trusted_by_every_client() {
    let dir = tempfile::TempDir::new().unwrap();
    let empty = dir.path().join("empty.pem");
    std::fs::write(&empty, "").unwrap();
    // SAFETY: this binary has one test, and nothing else reads the
    // environment while it runs.
    unsafe {
        std::env::set_var("SSL_CERT_FILE", &empty);
        std::env::remove_var("SSL_CERT_DIR");
    }
    let (ca_pem, base) = https_server().await;
    // A second server under another CA, which plays the system's store later.
    let (system_pem, system_base) = https_server().await;

    // Before: the server's CA is unknown. On Linux, with the system's store
    // empty, the client cannot even be built, and the error names the fix.
    for err in provider_errors(&base).await {
        if cfg!(target_os = "linux") {
            assert!(
                matches!(&err, ProviderError::Other(m)
                    if m.contains("No CA certificates") && m.contains("add_root_certificates")),
                "{err:?}"
            );
        } else {
            assert!(matches!(&err, ProviderError::Network(_)), "{err:?}");
        }
    }

    // Input that holds no usable certificate adds nothing, and its text is
    // not quoted back.
    let none = add_root_certificates(b"not a certificate").unwrap_err();
    assert!(none.to_string().contains("no certificate found"), "{none}");
    assert!(add_root_certificates(b"").is_err());
    let junk = b"-----BEGIN CERTIFICATE-----\naGVsbG8gd29ybGQ=\n-----END CERTIFICATE-----\n";
    let unusable = add_root_certificates(junk).unwrap_err();
    assert!(
        unusable.to_string().contains("cannot be used as a root"),
        "{unusable}"
    );
    assert!(!unusable.to_string().contains("aGVsbG8"), "{unusable}");
    // One bad block refuses the whole text, the good certificate included.
    let mixed = format!("{ca_pem}{}", String::from_utf8_lossy(junk));
    assert!(add_root_certificates(mixed.as_bytes()).is_err());
    // So does a block that is not a plain certificate: the PEM reader would
    // skip a private key or OpenSSL's trusted form without a word.
    for label in ["PRIVATE KEY", "TRUSTED CERTIFICATE"] {
        let with_other =
            format!("{ca_pem}-----BEGIN {label}-----\nc2VjcmV0IGtleQ==\n-----END {label}-----\n");
        let refused = add_root_certificates(with_other.as_bytes()).unwrap_err();
        assert!(
            refused.to_string().contains("other than `CERTIFICATE`"),
            "{refused}"
        );
        assert!(!refused.to_string().contains("c2VjcmV0"), "{refused}");
    }
    for err in provider_errors(&base).await {
        assert!(!matches!(&err, ProviderError::Auth(_)), "{err:?}");
    }

    assert_eq!(add_root_certificates(ca_pem.as_bytes()).unwrap(), 1);
    // The same bytes again: still one certificate, nothing changes.
    assert_eq!(add_root_certificates(ca_pem.as_bytes()).unwrap(), 1);

    // After: the handshake passes, so each client gets the server's 401.
    for err in provider_errors(&base).await {
        assert!(matches!(&err, ProviderError::Auth(_)), "{err:?}");
    }

    // "In addition to" the system's store, not in its place: with the other
    // CA as the store, both servers are reached. Linux only: elsewhere the
    // store is the OS's own, which a test cannot add to.
    if cfg!(target_os = "linux") {
        for err in provider_errors(&system_base).await {
            assert!(matches!(&err, ProviderError::Network(_)), "{err:?}");
        }
        let store = dir.path().join("system.pem");
        std::fs::write(&store, &system_pem).unwrap();
        // SAFETY: as above.
        unsafe { std::env::set_var("SSL_CERT_FILE", &store) };
        for base in [&system_base, &base] {
            for err in provider_errors(base).await {
                assert!(matches!(&err, ProviderError::Auth(_)), "{err:?}");
            }
        }
        unsafe { std::env::set_var("SSL_CERT_FILE", &empty) };
    }

    let prices = PriceTable::fetch(&PriceSource::Url(format!("{base}/prices.json")))
        .await
        .unwrap_err();
    assert!(prices.to_string().contains("401"), "{prices}");

    let mcp = McpClient::connect_http(&format!("{base}/mcp"))
        .await
        .err()
        .expect("the server answers 401");
    assert_eq!(mcp.http_status(), Some(401), "{mcp}");

    #[cfg(feature = "decision")]
    {
        use yoagent::decision::{DecisionError, DecisionModel, Question};
        let err = DecisionModel::local(&base)
            .evaluate(
                serde_json::json!({"x": 1}),
                vec![("q".into(), Question::noul("is x one?"))],
            )
            .await
            .unwrap_err();
        assert!(
            matches!(&err, DecisionError::Http { status: 401, .. }),
            "{err:?}"
        );
    }

    #[cfg(feature = "openapi")]
    {
        use yoagent::openapi::{OpenApiConfig, OpenApiToolAdapter, OperationFilter};
        // Fetching a spec: the 401's body (`{}`) is read as the spec, so the
        // failure is a parse error, not a connection one.
        let fetched = OpenApiToolAdapter::from_url(
            &format!("{base}/openapi.json"),
            OpenApiConfig::default(),
            &OperationFilter::All,
        )
        .await;
        let Err(err) = fetched else {
            panic!("`{{}}` is no spec");
        };
        assert!(
            !matches!(
                &err,
                yoagent::openapi::OpenApiError::HttpError(_)
                    | yoagent::openapi::OpenApiError::IoError(_)
            ),
            "{err:?}"
        );
    }
}
