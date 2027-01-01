//! The text a friend is sent to get in.

use std::fmt;

use url::Url;

use crate::proto::{PeerId, Place};

/// Crockford's alphabet: letters and digits only, so no chat reformats it.
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const PREFIX: &str = "TSL";
const VERSION: u8 = 1;
const OWN_RELAY: u8 = 0xff;
const NO_RELAY: u8 = 0xfe;
/// The relays the network layer comes with, by their place in the code.
const RELAYS: [&str; 4] = [
    iroh::defaults::prod::NA_EAST_RELAY_HOSTNAME,
    iroh::defaults::prod::NA_WEST_RELAY_HOSTNAME,
    iroh::defaults::prod::EU_RELAY_HOSTNAME,
    iroh::defaults::prod::AP_RELAY_HOSTNAME,
];
const HEAD: usize = 2 + 10 + 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CodeError {
    #[error("Bu bir lobi kodu değil.")]
    NotACode,
    #[error("Lobi kodu eksik ya da yanlış kopyalanmış.")]
    Check,
    #[error("Lobi kodu daha yeni bir TurkoStream sürümüne ait. Uygulamayı güncelleyin.")]
    Newer,
}

/// Where the host is, and the secret that opens the door. Whoever has the code
/// can come in.
#[derive(Clone, PartialEq, Eq)]
pub struct LobbyCode {
    pub(crate) place: Place,
    pub(crate) secret: [u8; 10],
}

impl fmt::Debug for LobbyCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LobbyCode(gizli)")
    }
}

fn sum(b: &[u8]) -> [u8; 2] {
    // Fletcher: order counts.
    let (a, b) = b.iter().fold((1_u16, 0_u16), |(a, s), x| {
        let a = (a + u16::from(*x)) % 251;
        (a, (s + a) % 251)
    });
    [a, b].map(|x| u8::try_from(x).unwrap_or_default())
}

impl LobbyCode {
    #[must_use]
    pub fn text(&self) -> String {
        let place = &self.place;
        let known = place.relay.as_deref().map(|r| {
            let standard = Url::parse(r).is_ok_and(|url| url.scheme() == "https" && url.port().is_none() && url.path() == "/");
            RELAYS.iter().position(|h| standard && host_of(r) == host_of(h))
        });
        let mut b = vec![VERSION, match known {
            None => NO_RELAY,
            Some(None) => OWN_RELAY,
            Some(Some(i)) => u8::try_from(i).unwrap_or(OWN_RELAY),
        }];
        b.extend(self.secret);
        b.extend(place.id.0);
        if let (Some(None), Some(r)) = (known, &place.relay) {
            b.push(u8::try_from(r.len()).unwrap_or(0));
            b.extend(r.bytes());
        }
        for a in &place.direct {
            b.extend(a.to_string().bytes());
            b.push(b' ');
        }
        b.extend(sum(&b));
        let mut out = String::from(PREFIX);
        let (mut acc, mut bits) = (0_u32, 0);
        for x in b {
            acc = acc << 8 | u32::from(x);
            bits += 8;
            while bits >= 5 {
                bits -= 5;
                out.push(char::from(ALPHABET[(acc >> bits & 31) as usize]));
            }
            acc &= (1 << bits) - 1;
        }
        if bits > 0 {
            out.push(char::from(ALPHABET[(acc << (5 - bits) & 31) as usize]));
        }
        out
    }

