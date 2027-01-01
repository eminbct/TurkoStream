//! The one door a source has to pass to be shown to other people.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use serde::{Deserialize, Serialize};
use url::{Host, Url};

const MAX_URL: usize = 4096;
const MAX_TEXT: usize = 512;

/// Words that mean a key, wherever they stand in an address.
const KEYS: &[&str] = &[
    "token=", "api_key=", "apikey=", "api-key=", "key=", "auth=", "jwt=", "secret=", "password=", "passwd=", "pass=", "pwd=", "session=", "authorization", "bearer", "cookie",
];
/// Services that act for one paying account. An address there is that
/// person's own, and opening it from several places can get them banned.
const ACCOUNTS: &[&str] = &["tb-cdn", "torbox", "debrid", "premiumize", "offcloud", "easynews", "putio", "put.io"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Refused {
    #[error("Birlikte İzle yalnızca açık kaynak (.cs3 / ücretsiz Stremio) kaynaklarda çalışır.")]
    Private,
    #[error("Bağlantı bir erişim anahtarı içeriyor.")]
    Key,
    #[error("Bağlantı yalnızca bu bilgisayarda ya da yerel ağda açılır.")]
    Local,
    #[error("Bağlantı paylaşılabilir bir adres değil.")]
    Address,
}

/// What the player has open, as the application knows it.
#[derive(Clone, Copy, Default)]
pub struct Offer<'a> {
    pub url: &'a str,
    pub headers: &'a [(String, String)],
    /// The address came from the user's own account or a keyed addon.
    pub private: bool,
    /// Name of the `.cs3` provider it was found with.
    pub provider: Option<&'a str>,
    /// The title's page at that provider.
    pub page: Option<&'a str>,
}

/// A source anyone may open. The only ways to make one are the checks below;
/// one that arrives over the network goes through the same.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Raw")]
pub struct SharedPublicSource {
    provider: Option<String>,
    page: Option<String>,
    url: Option<String>,
    referer: Option<String>,
    user_agent: Option<String>,
}

#[derive(Deserialize)]
struct Raw {
    provider: Option<String>,
    page: Option<String>,
    url: Option<String>,
    referer: Option<String>,
    user_agent: Option<String>,
}

impl std::fmt::Debug for SharedPublicSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let host = self.url.as_deref().and_then(|u| Url::parse(u).ok()).and_then(|u| u.host_str().map(str::to_owned));
        write!(f, "SharedPublicSource({:?}, <{}>)", self.provider, host.unwrap_or_default())
    }
}

impl TryFrom<Raw> for SharedPublicSource {
    type Error = Refused;

    fn try_from(r: Raw) -> Result<Self, Refused> {
        for u in [&r.url, &r.page, &r.referer].into_iter().flatten() {
            public_url(u)?;
        }
        if r.user_agent.as_deref().is_some_and(|t| !plain(t)) || r.provider.as_deref().is_some_and(|t| !plain(t)) {
            return Err(Refused::Address);
        }
        if r.url.is_none() && r.provider.is_none() {
            return Err(Refused::Address);
        }
        if r.provider.as_deref().is_some_and(account) {
            return Err(Refused::Private);
        }
        Ok(Self { provider: r.provider, page: r.page, url: r.url, referer: r.referer, user_agent: r.user_agent })
    }
}

impl SharedPublicSource {
    /// # Errors
    /// The source belongs to an account, holds a key, or opens only here.
    pub fn try_new(o: &Offer<'_>) -> Result<Self, Refused> {
        if o.private || account(o.url) {
            return Err(Refused::Private);
        }
        let (mut referer, mut user_agent) = (None, None);
        for (name, value) in o.headers {
            let name = name.trim().to_ascii_lowercase();
            match name.as_str() {
                "referer" => referer = Some(value.trim().to_owned()).filter(|v| !v.is_empty()),
                "user-agent" => user_agent = Some(value.trim().to_owned()).filter(|v| !v.is_empty()),
                n if ["cookie", "auth", "token", "key", "secret", "session"].iter().any(|k| n.contains(k)) => return Err(Refused::Key),
                // The rest (`accept`, `origin`, …) stays here: a member the
                // server turns away for it asks their own plugin.
                _ => {}
            }
        }
        Raw { url: Some(o.url.trim().to_owned()), referer, user_agent, ..Raw::found(o) }.try_into()
    }

    /// The provider without the address, for a link that is bound to this
    /// computer: members look the title up themselves.
    ///
    /// # Errors
    /// There is no provider, or the source belongs to an account.
    pub fn provider_only(o: &Offer<'_>) -> Result<Self, Refused> {
        if o.private || account(o.url) {
            return Err(Refused::Private);
        }
        Raw::found(o).try_into()
    }

