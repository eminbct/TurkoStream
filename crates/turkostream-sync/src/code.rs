//! The pairing code and the keys made from it.

use std::fmt;

use hkdf::Hkdf;
use sha2::Sha256;
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::SyncError;

/// Crockford's alphabet: no I, L, O or U.
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const PREFIX: &str = "TS";
/// 128 bits in 5-bit characters; the last one has two bits to spare.
const DATA: usize = 26;
const CHECK: usize = 2;
/// Prime, so one wrong character or two swapped ones always change the sum.
const CHECK_PRIME: u32 = 1021;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CodeError {
    #[error("Kod eksik ya da fazla karakter içeriyor.")]
    Length,
    #[error("Kodda geçersiz bir karakter var.")]
    Character,
    #[error("Kod yanlış yazılmış, karakterleri denetleyin.")]
    Check,
}

/// 128 random bits. Whoever has them can read and write the vault.
#[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub struct PairingCode([u8; 16]);

impl fmt::Debug for PairingCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PairingCode(gizli)")
    }
}

fn check(data: &[u8]) -> u32 {
    data.iter().fold(0, |sum, &v| (sum * 32 + u32::from(v)) % CHECK_PRIME)
}

fn value(c: char) -> Result<u8, CodeError> {
    let c = match c.to_ascii_uppercase() {
        'I' | 'L' => '1',
        'O' => '0',
        c => c,
    };
    ALPHABET.iter().position(|&a| char::from(a) == c).and_then(|i| u8::try_from(i).ok()).ok_or(CodeError::Character)
}

impl PairingCode {
    /// # Errors
    /// The system has no source of randomness.
    pub fn generate() -> Result<Self, SyncError> {
        let mut b = [0; 16];
        getrandom::fill(&mut b).map_err(|_| SyncError::Crypto)?;
        Ok(Self(b))
    }

    /// Reads a code as people type it: any case, with or without the dashes and
    /// the prefix, O for 0 and I or L for 1.
    ///
    /// # Errors
    /// It is not a code, or was mistyped.
    pub fn parse(text: &str) -> Result<Self, CodeError> {
        let mut t: String = text.chars().filter(|c| !c.is_whitespace() && *c != '-').collect();
        if t.len() == DATA + CHECK + PREFIX.len() && t.get(..2).is_some_and(|p| p.eq_ignore_ascii_case(PREFIX)) {
            t.drain(..PREFIX.len());
        }
        if t.chars().count() != DATA + CHECK {
            t.zeroize();
            return Err(CodeError::Length);
        }
        let v = t.chars().map(value).collect::<Result<Vec<u8>, _>>();
        t.zeroize();
        let mut v = v?;
        let sum = u32::from(v[DATA]) * 32 + u32::from(v[DATA + 1]);
        if sum != check(&v[..DATA]) || v[DATA - 1] & 3 != 0 {
            v.zeroize();
            return Err(CodeError::Check);
        }
        let mut bits = v[..DATA].iter().fold((0_u128, 0), |(acc, n), &x| {
            // The last character ends two bits past the code.
            if n + 5 > 128 { (acc << 3 | u128::from(x >> 2), 128) } else { (acc << 5 | u128::from(x), n + 5) }
        }).0;
        let me = Self(bits.to_be_bytes());
        v.zeroize();
        bits.zeroize();
        Ok(me)
    }

    /// `TS-XXXX-XXXX-…`, the last two characters being the check.
    #[must_use]
    pub fn text(&self) -> String {
        let bits = u128::from_be_bytes(self.0);
        let mut v: Vec<u8> = (0..DATA)
            .map(|i| {
                let five = if i + 1 == DATA { (bits & 7) << 2 } else { bits >> (123 - 5 * i) & 31 };
                u8::try_from(five).unwrap_or(0)
            })
            .collect();
        let sum = check(&v);
        v.extend([sum / 32, sum % 32].map(|x| u8::try_from(x).unwrap_or(0)));
        let mut out = String::from(PREFIX);
        for (i, x) in v.iter().enumerate() {
            if i % 4 == 0 {
                out.push('-');
            }
            out.push(char::from(ALPHABET[usize::from(*x)]));
        }
        v.zeroize();
        out
    }

    /// # Errors
    /// Never in practice: the three lengths are fixed.
    pub fn keys(&self) -> Result<VaultKeys, SyncError> {
        let kdf = Hkdf::<Sha256>::new(None, &self.0);
        let make = |info: &str| {
            let mut out = [0_u8; 32];
            kdf.expand(info.as_bytes(), &mut out).map_err(|_| SyncError::Crypto)?;
            Ok::<_, SyncError>(out)
        };
        Ok(VaultKeys {
            vault_id: hex(&make("turkostream-sync-vault-id-v1")?),
            auth_token: hex(&make("turkostream-sync-auth-v1")?),
            enc_key: make("turkostream-sync-enc-key-v1")?,
        })
    }
}