    /// Reads a code out of what was pasted: any case, with spaces, dashes or
    /// line breaks a chat may have put in.
    ///
    /// # Errors
    /// It is no lobby code, or part of it is missing.
    pub fn parse(text: &str) -> Result<Self, CodeError> {
        let t: String = text.chars().filter(|c| !c.is_whitespace() && *c != '-').map(|c| c.to_ascii_uppercase()).collect();
        let t = t.strip_prefix(PREFIX).ok_or(CodeError::NotACode)?;
        if t.len() > 1_000 {
            return Err(CodeError::NotACode);
        }
        let (mut b, mut acc, mut bits) = (Vec::with_capacity(t.len()), 0_u32, 0);
        for c in t.chars() {
            let c = match c {
                'I' | 'L' => '1',
                'O' => '0',
                c => c,
            };
            let v = ALPHABET.iter().position(|a| char::from(*a) == c).ok_or(CodeError::NotACode)?;
            acc = acc << 5 | u32::try_from(v).unwrap_or(0);
            bits += 5;
            if bits >= 8 {
                bits -= 8;
                b.push(u8::try_from(acc >> bits & 0xff).unwrap_or(0));
                acc &= (1 << bits) - 1;
            }
        }
        if b.len() < HEAD + 2 || acc != 0 || bits >= 5 {
            return Err(CodeError::Check);
        }
        let check = b.split_off(b.len() - 2);
        if check != sum(&b) {
            return Err(CodeError::Check);
        }
        if b[0] != VERSION {
            return Err(CodeError::Newer);
        }
        let mut rest = &b[HEAD..];
        let relay = match b[1] {
            NO_RELAY => None,
            OWN_RELAY => {
                let n = usize::from(*rest.first().ok_or(CodeError::Check)?);
                let url = rest.get(1..=n).and_then(|u| std::str::from_utf8(u).ok()).ok_or(CodeError::Check)?;
                rest = &rest[n + 1..];
                Some(crate::check_relay(url).map_err(|_| CodeError::Check)?)
            }
            i => Some(format!("https://{}/", RELAYS.get(usize::from(i)).ok_or(CodeError::Newer)?)),
        };
        let direct = std::str::from_utf8(rest).map_err(|_| CodeError::Check)?.split_whitespace().map(str::parse).collect::<Result<Vec<_>, _>>().map_err(|_| CodeError::Check)?;
        let (mut secret, mut id) = ([0; 10], [0; 32]);
        secret.copy_from_slice(&b[2..12]);
        id.copy_from_slice(&b[12..HEAD]);
        Ok(Self { place: Place { id: PeerId(id), relay, direct }, secret })
    }
}

fn host_of(u: &str) -> String {
    let host = Url::parse(u).ok().and_then(|u| u.host_str().map(str::to_owned)).unwrap_or_else(|| u.to_owned());
    host.trim_end_matches('.').to_owned()
}

#[cfg(test)]
mod tests {
    use super::{CodeError, LobbyCode, Place, PeerId};

    fn code(relay: Option<&str>, direct: &[&str]) -> LobbyCode {
        LobbyCode { place: Place { id: PeerId([0xA7; 32]), relay: relay.map(str::to_owned), direct: direct.iter().map(|d| d.parse().unwrap()).collect() }, secret: *b"0123456789" }
    }

    #[test]
    fn a_code_survives_a_chat() {
        for c in [code(Some("https://euc1-1.relay.n0.iroh.link./"), &[]), code(Some("https://relay.example.org/"), &[]), code(None, &["127.0.0.1:4433", "[::1]:9"]), code(None, &[])] {
            let t = c.text();
            assert!(t.bytes().all(|b| b.is_ascii_alphanumeric()), "{t}");
            let spaced: String = t.to_lowercase().chars().enumerate().flat_map(|(i, c)| [c, if i % 40 == 39 { '\n' } else { ' ' }]).collect();
            assert_eq!(LobbyCode::parse(&spaced).unwrap(), c);
            assert_eq!(format!("{c:?}"), "LobbyCode(gizli)");
        }
        assert_eq!(code(Some("https://euc1-1.relay.n0.iroh.link./"), &[]).text().len(), 77);
    }

    #[test]
    fn custom_port_on_a_known_relay_survives_the_code() {
        let c = code(Some("https://euc1-1.relay.n0.iroh.link:8443/"), &[]);
        assert_eq!(LobbyCode::parse(&c.text()).unwrap(), c);
    }

    #[test]
    fn a_damaged_code_is_told_apart() {
        let t = code(Some("https://euc1-1.relay.n0.iroh.link./"), &[]).text();
        for i in 3..t.len() {
            let mut b = t.clone().into_bytes();
            b[i] = if b[i] == b'7' { b'8' } else { b'7' };
            assert!(LobbyCode::parse(std::str::from_utf8(&b).unwrap()).is_err(), "character {i}");
        }
        assert_eq!(LobbyCode::parse(&t[..t.len() - 4]), Err(CodeError::Check));
        for no in ["", "TS-ABCD", "merhaba", "https://a.example"] {
            assert_eq!(LobbyCode::parse(no), Err(CodeError::NotACode), "{no}");
        }
    }
}
