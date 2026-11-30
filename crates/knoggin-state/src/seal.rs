// SPDX-License-Identifier: AGPL-3.0-only
//! The field key and what is derived from it: sealing personal fields, the HMACs of the
//! index items, and the login cookie's key. Also the sealing of whole items with the state
//! key, which the Postgres and DynamoDB backends apply to every document.
//!
//! A sealed value is `v1.<nonce>.<ciphertext and tag>`, both in base64url without padding,
//! under AES-256-GCM-SIV with a random 12-byte nonce. Under GCM-SIV a repeated nonce shows
//! only whether two values are equal, so keys that are never replaced may seal forever.

use std::fmt;

use aws_lc_rs::aead::{AES_256_GCM_SIV, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use aws_lc_rs::hmac;
use aws_lc_rs::rand::SystemRandom;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use knoggin_crypto::DataKey;
use zeroize::Zeroizing;

use crate::db::StateError;

const PREFIX: &str = "v1.";

/// HKDF info of the key that seals state items.
pub const ITEM_KEY_INFO: &[u8] = b"knoggin-state-item-v1";
/// The first byte of a sealed item. Any other value does not open: the room kept for a later
/// format, for example one that defends against an older copy of an item put back.
const ITEM_FORMAT: u8 = 1;
const ITEM_LABEL: &[u8] = b"knoggin-state-item-v1";
const TAG_LEN: usize = 16;

/// The associated data of a sealed item: the label, then `pk` and `sk` each after its
/// length as a big-endian u32, then `0x00` without an expiry or `0x01` and the expiry as a
/// big-endian i64.
fn item_aad(pk: &str, sk: &str, expires_ms: Option<i64>) -> Vec<u8> {
    let mut aad = Vec::with_capacity(ITEM_LABEL.len() + 8 + pk.len() + sk.len() + 9);
    aad.extend_from_slice(ITEM_LABEL);
    for part in [pk, sk] {
        // Keys are short; a length past u32 cannot be stored by any backend.
        let len = u32::try_from(part.len()).unwrap_or(u32::MAX);
        aad.extend_from_slice(&len.to_be_bytes());
        aad.extend_from_slice(part.as_bytes());
    }
    match expires_ms {
        None => aad.push(0),
        Some(ms) => {
            aad.push(1);
            aad.extend_from_slice(&ms.to_be_bytes());
        }
    }
    aad
}

/// A sealed item document: the byte 1, a random 12-byte nonce, the AES-256-GCM-SIV
/// ciphertext of the document's JSON text, and the 16-byte tag. The associated data binds
/// the item's key and expiry, so a document cannot move to another item or outlive the
/// expiry it was written with.
pub(crate) fn seal_item(
    key: &DataKey,
    pk: &str,
    sk: &str,
    expires_ms: Option<i64>,
    doc: &serde_json::Value,
) -> Result<Vec<u8>, StateError> {
    let nonce: [u8; NONCE_LEN] = aws_lc_rs::rand::generate(&SystemRandom::new())
        .map_err(|_| StateError::Internal)?
        .expose();
    seal_item_with(key, nonce, pk, sk, expires_ms, doc)
}

fn seal_item_with(
    key: &DataKey,
    nonce: [u8; NONCE_LEN],
    pk: &str,
    sk: &str,
    expires_ms: Option<i64>,
    doc: &serde_json::Value,
) -> Result<Vec<u8>, StateError> {
    let mut out = Vec::with_capacity(1 + NONCE_LEN + 64 + TAG_LEN);
    out.push(ITEM_FORMAT);
    out.extend_from_slice(&nonce);
    let body = 1 + NONCE_LEN;
    serde_json::to_writer(&mut out, doc).map_err(|_| StateError::Internal)?;
    let tag = cipher(key)?
        .seal_in_place_separate_tag(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(item_aad(pk, sk, expires_ms)),
            &mut out[body..],
        )
        .map_err(|_| StateError::Internal)?;
    out.extend_from_slice(tag.as_ref());
    Ok(out)
}

/// Opens a sealed item; anything that does not open is `Corrupt("an item does not open")`,
/// counted in `knoggin_state_items_refused_total`.
#[cfg(test)]
pub(crate) fn open_item(
    key: &DataKey,
    pk: &str,
    sk: &str,
    expires_ms: Option<i64>,
    sealed: &[u8],
) -> Result<serde_json::Value, StateError> {
    open_item_any(std::slice::from_ref(key), pk, sk, expires_ms, sealed)
}

/// Opens a sealed item with the first of `keys` it opens under. Only a key rotation's
/// re-seal mode passes more than one key.
pub(crate) fn open_item_any(
    keys: &[DataKey],
    pk: &str,
    sk: &str,
    expires_ms: Option<i64>,
    sealed: &[u8],
) -> Result<serde_json::Value, StateError> {
    keys.iter()
        .find_map(|key| open_item_inner(key, pk, sk, expires_ms, sealed))
        .ok_or_else(|| {
            metrics::counter!("knoggin_state_items_refused_total").increment(1);
            StateError::Corrupt("an item does not open")
        })
}

/// Whether the schema record, as stored, opens under the item key `key`. A missing one
/// does not.
pub(crate) fn opens_schema(key: &DataKey, schema: Option<&[u8]>) -> bool {
    schema.is_some_and(|s| {
        open_item_inner(key, crate::keys::META, crate::keys::SCHEMA, None, s).is_some()
    })
}

/// A key rotation's re-seal keys from `keys`, the current item key first: the current one,
/// and of the others only the one the schema record still opens under. A rotation seals the
/// schema record again only after every other record, so no other key seals anything it
/// must read, and a key that an earlier rotation replaced opens nothing. Without a schema
/// record, every key.
pub(crate) fn reseal_keys(keys: Vec<DataKey>, schema: Option<&[u8]>) -> Vec<DataKey> {
    if schema.is_none() {
        return keys;
    }
    let mut keys = keys.into_iter();
    let Some(current) = keys.next() else {
        return Vec::new();
    };
    if opens_schema(&current, schema) {
        return vec![current];
    }
    std::iter::once(current)
        .chain(keys.find(|k| opens_schema(k, schema)))
        .collect()
}

fn open_item_inner(
    key: &DataKey,
    pk: &str,
    sk: &str,
    expires_ms: Option<i64>,
    sealed: &[u8],
) -> Option<serde_json::Value> {
    let (&format, rest) = sealed.split_first()?;
    if format != ITEM_FORMAT || rest.len() < NONCE_LEN + TAG_LEN {
        return None;
    }
    let (nonce, body) = rest.split_at(NONCE_LEN);
    let nonce = Nonce::try_assume_unique_for_key(nonce).ok()?;
    let mut buf = Zeroizing::new(body.to_vec());
    let plain = cipher(key)
        .ok()?
        .open_in_place(nonce, Aad::from(item_aad(pk, sk, expires_ms)), &mut buf)
        .ok()?;
    serde_json::from_slice(plain).ok()
}

/// The three keys derived from the field key. `Debug` prints no bytes.
pub struct FieldKeys {
    seal: DataKey,
    index: DataKey,
    login: DataKey,
}

impl FieldKeys {
    /// Derives the seal, index and login keys from the unwrapped field key.
    pub fn new(field_key: &DataKey) -> Self {
        Self {
            seal: field_key.derive(b"knoggin-field-seal-v1"),
            index: field_key.derive(b"knoggin-field-index-v1"),
            login: field_key.derive(b"knoggin-login-v1"),
        }
    }

    /// Seals one field of the item `pk`/`sk`.
    pub(crate) fn seal_field(
        &self,
        pk: &str,
        sk: &str,
        field: &str,
        plain: &str,
    ) -> Result<String, StateError> {
        seal(&self.seal, &field_aad(pk, sk, field), plain.as_bytes())
    }

    /// Opens one sealed field; a value moved to another item or field does not open.
    pub(crate) fn open_field(
        &self,
        pk: &str,
        sk: &str,
        field: &str,
        sealed: &str,
    ) -> Result<String, StateError> {
        let plain = open(&self.seal, &field_aad(pk, sk, field), sealed)?;
        String::from_utf8(plain.to_vec()).map_err(|_| StateError::Corrupt("a sealed field"))
    }

    /// Lower-case hex HMAC-SHA-256 under the index key.
    pub(crate) fn index_hmac(&self, data: &[u8]) -> String {
        let key = hmac::Key::new(hmac::HMAC_SHA256, self.index.expose());
        hex(hmac::sign(&key, data).as_ref())
    }

    /// Seals the login cookie's JSON (associated data `login`).
    pub fn seal_login(&self, plain: &[u8]) -> Result<String, StateError> {
        seal(&self.login, b"login", plain)
    }

    /// Opens a login cookie; anything that does not open is `Corrupt`.
    pub fn open_login(&self, sealed: &str) -> Result<Zeroizing<Vec<u8>>, StateError> {
        open(&self.login, b"login", sealed)
    }
}

impl fmt::Debug for FieldKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("FieldKeys([redacted])")
    }
}

