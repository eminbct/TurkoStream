//! An installed addon's address. The path and query hold the user's settings
//! and keys, so the whole address is private apart from its host.

use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr};

use reqwest::Url;

use crate::{Secret, SourceError};

const MANIFEST: &str = "/manifest.json";

#[derive(Clone, PartialEq, Eq)]
pub struct AddonUrl {
    /// Without `/manifest.json`, without a trailing slash; the query is kept.
    base: Url,
}

impl fmt::Debug for AddonUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "AddonUrl(<{}>)", self.host())
    }
}

impl AddonUrl {
    /// Accepts what users paste: a manifest link, the addon's base address, or
    /// a `stremio://` install link.
    ///
    /// # Errors
    /// `Insecure` for plain `http` outside this machine and the local network,
    /// `BadAddress` for anything that is not an addon address.
    pub fn parse(input: &str) -> Result<Self, SourceError> {
        let input = input.trim();
        let (scheme, rest) = input.split_once("://").ok_or(SourceError::BadAddress)?;
        // Install links name no transport: https, or http for a local addon.
        let install = scheme.eq_ignore_ascii_case("stremio");
        let mut base = Url::parse(&if install { format!("https://{rest}") } else { input.to_owned() }).map_err(|_| SourceError::BadAddress)?;
        let local = is_local(&base);
        if install && local {
            base = Url::parse(&format!("http://{rest}")).map_err(|_| SourceError::BadAddress)?;
        }
        match base.scheme() {
            "https" => {}
            "http" if local => {}
            "http" => return Err(SourceError::Insecure),
            _ => return Err(SourceError::BadAddress),
        }
        if base.host_str().is_none_or(str::is_empty) {
            return Err(SourceError::BadAddress);
        }
        base.set_fragment(None);
        let path = base.path().trim_end_matches('/');
        let path = path.strip_suffix(MANIFEST).or_else(|| path.strip_suffix("/configure")).unwrap_or(path).trim_end_matches('/').to_owned();
        base.set_path(&path);
        Ok(Self { base })
    }

    /// Host and port: the only part that may be shown or stored in the open.
    #[must_use]
    pub fn host(&self) -> String {
        let host = self.base.host_str().unwrap_or_default();
        self.base.port().map_or_else(|| host.to_owned(), |p| format!("{host}:{p}"))
    }

    /// The full address, for encrypted storage.
    #[must_use]
    pub fn manifest_address(&self) -> Secret {
        Secret::new(self.at(MANIFEST).as_str())
    }

    /// The addon's own settings page, for the browser.
    #[must_use]
    pub fn configure_address(&self) -> Secret {
        Secret::new(self.at("/configure").as_str())
    }

    #[must_use]
    pub fn is_local(&self) -> bool {
        is_local(&self.base)
    }

    /// Nothing of the user's is in it: a bare public host, the same address
    /// for everybody. A path may hold settings or a key, so it does not count.
    #[must_use]
    pub fn is_open(&self) -> bool {
        let u = &self.base;
        matches!(u.path(), "" | "/") && u.query().is_none() && u.username().is_empty() && u.password().is_none() && !self.is_local()
    }

    pub(super) fn manifest(&self) -> Url {
        self.at(MANIFEST)
    }

    /// `/{resource}/{type}/{id}[/{extra}].json`, every value percent-encoded.
    pub(super) fn resource(&self, resource: &str, kind: &str, id: &str, extra: &[(&str, &str)]) -> Url {
        let enc = urlencoding::encode;
        let mut path = format!("/{resource}/{}/{}", enc(kind), enc(id));
        let extra: Vec<String> = extra.iter().filter(|(_, v)| !v.is_empty()).map(|(k, v)| format!("{}={}", enc(k), enc(v))).collect();
        if !extra.is_empty() {
            path.push('/');
            path.push_str(&extra.join("&"));
        }
        path.push_str(".json");
        self.at(&path)
    }

    fn at(&self, path: &str) -> Url {
        let mut url = self.base.clone();
        url.set_path(&format!("{}{path}", self.base.path().trim_end_matches('/')));
        url
    }

    /// Text from the addon, made safe to show and store: links are cut to
    /// their host and pieces of this address are removed.
    #[must_use]
    pub fn clean(&self, text: &str) -> String {
        let mut out = crate::redact(text);
        for s in self.private_parts() {
            if out.contains(&s) {
                out = out.replace(&s, "•••");
            }
        }
        out
    }

    /// Whether `text` repeats a private piece of this address.
    #[must_use]
    pub fn leaks_in(&self, text: &str) -> bool {
        self.private_parts().iter().any(|s| text.contains(s.as_str()))
    }

