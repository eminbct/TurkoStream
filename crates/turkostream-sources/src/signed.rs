//! Tells an address that opens by itself from one that holds a key.

/// Parts of a parameter name that mean a key, a signature or its lifetime.
const PARTS: &[&str] = &[
    "token", "sig", "auth", "key", "secret", "session", "password", "passwd", "cookie", "jwt", "credential", "policy", "hdnts", "hdnea", "hdntl", "hmac", "hash", "expire", "expiry", "x-amz-", "x-goog-",
];
/// The same as whole names, too short to be looked for inside others.
const NAMES: &[&str] = &["exp", "pass", "pwd", "sid"];
/// Whole names that say so only in a query (nginx `st`/`e`, …).
const QUERY_NAMES: &[&str] = &["st", "e", "s", "h", "p", "code"];

/// Whether a url carries something that must be neither stored nor shown to
/// others: credentials in the authority, or a parameter that is a token,
/// signature, key, session or expiry (`?token=…`, `X-Amz-Signature`), also
/// inside the path (`/hdnts=exp=…~hmac=…/`) and behind `%xx`. Anything that
/// is not http(s) is never sensitive here.
#[must_use]
pub fn is_sensitive_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    let Some(rest) = lower.strip_prefix("http://").or_else(|| lower.strip_prefix("https://")) else { return false };
    let (authority, tail) = rest.split_at(rest.find(['/', '?', '#']).unwrap_or(rest.len()));
    if authority.contains('@') {
        return true;
    }
    let query = tail.split_once('?').map_or("", |(_, q)| q.split('#').next().unwrap_or(""));
    if query.split('&').filter_map(|kv| kv.split('=').next()).any(|k| {
        let k = k.trim();
        named(k) || QUERY_NAMES.contains(&k)
    }) {
        return true;
    }
    let mut text = tail.to_owned();
    for _ in 0..3 {
        // Every `name=` in it, whatever stands around it.
        let mut words = text.split(|c: char| c.is_whitespace() || matches!(c, '/' | '?' | '&' | '#' | ';' | ',' | '|' | '~' | '!'));
        if words.any(|w| w.rsplit_once('=').is_some_and(|(names, _)| names.split('=').any(|n| named(n.trim())))) {
            return true;
        }
        let next = String::from_utf8_lossy(&urlencoding::decode_binary(text.as_bytes())).to_ascii_lowercase();
        if next == text {
            break;
        }
        text = next;
    }
    false
}

fn named(name: &str) -> bool {
    NAMES.contains(&name) || PARTS.iter().any(|p| name.contains(p))
}

#[cfg(test)]
mod tests {
    use super::is_sensitive_url;

    #[test]
    fn keys_and_signatures_are_seen_wherever_they_stand() {
        for url in [
            "https://a.example/v?token=1", "https://a.example/v?x=1&SIG=1", "https://a.example/v?signature=1", "https://a.example/v?X-Amz-Credential=1", "https://a.example/v?X-Amz-Date=1",
            "https://a.example/v?X-Goog-Signature=1", "https://a.example/v?hdnts=st=1~exp=2~hmac=3", "https://a.example/v?exp=1", "https://a.example/v?hmac=1", "https://a.example/v?st=a&e=1",
            "https://a.example/exp=1~acl=%2f*~hmac=a/v.m3u8", "https://a.example/v.m3u8;jsessionid=1;session=2", "https://a.example/p?u=https%3A%2F%2Fb.example%2Fv%3Fsig%3D1",
            "https://a.example/v?a=1%2526hmac%253D1", "https://a.example/v#access_token=1", "https://u:p@a.example/v", "HTTPS://A.EXAMPLE/V?TOKEN=1",
        ] {
            assert!(is_sensitive_url(url), "{url}");
        }
        for url in [
            "https://a.example/v.mp4", "https://a.example/v.mp4?quality=1080&id=7", "https://a.example/expo/design/tokens/v.mp4", "https://a.example/a=1/b.mp4", "https://a.example", "C:/v?token=1", "lazy:token=1", "",
        ] {
            assert!(!is_sensitive_url(url), "{url}");
        }
    }
}
