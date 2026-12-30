//! Removes private values from free text: links are cut down to their host,
//! keys and `Authorization` values are replaced.

/// Replaces every link in `text` with `<host>`, every magnet with `<magnet>`,
/// and the value of every key outside a link (`token=…`, `"api_key": "…"`,
/// `Bearer …`, `Authorization: …`) with `<gizli>`. Paths, queries and
/// credentials never survive.
///
/// Addon addresses keep keys in the path and use `,` `|` `=` there
/// (`/providers=a,b|torbox=KEY/manifest.json`), so a link runs to the next
/// space, quote or angle bracket; only punctuation at its very end is text.
#[must_use]
pub fn redact(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((start, body, magnet)) = next_link(rest) {
        out.push_str(&rest[..start]);
        let tail = &rest[start..];
        let end = tail.find(|c: char| c.is_whitespace() || matches!(c, '"' | '<' | '>')).unwrap_or(tail.len());
        let end = tail[..end].trim_end_matches(['\'', ')', ']', '}', ',', ';', '.', '!']).len().max(body);
        out.push('<');
        out.push_str(if magnet { "magnet" } else { host(&tail[body..end]) });
        out.push('>');
        rest = &tail[end..];
    }
    out.push_str(rest);
    hide_values(&out)
}

const HIDDEN: &str = "<gizli>";
/// Names whose value is private. A longer name that ends in one
/// (`access_token`, `x-api-key`) counts too.
const KEYS: &[&str] = &["token", "api_key", "apikey", "api-key", "password", "authorization", "bearer"];

fn hide_values(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut done = 0;
    let mut at = 0;
    while let Some((start, key)) = KEYS.iter().filter_map(|k| lower[at..].find(k).map(|i| (at + i, *k))).min_by_key(|m| m.0) {
        at = start + key.len();
        let Some(value) = value_start(&lower[at..], key).map(|n| at + n) else { continue };
        let end = value + value_len(&lower[value..], key == "authorization");
        if end > value {
            out.push_str(&text[done..value]);
            out.push_str(HIDDEN);
            (done, at) = (end, end);
        }
    }
    out.push_str(&text[done..]);
    out
}

/// How far after `key` its value begins, or `None` when the word is prose.
fn value_start(rest: &str, key: &str) -> Option<usize> {
    if key == "bearer" {
        let value = rest.strip_prefix("%20").unwrap_or_else(|| rest.trim_start_matches([' ', '\t', '+']));
        return (value.len() < rest.len()).then(|| rest.len() - value.len());
    }
    let named = rest.trim_start_matches(['\\', '"', '\'']);
    // `"token": "…"` is data, `token: …` may be a sentence.
    let colon = named.len() < rest.len() || key == "authorization";
    let named = named.trim_start_matches(' ');
    let value = named.strip_prefix('=').or_else(|| named.strip_prefix("%3d")).or_else(|| named.strip_prefix(':').filter(|_| colon))?;
    Some(rest.len() - value.trim_start_matches([' ', '\\', '"', '\'']).len())
}

/// The value runs to the next space, quote, `&` or angle bracket. An
/// `Authorization` value may have its scheme in front.
fn value_len(rest: &str, header: bool) -> usize {
    let word = |s: &str| s.find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '&' | '<' | '>' | '\\')).unwrap_or(s.len());
    let first = word(rest);
    if header && matches!(&rest[..first], "bearer" | "basic" | "digest" | "token") {
        let next = rest[first..].trim_start_matches(' ');
        return match word(next) {
            0 => 0,
            n => rest.len() - next.len() + n,
        };
    }
    rest[..first].trim_end_matches([')', ']', '}', ',', ';', '.', '!']).len()
}

/// The next link: where it starts, how long its `scheme://` is, and whether it
/// is a magnet. `file://` is a local path, not a link.
fn next_link(s: &str) -> Option<(usize, usize, bool)> {
    let web = s.match_indices("://").find_map(|(i, _)| {
        let start = s[..i].rfind(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))).map_or(0, |p| p + s[p..].chars().next().map_or(1, char::len_utf8));
        let scheme = &s[start..i];
        (!scheme.is_empty() && !scheme.eq_ignore_ascii_case("file")).then_some((start, scheme.len() + 3, false))
    });
    let magnet = s.as_bytes().windows(8).position(|w| w.eq_ignore_ascii_case(b"magnet:?")).map(|i| (i, 8, true));
    web.into_iter().chain(magnet).min_by_key(|l| l.0)
}