    #[must_use]
    pub fn provider(&self) -> Option<&str> {
        self.provider.as_deref()
    }

    #[must_use]
    pub fn page(&self) -> Option<&str> {
        self.page.as_deref()
    }

    #[must_use]
    pub fn url(&self) -> Option<&str> {
        self.url.as_deref()
    }

    /// The two headers that may come along.
    #[must_use]
    pub fn headers(&self) -> Vec<(&'static str, &str)> {
        [("Referer", &self.referer), ("User-Agent", &self.user_agent)].into_iter().filter_map(|(n, v)| Some((n, v.as_deref()?))).collect()
    }
}

impl Raw {
    fn found(o: &Offer<'_>) -> Self {
        Self {
            provider: o.provider.map(str::to_owned),
            // Only a help for finding the title: without it they search.
            page: o.page.filter(|p| public_url(p).is_ok()).map(str::to_owned),
            url: None,
            referer: None,
            user_agent: None,
        }
    }
}

/// One line without control characters: it ends up in a request header.
/// Metadata is not a URL channel. Check before truncation and after removing
/// invisibles so a copied link cannot be disguised as a title or display name.
pub(crate) fn private_text(t: &str) -> bool {
    let t: String = t.chars().filter(|c| !c.is_whitespace() && !c.is_control()).collect();
    holds(&t, KEYS) || holds(&t, &["://", "http:", "https:", "sig=", "signature=", "hmac=", "key:",
        "token:", "apikey:", "api-key:", "api_key:", "secret:", "sessionid=", "x-amz-", "x-goog-"])
}

fn plain(t: &str) -> bool {
    !t.trim().is_empty() && t.len() <= MAX_TEXT && !t.chars().any(char::is_control) && !private_text(t)
}

fn account(t: &str) -> bool {
    holds(t, ACCOUNTS)
}

/// Looks for the words in the text as written and with `%xx` undone, also when
/// that was done twice.
fn holds(t: &str, words: &[&str]) -> bool {
    let mut t = t.to_ascii_lowercase();
    for _ in 0..5 {
        if words.iter().any(|w| t.contains(w)) {
            return true;
        }
        let next = unescape(&t).to_ascii_lowercase();
        if next == t {
            return false;
        }
        t = next;
    }
    true // Too many encoding layers to classify safely.
}