fn field_aad(pk: &str, sk: &str, field: &str) -> Vec<u8> {
    format!("{pk}\n{sk}\n{field}").into_bytes()
}

pub(crate) fn cipher(key: &DataKey) -> Result<LessSafeKey, StateError> {
    UnboundKey::new(&AES_256_GCM_SIV, key.expose())
        .map(LessSafeKey::new)
        .map_err(|_| StateError::Internal)
}

fn seal(key: &DataKey, aad: &[u8], plain: &[u8]) -> Result<String, StateError> {
    let nonce: [u8; NONCE_LEN] = aws_lc_rs::rand::generate(&SystemRandom::new())
        .map_err(|_| StateError::Internal)?
        .expose();
    let mut buf = Zeroizing::new(plain.to_vec());
    cipher(key)?
        .seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(aad),
            &mut *buf,
        )
        .map_err(|_| StateError::Internal)?;
    Ok(format!(
        "{PREFIX}{}.{}",
        URL_SAFE_NO_PAD.encode(nonce),
        URL_SAFE_NO_PAD.encode(&*buf)
    ))
}

fn open(key: &DataKey, aad: &[u8], sealed: &str) -> Result<Zeroizing<Vec<u8>>, StateError> {
    let bad = || StateError::Corrupt("a sealed value does not open");
    let (nonce, body) = sealed
        .strip_prefix(PREFIX)
        .and_then(|rest| rest.split_once('.'))
        .ok_or_else(bad)?;
    let nonce = URL_SAFE_NO_PAD.decode(nonce).map_err(|_| bad())?;
    let nonce = Nonce::try_assume_unique_for_key(&nonce).map_err(|_| bad())?;
    let mut buf = Zeroizing::new(URL_SAFE_NO_PAD.decode(body).map_err(|_| bad())?);
    let len = cipher(key)?
        .open_in_place(nonce, Aad::from(aad), &mut buf)
        .map_err(|_| bad())?
        .len();
    buf.truncate(len);
    Ok(buf)
}

