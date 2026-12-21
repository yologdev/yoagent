//! Credentials a request carries, replaced before a server's text reaches an
//! error or a log: shared by the MCP HTTP transport and the providers.
//!
//! Only values this process was configured with are replaced — a URL's
//! pieces, an API key, a credential header's value — never a pattern such as
//! "whatever follows `Bearer`", and nothing shorter than
//! [`UrlSecrets::MIN_PIECE`] characters: a placeholder key (`x`, `test`,
//! `EMPTY`) would otherwise rewrite ordinary words in every error.

/// The secret values of one request or connection — pieces of its URL, its
/// key, its credential headers' values — longest first, so a whole value is
/// replaced before a piece of it. Named for its first use (MCP's URL); the
/// providers build it from [`of_provider_url`](Self::of_provider_url) and
/// [`with_values`](Self::with_values).
#[derive(Default, Clone)]
pub(crate) struct UrlSecrets(pub(crate) Vec<String>);

impl UrlSecrets {
    pub(crate) const MIN_PIECE: usize = 8;

    /// The parts of an MCP server's URL that may be a key — its path, query
    /// and userinfo: every piece of 8 or more characters (a segment, a query
    /// pair or value, the user name, the password; raw and percent-decoded),
    /// and the whole path or query around one — so a server's body quoted
    /// into an error (`Cannot POST /mcp/<key>`, an echoed `api_key=…`) and a
    /// JSON-RPC error's `message` (not its `data`) have them replaced first.
    /// Built from the URL as sent (trailing `/` trimmed).
    pub(crate) fn of(url: &str) -> Self {
        let Ok(url) = reqwest::Url::parse(url) else {
            return Self::default();
        };
        let mut all = Vec::new();
        // A part's pieces worth hiding, raw and decoded; the whole part goes
        // with them only when it has one, so a key-free `/mcp` stays readable.
        let mut part = |whole: &str, pieces: Vec<String>| {
            let pieces: Vec<String> = pieces
                .iter()
                .flat_map(|p| [p.clone(), percent_decoded(p)])
                .filter(|p| p.chars().count() >= Self::MIN_PIECE)
                .collect();
            if !pieces.is_empty() {
                all.push(whole.to_owned());
                all.extend(pieces);
            }
        };
        part(
            url.path(),
            url.path().split('/').map(str::to_owned).collect(),
        );
        if let Some(query) = url.query() {
            let mut pieces = Vec::new();
            for pair in query.split('&') {
                pieces.push(pair.to_owned());
                if let Some((_, value)) = pair.split_once('=') {
                    pieces.push(value.to_owned());
                }
            }
            pieces.extend(url.query_pairs().map(|(_, value)| value.into_owned()));
            part(query, pieces);
        }
        part(url.username(), vec![url.username().to_owned()]);
        if let Some(password) = url.password() {
            part(password, vec![password.to_owned()]);
        }
        all.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        all.dedup();
        Self(all)
    }

    /// The credentials in a provider's base URL: its userinfo, and the value
    /// of each query parameter whose name is a credential's
    /// ([`is_provider_credential_name`]: `?api_key=…`, `?token=…`) — eight
    /// characters or more; raw, percent-decoded and form-decoded (`+` as a
    /// space), since a server may echo any of them. Never a path segment or
    /// another parameter: a provider URL's path is ordinary words
    /// (`deployments`, a project id, a region) that its errors quote back,
    /// and `api-version=2024-10-21` is no secret.
    pub(crate) fn of_provider_url(url: &str) -> Self {
        let Ok(url) = reqwest::Url::parse(url) else {
            return Self::default();
        };
        let mut pieces: Vec<String> = Vec::new();
        if let Some(query) = url.query() {
            for pair in query.split('&') {
                if let Some((name, value)) = pair.split_once('=') {
                    if is_provider_credential_name(&percent_decoded(name)) {
                        pieces.push(value.to_owned());
                        pieces.push(percent_decoded(value));
                    }
                }
            }
            pieces.extend(
                url.query_pairs()
                    .filter(|(name, _)| is_provider_credential_name(name))
                    .map(|(_, value)| value.into_owned()),
            );
        }
        for part in [Some(url.username()), url.password()].into_iter().flatten() {
            pieces.push(part.to_owned());
            pieces.push(percent_decoded(part));
        }
        pieces.retain(|piece| piece.chars().count() >= Self::MIN_PIECE);
        pieces.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        pieces.dedup();
        Self(pieces)
    }

