//! What the QR picture holds: the code and the server it is used with.

use reqwest::Url;

use crate::{check_endpoint, CodeError, PairingCode};

const START: &str = "turkostream://sync";

/// `turkostream://sync?code=…&server=…`. As private as the code itself.
#[must_use]
pub fn link(code: &PairingCode, server: &str) -> String {
    Url::parse_with_params(START, [("code", code.text().as_str()), ("server", server)]).map_or_else(|_| code.text(), Into::into)
}

/// Reads such a link, or a code typed by hand. The server comes only with a link.
///
/// # Errors
/// There is no valid code in it.
pub fn read_link(text: &str) -> Result<(PairingCode, Option<String>), CodeError> {
    let text = text.trim();
    if !text.get(..START.len()).is_some_and(|t| t.eq_ignore_ascii_case(START)) {
        return PairingCode::parse(text).map(|c| (c, None));
    }
    let url = Url::parse(text).map_err(|_| CodeError::Character)?;
    let find = |name: &str| url.query_pairs().find(|(k, _)| k == name).map(|(_, v)| v.into_owned());
    let code = PairingCode::parse(&find("code").ok_or(CodeError::Length)?)?;
    Ok((code, find("server").and_then(|s| check_endpoint(&s).ok()).map(Into::into)))
}

#[cfg(test)]
mod tests {
    use super::{link, read_link};
    use crate::{CodeError, PairingCode};

    #[test]
    fn a_link_carries_the_code_and_the_server() {
        let code = PairingCode::generate().unwrap();
        let text = link(&code, "https://sync.example.org/a b");
        assert_eq!(read_link(&format!(" {text}\n")).unwrap(), (code.clone(), Some("https://sync.example.org/a%20b".to_owned())));
        assert_eq!(read_link(&code.text().to_lowercase()).unwrap(), (code.clone(), None));
        // An unusable server is left out, a wrong code is not.
        assert_eq!(read_link(&link(&code, "http://sync.example.org")).unwrap(), (code, None));
        assert_eq!(read_link("turkostream://sync?server=https://x.org"), Err(CodeError::Length));
        assert_eq!(read_link("ş"), Err(CodeError::Length));
    }
}