/// Host and port of what follows `scheme://`, without credentials.
fn host(rest: &str) -> &str {
    let authority = rest.split(['/', '?', '#', '\\']).next().unwrap_or("");
    authority.rsplit_once('@').map_or(authority, |(_, h)| h)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_keep_only_the_host() {
        assert_eq!(redact("403 for https://cdn.example.com/v/abc?token=secret&e=1 then"), "403 for <cdn.example.com> then");
        assert_eq!(redact("a http://u:p@h.io/x, b https://k.net"), "a <h.io>, b <k.net>");
        assert_eq!(redact("no url here"), "no url here");
        assert_eq!(redact("(https://a.io/k) \"HTTPS://B.io:8080/k\""), "(<a.io>) \"<B.io:8080>\"");
        assert_eq!(redact("yol file:///C:/x/y"), "yol file:///C:/x/y");
        assert_eq!(redact("ş https://a.io/k é://"), "ş <a.io> é://");
    }

    #[test]
    fn addon_addresses_leave_no_key_behind() {
        for text in [
            "stremio://torrentio.strem.fun/providers=yts,eztv|torbox=SECRETKEY/manifest.json açılmadı",
            "Stremio://aio.example.org/stremio/uuid/SECRETKEY/manifest.json",
            "hata: 'https://a.io/(x),[SECRETKEY]/manifest.json'.",
            "nntps://user:SECRETKEY@news.example.org:563/20",
            "magnet:?xt=urn:btih:SECRETKEY&tr=https://t.io/SECRETKEY",
            "MAGNET:?xt=SECRETKEY son",
        ] {
            let out = redact(text);
            assert!(!out.contains("SECRETKEY"), "{out}");
        }
        assert_eq!(redact("stremio://h.io/K/manifest.json son"), "<h.io> son");
    }

    #[test]
    fn keys_outside_a_link_are_hidden_too() {
        for text in [
            "GET /v1/api/torrents/requestdl?token=SECRETKEY&torrent_id=7&file_id=1",
            "requestdl?torrent_id=7&TOKEN=SECRETKEY",
            "https://api.torbox.app/v1/api/torrents/requestdl?token=SECRETKEY&torrent_id=7",
            "\"https://api.torbox.app/x?q=\"a&token=SECRETKEY\"",
            "token%3DSECRETKEY",
            "token = SECRETKEY",
            "token='SECRETKEY'",
            "access_token=SECRETKEY",
            "x-api-key=SECRETKEY apikey=SECRETKEY api_key=SECRETKEY",
            r#"{"token":"SECRETKEY","id":1}"#,
            r#"{\"token\": \"SECRETKEY\"}"#,
            "Authorization: Bearer SECRETKEY",
            "authorization: SECRETKEY",
            "Authorization: Basic SECRETKEY",
            r#"{"authorization": "Bearer SECRETKEY", "accept": "*/*"}"#,
            "bearer SECRETKEY",
            "BEARER  SECRETKEY.",
            "Bearer%20SECRETKEY",
            "ş token=SECRETKEY é Bearer SECRETKEY",
        ] {
            let out = redact(text);
            assert!(!out.contains("SECRETKEY"), "{out}");
            assert_eq!(redact(&out), out, "ikinci geçiş değiştirmemeli");
        }
        assert_eq!(redact("requestdl?token=K1&torrent_id=7"), "requestdl?token=<gizli>&torrent_id=7");
        assert_eq!(redact("Authorization: Bearer K1 ile 401"), "Authorization: <gizli> ile 401");
        assert_eq!(redact(r#"{"token":"K1","id":1}"#), r#"{"token":"<gizli>","id":1}"#);
    }

    #[test]
    fn plain_text_about_keys_is_left_alone() {
        for text in ["token geçersiz", "Token: yeniden girin", "tokens", "token=", "api_key eksik", "Bearer", "authorization gerekli"] {
            assert_eq!(redact(text), text);
        }
    }
}
