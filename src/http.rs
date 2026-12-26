//! An HTTP client that follows yoagent's own rules, for crates that send
//! requests on an agent's behalf (a plugin host, a custom transport).
//!
//! Every client yoagent builds for itself trusts the certificates added
//! with [`tls::add_root_certificates`](crate::tls), follows a redirect only
//! within the origin first asked, and keeps the credentials it was
//! configured with out of errors and logs. [`client`] and [`Secrets`] give a
//! crate outside yoagent the same three, so a host sets them up once.
//!
//! [`reqwest`] is re-exported: a crate using [`client`] names the client's
//! types through `yoagent::http::reqwest`, and so always the version yoagent
//! was built with. A new major version of `reqwest` is therefore a breaking
//! change of yoagent.

pub use reqwest;

/// Why [`client`] built no client. Its text says what usually fixes it.
#[derive(Debug, Clone)]
pub struct ClientError {
    message: String,
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ClientError {}

/// A new HTTP client built the way yoagent builds its own:
///
/// - it trusts the system's certificates plus those added with
///   [`tls::add_root_certificates`](crate::tls) so far (certificates added
///   later reach only clients built later);
/// - it follows a redirect only to the origin first asked (scheme, host and
///   port), up to 10 times. A redirect elsewhere fails the request, so its
///   headers and body do not go to another host; [`refused_redirect`] reads
///   why from the error.
///
/// On wasm32 the host's `fetch` does TLS and follows redirects itself, so
/// neither applies there. Without the `native` feature a native build has
/// no TLS at all.
pub fn client() -> Result<reqwest::Client, ClientError> {
    let builder = crate::tls::with_added_roots(reqwest::Client::builder());
    #[cfg(not(target_arch = "wasm32"))]
    let builder = builder.redirect(crate::provider::same_origin_redirects(
        "refused, so the request and its credentials do not go there",
    ));
    builder.build().map_err(|e| ClientError {
        message: crate::provider::client_build_error_text(&e),
    })
}

/// Why a request sent with a [`client`] failed, when the reason is a
/// redirect it refused: text naming the two origins, never the rest of
/// either URL. `None` for any other failure.
///
/// A refused redirect is not worth retrying: the server would answer the
/// same.
#[cfg(not(target_arch = "wasm32"))]
pub fn refused_redirect(error: &reqwest::Error) -> Option<String> {
    use std::error::Error;
    let mut cause = error.source();
    while let Some(e) = cause {
        if let Some(refused) = e.downcast_ref::<crate::provider::RedirectRefused>() {
            return Some(refused.to_string());
        }
        cause = e.source();
    }
    None
}

/// The secret values of one connection — pieces of its URL, credentials it
/// sends — and a way to take them out of text before it reaches an error or
/// a log.
///
/// A server often quotes the request back: `Cannot POST /hooks/<key>`, an
/// echoed header. [`redact`](Self::redact) replaces each configured value
/// with `[redacted]`. Only values given here are replaced, never a pattern
/// (such as "whatever follows `Bearer`"), and nothing shorter than 8
/// characters: a placeholder key (`x`, `test`) would otherwise rewrite
/// ordinary words in every error.
#[derive(Default, Clone)]
pub struct Secrets(crate::secrets::UrlSecrets);

impl Secrets {
    /// No secrets: [`redact`](Self::redact) returns its text unchanged.
    pub fn new() -> Self {
        Self::default()
    }

    /// The parts of `url` that may be a key — its path, query and userinfo:
    /// every piece of 8 or more characters (a path segment, a query pair or
    /// value, the user name, the password; as written and percent-decoded),
    /// and the whole path or query around one. A URL that does not parse
    /// gives no secrets.
    pub fn of_url(url: &str) -> Self {
        Self(crate::secrets::UrlSecrets::of(url))
    }

    /// These secrets plus `values`: each whole value and, when it has the
    /// form `<scheme> <credential>` (`Bearer abc…`), the credential alone.
    /// Values shorter than 8 characters are left out.
    pub fn with_values<'a>(&self, values: impl IntoIterator<Item = &'a str>) -> Self {
        Self(self.0.with_values(values))
    }

    /// `text` with every secret replaced by `[redacted]`, longest first.
    pub fn redact(&self, text: &str) -> String {
        self.0.scrub(text)
    }
}

/// Never prints the values.
impl std::fmt::Debug for Secrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Secrets({} values)", self.0 .0.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_replace_configured_values_only() {
        let secrets =
            Secrets::of_url("https://user:hunter2hunter2@example.com/hooks/k-0123456789?m=1")
                .with_values(["Bearer tok-abcdefgh", "short"]);
        let text = "POST /hooks/k-0123456789 by hunter2hunter2 with tok-abcdefgh failed; short m=1";
        assert_eq!(
            secrets.redact(text),
            "POST [redacted] by [redacted] with [redacted] failed; short m=1"
        );
        assert_eq!(Secrets::new().redact(text), text);
        assert!(!format!("{secrets:?}").contains("hunter2"));
    }

    #[cfg(feature = "native")]
    #[test]
    fn a_client_is_built() {
        client().expect("a client with the system's certificates");
    }
}