    /// These secrets plus `values` (credentials the caller set or an
    /// MCP `AuthorizationSource` handed out): each whole value and, after an
    /// auth scheme (`Bearer xyz`), its credential — pieces of 8 or more
    /// characters, longest first.
    pub(crate) fn with_values<'a>(&self, values: impl IntoIterator<Item = &'a str>) -> Self {
        let mut all = self.0.clone();
        for value in values {
            let credential = value.split_once(' ').map(|(_, c)| c.trim());
            for piece in [Some(value.trim()), credential].into_iter().flatten() {
                if piece.chars().count() >= Self::MIN_PIECE {
                    all.push(piece.to_owned());
                }
            }
        }
        all.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        all.dedup();
        Self(all)
    }

    /// `text` with every secret replaced.
    pub(crate) fn scrub(&self, text: &str) -> String {
        let mut text = text.to_owned();
        for secret in &self.0 {
            if text.contains(secret.as_str()) {
                text = text.replace(secret.as_str(), "[redacted]");
            }
        }
        text
    }

    /// `body`, trimmed and scrubbed, cut to 200 characters.
    pub(crate) fn excerpt(&self, body: &str) -> String {
        self.scrub(body.trim()).chars().take(200).collect()
    }
}

/// `raw` with its `%XX` escapes decoded (lossy UTF-8); a malformed escape is
/// kept as written.
pub(crate) fn percent_decoded(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        match (
            bytes[i],
            bytes.get(i + 1).copied().and_then(hex),
            bytes.get(i + 2).copied().and_then(hex),
        ) {
            (b'%', Some(hi), Some(lo)) => {
                out.push((hi * 16 + lo) as u8);
                i += 3;
            }
            (b, _, _) => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Whether a caller's header `name` carries a credential, so its value is
/// redacted: `authorization`, `proxy-authorization`, `cookie`, and any name
/// with `key`, `token`, `secret`, `auth` or `session` in it. A `User-Agent`
/// stays readable.
pub(crate) fn is_credential_header(name: &reqwest::header::HeaderName) -> bool {
    is_credential_header_name(name.as_str())
}

/// [`is_credential_header`] for a name as text, in any case.
fn is_credential_header_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    let name = name.as_str();
    matches!(name, "authorization" | "proxy-authorization" | "cookie")
        || ["key", "token", "secret", "auth", "session"]
            .iter()
            .any(|part| name.contains(part))
}

/// Whether a provider request's header or query parameter `name` carries a
/// credential: `authorization`, `proxy-authorization`, `cookie`, or a name
/// whose last word (split at `-` and `_`) is `key`, `apikey`, `token`,
/// `secret`, `auth`, `authorization`, `password`, `credential(s)` or
/// `signature` — `x-api-key`, `x-goog-api-key`, `x-amz-security-token`,
/// `cf-aig-authorization`, `api_key`.
///
/// Unlike [`is_credential_header`], which matches its words (`key`, `token`,
/// `secret`, `auth`, `session`) anywhere in the name, this looks at the last
/// word only, from a longer list without `session`: MCP's caller sets few
/// headers, while a gateway's routing headers (`x-portkey-provider:
/// anthropic`, a session name) carry ordinary words that an error must be
/// able to quote.
pub(crate) fn is_provider_credential_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    if matches!(
        name.as_str(),
        "authorization" | "proxy-authorization" | "cookie"
    ) {
        return true;
    }
    let last = name.rsplit(['-', '_']).next().unwrap_or("");
    matches!(
        last,
        "key"
            | "apikey"
            | "token"
            | "secret"
            | "auth"
            | "authorization"
            | "password"
            | "credential"
            | "credentials"
            | "signature"
    )
}