/// Lower-case hex.
pub(crate) fn hex(bytes: &[u8]) -> String {
    use fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Key `[9; 32]`, nonce `[7; 12]`, item `user#a` / `-`, expiry 1,700,000,000,000,
    /// document `{"n":1}`. Checked against an independent AES-256-GCM-SIV.
    const KNOWN_ANSWER: &str =
        "01070707070707070707070707b2f23d612ff6b268ad44b5aeff81b046cc5201f06f7213";

    fn keys() -> FieldKeys {
        FieldKeys::new(&DataKey::from_bytes([9; 32]))
    }

    /// Re-seal mode reads with the current key and the one the schema record still opens
    /// under: never with a key an earlier rotation replaced.
    #[test]
    fn reseal_mode_takes_only_the_key_that_still_seals_the_schema_record() {
        let k = |b: u8| DataKey::from_bytes([b; 32]);
        let schema = |b: u8| {
            seal_item(
                &k(b),
                "meta",
                "schema",
                None,
                &serde_json::json!({ "version": 1 }),
            )
            .unwrap()
        };
        let bytes = |keys: Vec<DataKey>| keys.iter().map(|k| k.expose()[0]).collect::<Vec<_>>();
        // A rotation under way: the schema record is under key 2, which the set replaced
        // with 3; key 1 was replaced by the rotation before.
        let s = schema(2);
        assert_eq!(bytes(reseal_keys(vec![k(3), k(1), k(2)], Some(&s))), [3, 2]);
        assert!(opens_schema(&k(2), Some(&s)) && !opens_schema(&k(3), Some(&s)));
        // Sealed again under the current key: that one alone.
        assert_eq!(
            bytes(reseal_keys(vec![k(3), k(2), k(1)], Some(&schema(3)))),
            [3]
        );
        // Opens under none: the current key alone, and the walk stops at the record.
        assert_eq!(bytes(reseal_keys(vec![k(3), k(2)], Some(&schema(4)))), [3]);
        // No schema record: every key.
        assert_eq!(bytes(reseal_keys(vec![k(3), k(2)], None)), [3, 2]);
        assert!(!opens_schema(&k(3), None));
        // Moved from another item, it opens under nothing.
        let moved = seal_item(&k(3), "meta", "rollout", None, &serde_json::json!({})).unwrap();
        assert!(!opens_schema(&k(3), Some(&moved)));
    }

    #[test]
    fn a_sealed_field_opens_only_where_it_was_sealed() {
        let k = keys();
        let s = k
            .seal_field("user#a", "-", "email", "x@example.com")
            .unwrap();
        assert!(s.starts_with("v1."));
        assert!(!s.contains("example"));
        assert_eq!(
            k.open_field("user#a", "-", "email", &s).unwrap(),
            "x@example.com"
        );
        // Another record, another sort key, another field.
        assert!(k.open_field("user#b", "-", "email", &s).is_err());
        assert!(k.open_field("user#a", "x", "email", &s).is_err());
        assert!(k.open_field("user#a", "-", "name", &s).is_err());
        // Another field key.
        let other = FieldKeys::new(&DataKey::from_bytes([8; 32]));
        assert!(other.open_field("user#a", "-", "email", &s).is_err());
        // A flipped character, a missing prefix, garbage.
        let mut flipped = s.clone().into_bytes();
        let last = flipped.len() - 1;
        flipped[last] = if flipped[last] == b'A' { b'B' } else { b'A' };
        let flipped = String::from_utf8(flipped).unwrap();
        assert!(k.open_field("user#a", "-", "email", &flipped).is_err());
        assert!(k.open_field("user#a", "-", "email", &s[3..]).is_err());
        assert!(k.open_field("user#a", "-", "email", "v1.x.y").is_err());
    }

    #[test]
    fn two_seals_of_one_value_differ() {
        let k = keys();
        let a = k.seal_field("p", "s", "name", "n").unwrap();
        let b = k.seal_field("p", "s", "name", "n").unwrap();
        assert_ne!(a, b);
    }

    fn item_key() -> DataKey {
        DataKey::from_bytes([9; 32])
    }

    #[test]
    fn an_item_opens_only_under_its_own_key_and_expiry() {
        let k = item_key();
        let doc = serde_json::json!({ "user_id": "u", "email": "marker@example.com" });
        let sealed = seal_item(&k, "session#a", "-", Some(1_000), &doc).unwrap();
        assert_eq!(sealed[0], 1);
        let plain_len = serde_json::to_vec(&doc).unwrap().len();
        assert_eq!(sealed.len(), 1 + NONCE_LEN + plain_len + TAG_LEN);
        assert!(!sealed.windows(6).any(|w| w == b"marker"));
        assert_ne!(
            sealed,
            seal_item(&k, "session#a", "-", Some(1_000), &doc).unwrap()
        );
        assert_eq!(
            open_item(&k, "session#a", "-", Some(1_000), &sealed).unwrap(),
            doc
        );
        let refused = |key: &DataKey, pk: &str, sk: &str, exp: Option<i64>, bytes: &[u8]| {
            matches!(
                open_item(key, pk, sk, exp, bytes),
                Err(StateError::Corrupt("an item does not open"))
            )
        };
        // Another pk, another sk, the expiry moved either way or dropped.
        assert!(refused(&k, "session#b", "-", Some(1_000), &sealed));
        assert!(refused(&k, "session#a", "x", Some(1_000), &sealed));
        assert!(refused(&k, "session#a", "-", Some(1_001), &sealed));
        assert!(refused(&k, "session#a", "-", Some(999), &sealed));
        assert!(refused(&k, "session#a", "-", None, &sealed));
        // Another key.
        assert!(refused(
            &DataKey::from_bytes([8; 32]),
            "session#a",
            "-",
            Some(1_000),
            &sealed
        ));
        // A flipped byte anywhere past the format byte, a truncated item, nothing at all.
        for i in 1..sealed.len() {
            let mut flipped = sealed.clone();
            flipped[i] ^= 1;
            assert!(refused(&k, "session#a", "-", Some(1_000), &flipped), "{i}");
        }
        assert!(refused(
            &k,
            "session#a",
            "-",
            Some(1_000),
            &sealed[..sealed.len() - 1]
        ));
        assert!(refused(
            &k,
            "session#a",
            "-",
            Some(1_000),
            &sealed[..1 + NONCE_LEN + TAG_LEN - 1]
        ));
        assert!(refused(&k, "session#a", "-", Some(1_000), &[]));
        // The format byte 0 or 2.
        for format in [0, 2] {
            let mut other = sealed.clone();
            other[0] = format;
            assert!(
                refused(&k, "session#a", "-", Some(1_000), &other),
                "{format}"
            );
        }
        // No expiry is not the expiry 0.
        let open_ended = seal_item(&k, "p", "s", None, &doc).unwrap();
        assert!(open_item(&k, "p", "s", None, &open_ended).is_ok());
        assert!(refused(&k, "p", "s", Some(0), &open_ended));
    }

    #[test]
    fn item_aad_is_length_prefixed() {
        assert_eq!(
            item_aad("ab", "c", None),
            [
                &b"knoggin-state-item-v1"[..],
                &[0, 0, 0, 2],
                b"ab",
                &[0, 0, 0, 1],
                b"c",
                &[0]
            ]
            .concat()
        );
        assert_eq!(
            item_aad("p", "s", Some(-2)),
            [
                &b"knoggin-state-item-v1"[..],
                &[0, 0, 0, 1],
                b"p",
                &[0, 0, 0, 1],
                b"s",
                &[1, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xfe]
            ]
            .concat()
        );
        // The same bytes split differently between pk and sk are different items.
        assert_ne!(item_aad("ab", "c", None), item_aad("a", "bc", None));
        assert_ne!(item_aad("a\n", "b", None), item_aad("a", "\nb", None));
    }

    #[test]
    fn a_sealed_item_matches_its_known_answer() {
        let sealed = seal_item_with(
            &item_key(),
            [7; NONCE_LEN],
            "user#a",
            "-",
            Some(1_700_000_000_000),
            &serde_json::json!({ "n": 1 }),
        )
        .unwrap();
        assert_eq!(hex(&sealed), KNOWN_ANSWER);
        assert_eq!(
            open_item(&item_key(), "user#a", "-", Some(1_700_000_000_000), &sealed).unwrap(),
            serde_json::json!({ "n": 1 })
        );
    }

    #[test]
    fn login_cookie_round_trip_and_hmac_is_hex() {
        let k = keys();
        let s = k.seal_login(b"{\"state\":1}").unwrap();
        assert_eq!(&*k.open_login(&s).unwrap(), b"{\"state\":1}");
        let field = k.seal_field("p", "s", "f", "{\"state\":1}").unwrap();
        assert!(k.open_login(&field).is_err());
        let h = k.index_hmac(b"name");
        assert_eq!(h.len(), 64);
        assert!(
            h.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        );
        assert_ne!(
            h,
            FieldKeys::new(&DataKey::from_bytes([8; 32])).index_hmac(b"name")
        );
        assert_eq!(hex(&[0, 0xab, 0x0f]), "00ab0f");
    }
}