pub(crate) fn hex(b: &[u8]) -> String {
    use fmt::Write;
    b.iter().fold(String::with_capacity(b.len() * 2), |mut s, x| {
        let _ = write!(s, "{x:02x}");
        s
    })
}

/// What a device works with: the vault's address and token for the server, and
/// the key that never leaves the device.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct VaultKeys {
    pub(crate) vault_id: String,
    pub(crate) auth_token: String,
    pub(crate) enc_key: [u8; 32],
}

impl fmt::Debug for VaultKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("VaultKeys(gizli)")
    }
}

#[cfg(test)]
mod tests {
    use super::{check, CodeError, PairingCode, ALPHABET, CHECK, DATA};

    #[test]
    fn a_code_survives_being_typed() {
        for bytes in [[0; 16], [255; 16], *b"0123456789abcdef"] {
            let code = PairingCode(bytes);
            let text = code.text();
            assert_eq!(text.len(), 2 + 7 * 5, "{text}");
            assert!(text.starts_with("TS-"));
            assert_eq!(PairingCode::parse(&text), Ok(code.clone()));
            assert_eq!(PairingCode::parse(&text.to_lowercase().replace('-', " ")), Ok(code.clone()));
            assert_eq!(PairingCode::parse(&text[3..]), Ok(code.clone()), "without the prefix");
            assert_eq!(PairingCode::parse(&text.replace('0', "o").replace('1', "l")), Ok(code));
        }
        let (a, b) = (PairingCode::generate().unwrap(), PairingCode::generate().unwrap());
        assert_ne!(a, b);
        assert_eq!(PairingCode::parse(&a.text()), Ok(a));
    }

    #[test]
    fn every_single_typo_and_swap_is_caught() {
        let text: Vec<u8> = PairingCode(*b"\x91\x07kvault\x00\xfe\x10\x20~q9!").text().replace("TS-", "").replace('-', "").into_bytes();
        assert_eq!(text.len(), DATA + CHECK);
        let read = |t: &[u8]| PairingCode::parse(std::str::from_utf8(t).unwrap());
        assert!(read(&text).is_ok());
        for i in 0..text.len() {
            for &c in ALPHABET {
                let mut t = text.clone();
                t[i] = c;
                assert_eq!(read(&t).is_ok(), c == text[i], "character {i}");
            }
            for j in 0..i {
                let mut t = text.clone();
                t.swap(i, j);
                assert_eq!(read(&t).is_ok(), text[i] == text[j], "swapped {i} and {j}");
            }
        }
        assert_eq!(read(&text[1..]), Err(CodeError::Length));
        assert_eq!(PairingCode::parse(""), Err(CodeError::Length));
        assert_eq!(PairingCode::parse(&"ş".repeat(28)), Err(CodeError::Character));
        assert_eq!(PairingCode::parse(&"U".repeat(28)), Err(CodeError::Character));
        assert!(check(&[31; DATA]) < 1024);
    }

    #[test]
    fn what_the_server_sees_does_not_hold_the_code() {
        let code = PairingCode(*b"0123456789abcdef");
        let k = code.keys().unwrap();
        // Fixed: another platform has to find the same vault. Checked against
        // an independent HKDF (Python's hmac).
        assert_eq!(k.vault_id, "56373a6ef6beefc59589af71bb89bc79a6b925f13525796363b9cbd78ff34d26");
        assert_eq!(k.auth_token, "85459d7c926ac4c2156ba5d6f9fa6a9f560704534f72c5891b188b1a6b544670");
        assert_eq!(super::hex(&k.enc_key), "fcdcd38bc39419305fafb96dc7b2ef7c046bd6d8967d31b7d9d2504425f4f6fa");
        let raw = super::hex(&code.0);
        for seen in [&k.vault_id, &k.auth_token] {
            assert!(!seen.contains(&raw) && !raw.contains(seen.as_str()));
            assert!(!seen.contains(&super::hex(&k.enc_key)));
        }
        // One bit more or less gives another vault altogether.
        let mut near = code.clone();
        near.0[15] ^= 1;
        let n = near.keys().unwrap();
        let same = k.vault_id.bytes().zip(n.vault_id.bytes()).filter(|(a, b)| a == b).count();
        assert!(same < 20, "{same} of 64");
        assert_eq!(format!("{code:?} {k:?}"), "PairingCode(gizli) VaultKeys(gizli)");
    }
}