fn unescape(t: &str) -> String {
    let b = t.as_bytes();
    let hex = |i: usize| b.get(i).and_then(|c| char::from(*c).to_digit(16)).and_then(|d| u8::try_from(d).ok());
    let (mut out, mut i) = (Vec::with_capacity(b.len()), 0);
    while i < b.len() {
        if let (b'%', Some(h), Some(l)) = (b[i], hex(i + 1), hex(i + 2)) {
            out.push(h * 16 + l);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn public_url(u: &str) -> Result<(), Refused> {
    if account(u) {
        return Err(Refused::Private);
    }
    if holds(u, KEYS) {
        return Err(Refused::Key);
    }
    // A backslash is a slash to some readers and not to others.
    if u.len() > MAX_URL || u.contains('\\') || u.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(Refused::Address);
    }
    let url = Url::parse(u).map_err(|_| Refused::Address)?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(Refused::Address);
    }
    let authority = u.split_once("://").map_or("", |(_, r)| r.split(['/', '?', '#']).next().unwrap_or_default());
    if authority.contains('@') {
        return Err(Refused::Key);
    }
    // Signed for this computer or for a short time (S3, Akamai, nginx, …).
    // Unknown query fields and opaque path credentials are not portable.
    // A plugin can still be named without disclosing the actual request.
    let safe_query = url.query_pairs().all(|(key, value)| {
        matches!(key.as_ref(), "id" | "episode" | "season" | "page" | "v")
            && !value.is_empty() && value.len() <= 12 && value.bytes().all(|b| b.is_ascii_digit())
    });
    let mut path = url.path().to_owned();
    for _ in 0..5 {
        let next = unescape(&path);
        if next == path { break; }
        path = next;
    }
    let opaque = path.split('/').any(|part| {
        let stem = part.rsplit_once('.').map_or(part, |(stem, _)| stem);
        (part.starts_with("eyJ") && part.matches('.').count() >= 2)
            || (stem.len() >= 24 && stem.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')))
            || matches!(part.to_ascii_lowercase().as_str(), "token" | "access_token" | "signature" | "apikey" | "api_key" | "auth")
    });
    if !safe_query || url.fragment().is_some() || opaque || path.contains(['?', '#', '=', '%'])
        || path.chars().any(char::is_control) || turkostream_sources::is_sensitive_url(u) {
        return Err(Refused::Key);
    }
    match url.host() {
        Some(Host::Domain(d)) => {
            let d = d.trim_end_matches('.');
            let inside = !d.contains('.') || ["localhost", "local", "lan", "internal", "home", "arpa"].iter().any(|t| d.rsplit('.').next() == Some(t));
            if inside { Err(Refused::Local) } else { Ok(()) }
        }
        Some(Host::Ipv4(ip)) if public_v4(ip) => Ok(()),
        Some(Host::Ipv6(ip)) if public_v6(ip) => Ok(()),
        Some(_) => Err(Refused::Local),
        None => Err(Refused::Address),
    }
}

fn public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    !(ip.is_private() || ip.is_loopback() || ip.is_link_local() || ip.is_unspecified() || ip.is_broadcast() || ip.is_multicast() || a == 0 || (a == 100 && (64..128).contains(&b)))
}

fn public_v6(ip: Ipv6Addr) -> bool {
    if let IpAddr::V4(v4) = ip.to_canonical() {
        return public_v4(v4);
    }
    // Global unicast only: 2000::/3.
    ip.segments()[0] & 0xe000 == 0x2000
}

#[cfg(test)]
mod tests {
    use super::{Offer, Refused, SharedPublicSource};

    fn share(url: &str) -> Result<SharedPublicSource, Refused> {
        SharedPublicSource::try_new(&Offer { url, provider: Some("Örnek"), ..Offer::default() })
    }

    #[test]
    fn an_open_link_is_shared_with_its_two_harmless_headers() {
        let headers = [("Referer", "https://site.example/film"), ("user-agent", "Mozilla/5.0"), ("Accept", "*/*")].map(|(a, b)| (a.to_owned(), b.to_owned()));
        let s = SharedPublicSource::try_new(&Offer { url: "https://cdn.example.com/v/master.m3u8?id=7", headers: &headers, private: false, provider: Some("Örnek"), page: Some("https://site.example/film") }).unwrap();
        assert_eq!((s.url(), s.provider(), s.page()), (Some("https://cdn.example.com/v/master.m3u8?id=7"), Some("Örnek"), Some("https://site.example/film")));
        assert_eq!(s.headers(), [("Referer", "https://site.example/film"), ("User-Agent", "Mozilla/5.0")]);
        let back: SharedPublicSource = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back, s);
        assert_eq!(format!("{s:?}"), "SharedPublicSource(Some(\"Örnek\"), <cdn.example.com>)", "the path stays out of the log");
    }

    #[test]
    fn keys_and_account_links_are_refused() {
        for url in [
            "https://a.example/v.mp4?token=abc", "https://a.example/v.mp4?x=1&API_KEY=abc", "https://a.example/v?apikey=1", "https://a.example/v?key=1", "https://a.example/v?access_token=1",
            "https://a.example/v?h=Authorization:x", "https://a.example/v?Cookie=x", "https://a.example/v?a=%74oken%3Dabc", "https://a.example/v?a=%2574oken%253Dabc",
            "https://user:pw@a.example/v.mp4", "https://a.example/Bearer%20abc/v.mp4",
        ] {
            assert_eq!(share(url), Err(Refused::Key), "{url}");
        }
        for url in ["https://store-01.eu.tb-cdn.st/dl/x.mkv", "https://api.torbox.app/v1/x", "https://torrentio.example/resolve/realdebrid/K/x.mkv", "https://a.example/%74orbox/x"] {
            assert_eq!(share(url), Err(Refused::Private), "{url}");
        }
        let private = Offer { url: "https://a.example/v.mp4", private: true, provider: Some("Örnek"), ..Offer::default() };
        assert_eq!(SharedPublicSource::try_new(&private), Err(Refused::Private));
        assert_eq!(SharedPublicSource::provider_only(&private), Err(Refused::Private));
        for name in ["Cookie", "authorization", "X-Api-Key", "x-access-token", "Proxy-Authorization"] {
            let headers = [(name.to_owned(), "x".to_owned())];
            assert_eq!(SharedPublicSource::try_new(&Offer { url: "https://a.example/v.mp4", headers: &headers, ..Offer::default() }), Err(Refused::Key), "{name}");
        }
        let headers = [("Referer".to_owned(), "https://a.example/?token=1".to_owned())];
        assert_eq!(SharedPublicSource::try_new(&Offer { url: "https://a.example/v.mp4", headers: &headers, ..Offer::default() }), Err(Refused::Key));
    }

    #[test]
    fn signed_links_and_pages_are_refused_like_keys() {
        let signed = [
            "https://a.example/v.mp4?sig=abc", "https://a.example/v.mp4?Signature=abc&Expires=1", "https://a.example/v.mp4?X-Amz-Credential=a&X-Amz-Signature=b", "https://a.example/v.m3u8?hdnts=exp=1~acl=/*~hmac=ab",
            "https://a.example/v.mp4?exp=1799999999", "https://a.example/v.mp4?hmac=ab", "https://a.example/hdnts=exp=1~hmac=ab/v.m3u8", "https://a.example/v.mp4?a=1%26sig%3Dabc",
        ];
        for url in signed {
            assert_eq!(share(url), Err(Refused::Key), "{url}");
            let headers = [("Referer".to_owned(), url.to_owned())];
            let o = Offer { url: "https://a.example/v.mp4", headers: &headers, provider: Some("Örnek"), page: Some(url), ..Offer::default() };
            assert_eq!(SharedPublicSource::try_new(&o), Err(Refused::Key), "referer {url}");
            let s = SharedPublicSource::provider_only(&o).unwrap();
            assert_eq!((s.provider(), s.url(), s.page(), s.headers().len()), (Some("Örnek"), None, None, 0), "page {url}");
            assert!(serde_json::from_value::<SharedPublicSource>(serde_json::json!({ "url": url })).is_err(), "arrives {url}");
        }
    }

    #[test]
    fn hidden_request_data_cannot_travel_as_metadata_or_opaque_parameters() {
        for url in ["https://cdn.example/v?opaque=abc", "https://cdn.example/v#fragment",
            "https://cdn.example/token/example/video", "https://cdn.example/v%253Fsig%253Dxx",
            "https://cdn.example/abcdefghijklmnopqrstuvwx/video.mp4"] {
            assert_eq!(share(url), Err(Refused::Key));
        }
        for value in ["https://cdn.example/v", "https%3A%2F%2Fcdn.example", "X-Api-Key: hidden"] {
            let o = Offer { url: "https://cdn.example/v", provider: Some(value), ..Offer::default() };
            assert!(SharedPublicSource::provider_only(&o).is_err());
            let headers = [("User-Agent".into(), value.to_owned())];
            assert!(SharedPublicSource::try_new(&Offer { headers: &headers, provider: None, ..o }).is_err());
        }
    }

    #[test]
    fn only_public_addresses_are_shared() {
        for url in [
            "http://127.0.0.1:8080/v", "http://localhost/v", "http://192.168.1.5/v", "http://10.0.0.1/v", "http://100.64.0.1/v", "http://169.254.169.254/x", "http://2130706433/v", "http://[::1]/v",
            "http://[::ffff:192.168.1.1]/v", "http://[fd00::1]/v", "http://nas.local/v", "http://router/v", "http://0.0.0.0/v",
        ] {
            assert_eq!(share(url), Err(Refused::Local), "{url}");
        }
        for url in ["file:///C:/x.mkv", "C:\\x.mkv", "lazy:abc", "", "ytdl://x", "https://a.example/a b", "https://a.example\\@10.0.0.1/", "https://a.example/\r\nX: y"] {
            assert_eq!(share(url), Err(Refused::Address), "{url}");
        }
        assert!(share("http://93.184.216.34/v.mp4").is_ok() && share("https://[2606:2800:220:1::1]/v").is_ok());
    }

    #[test]
    fn a_keyed_link_can_still_name_its_provider() {
        let o = Offer { url: "https://a.example/v?token=1", provider: Some("Örnek"), page: Some("https://site.example/x?token=1"), ..Offer::default() };
        assert_eq!(SharedPublicSource::try_new(&o), Err(Refused::Key));
        let s = SharedPublicSource::provider_only(&o).unwrap();
        assert_eq!((s.provider(), s.url(), s.page()), (Some("Örnek"), None, None));
        assert_eq!(SharedPublicSource::provider_only(&Offer { provider: None, ..o }), Err(Refused::Address));
    }

    #[test]
    fn the_same_checks_meet_what_arrives() {
        let read = |t: &str| serde_json::from_str::<SharedPublicSource>(t).is_ok();
        assert!(read(r#"{"url":"https://a.example/v.mp4"}"#));
        for bad in [
            r#"{"url":"https://a.example/v.mp4?token=1"}"#, r#"{"url":"http://192.168.1.1/admin"}"#, r#"{"url":"file:///etc/passwd"}"#, "{}",
            r#"{"url":"https://a.example/v.mp4","user_agent":"x\r\nCookie: a"}"#, r#"{"url":"https://a.example/v.mp4","referer":"http://10.0.0.1/"}"#, r#"{"provider":"TorBox kütüphanem"}"#,
        ] {
            assert!(!read(bad), "{bad}");
        }
    }
}