    /// The pieces that look like keys, as sent and decoded. Ordinary words
    /// (`providers`, `stremio`) are left alone.
    fn private_parts(&self) -> Vec<String> {
        let mut out = Vec::new();
        let query = self.base.query().unwrap_or_default();
        let pieces = self.base.path().split('/').chain(query.split('&')).chain([self.base.username(), self.base.password().unwrap_or_default()]);
        for piece in pieces {
            let plain = urlencoding::decode(piece).map_or_else(|_| piece.to_owned(), std::borrow::Cow::into_owned);
            let plain = plain.as_str();
            out.extend([piece.to_owned(), plain.to_owned()]);
            out.extend(plain.split(['|', '&', ',', ';', '"', '{', '}']).filter_map(|p| p.split_once(['=', ':']).map(|(_, v)| v.to_owned()).or_else(|| Some(p.to_owned()))));
        }
        out.retain(|s| s.len() >= 20 || (s.len() >= 8 && s.bytes().any(|b| b.is_ascii_digit())));
        // Longest first, so a whole segment goes before a piece of it.
        out.sort_by(|a, b| b.len().cmp(&a.len()).then(a.cmp(b)));
        out.dedup();
        out
    }
}

/// This machine or the local network, judged by the address itself.
pub(crate) fn is_local(url: &Url) -> bool {
    let Some(host) = url.host_str() else { return false };
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = bare.parse::<Ipv4Addr>() {
        return local_v4(ip);
    }
    if let Ok(ip) = bare.parse::<Ipv6Addr>() {
        return ip.to_ipv4_mapped().map_or_else(|| ip.is_loopback() || ip.is_unique_local() || ip.is_unspecified(), local_v4);
    }
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    host == "localhost" || host.ends_with(".localhost") || host.ends_with(".local")
}

const fn local_v4(ip: Ipv4Addr) -> bool {
    ip.is_loopback() || ip.is_private() || ip.is_link_local() || ip.is_unspecified()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn address(s: &str) -> String {
        AddonUrl::parse(s).unwrap().manifest_address().expose().to_owned()
    }

    #[test]
    fn pasted_forms_become_one_manifest_address() {
        for s in [
            "stremio://a.example.org/cfg/manifest.json",
            " https://a.example.org/cfg/manifest.json ",
            "https://a.example.org/cfg/",
            "https://a.example.org/cfg/configure",
            "STREMIO://a.example.org/cfg/manifest.json#x",
        ] {
            assert_eq!(address(s), "https://a.example.org/cfg/manifest.json", "{s}");
        }
        assert_eq!(address("https://v3-cinemeta.strem.io"), "https://v3-cinemeta.strem.io/manifest.json");
        assert_eq!(address("https://a.io/x/manifest.json?key=1"), "https://a.io/x/manifest.json?key=1");
    }

    #[test]
    fn only_a_bare_public_address_is_open() {
        assert!(AddonUrl::parse("https://v3-cinemeta.strem.io").unwrap().is_open());
        for s in ["https://a.io/x/manifest.json", "https://a.io/manifest.json?key=1", "http://127.0.0.1:7000/manifest.json"] {
            assert!(!AddonUrl::parse(s).unwrap().is_open(), "{s}");
        }
    }

    #[test]
    fn plain_http_only_on_the_local_network() {
        for s in ["http://127.0.0.1:7000/manifest.json", "http://192.168.1.5/x", "http://10.0.0.2", "http://172.20.1.1", "http://localhost:80", "http://[::1]:7000", "http://nas.local"] {
            assert!(AddonUrl::parse(s).unwrap().is_local(), "{s}");
        }
        for s in ["http://a.example.org", "http://8.8.8.8", "http://172.32.0.1", "http://localhost.example.org", "http://10.example.org", "http://[2001:db8::1]"] {
            assert_eq!(AddonUrl::parse(s), Err(SourceError::Insecure), "{s}");
        }
        assert!(address("stremio://127.0.0.1:7000/manifest.json").starts_with("http://"));
        for s in ["", "a.io/manifest.json", "ftp://a.io", "file:///c:/x", "javascript:alert(1)", "https://"] {
            assert_eq!(AddonUrl::parse(s), Err(SourceError::BadAddress), "{s}");
        }
    }

    #[test]
    fn values_cannot_break_out_of_the_path() {
        let a = AddonUrl::parse("https://t.example.org/providers=a,b|torbox=K/manifest.json").unwrap();
        assert_eq!(a.resource("stream", "series", "tt1:1:2", &[]).as_str(), "https://t.example.org/providers=a,b|torbox=K/stream/series/tt1%3A1%3A2.json");
        assert_eq!(a.resource("catalog", "movie", "../../x?y", &[("search", "a&b=c/d #%"), ("skip", "")]).path(), "/providers=a,b|torbox=K/catalog/movie/..%2F..%2Fx%3Fy/search=a%26b%3Dc%2Fd%20%23%25.json");
    }

    #[test]
    fn only_the_host_is_visible() {
        let a = AddonUrl::parse("https://user:pw123456@t.example.org:8443/providers=yts,eztv|torbox=abcd1234-ef/manifest.json?k=zzzz9999").unwrap();
        assert_eq!(format!("{a:?}"), "AddonUrl(<t.example.org:8443>)");
        assert_eq!(a.clean("Scraped torrent providers. key abcd1234-ef, zzzz9999, pw123456"), "Scraped torrent providers. key •••, •••, •••");
        assert!(a.leaks_in("logo?x=abcd1234-ef") && !a.leaks_in("Torrentio providers"));
    }
}
