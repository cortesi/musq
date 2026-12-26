//! Authenticate continuation positions across execs in one host process.

use std::{
    hash::{Hash, Hasher},
    sync::LazyLock,
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use musq::Selection;

use crate::{Error, Result};

/// A restart invalidates every cursor. No reader or transaction survives in
/// this key.
static KEY: LazyLock<Result<[u8; blake3::KEY_LEN]>> = LazyLock::new(|| {
    let mut key = [0; blake3::KEY_LEN];
    getrandom::fill(&mut key).map_err(|_| Error::Entropy)?;
    Ok(key)
});

/// Stream the private identity into BLAKE3. The cursor uses the entire digest.
struct Identity(blake3::Hasher);

impl Hasher for Identity {
    fn write(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }

    fn finish(&self) -> u64 {
        let mut prefix = [0; 8];
        self.0.finalize_xof().fill(&mut prefix);
        u64::from_le_bytes(prefix)
    }
}

/// Hash the full typed facts and guidance without reducing them to 64 bits.
pub fn version(facts: impl Hash) -> blake3::Hash {
    let mut identity = Identity(blake3::Hasher::new());
    facts.hash(&mut identity);
    identity.0.finalize()
}

/// A 64-bit offset followed by the full authentication tag.
const PAYLOAD_LEN: usize = 8 + blake3::OUT_LEN;
/// Budget the unpadded base64 position and authentication tag.
pub const TOKEN_LEN: usize = (PAYLOAD_LEN * 8).div_ceil(6);

/// The issuer must check current authority and resolve the selection on the
/// pinned read before it constructs this context. A cursor grants no access.
pub struct Cursor(blake3::Hash);

impl Cursor {
    /// Identify the source and grant independently of the rendered document.
    /// Include the catalog and document versions. Omit page size from the
    /// request.
    pub fn new(
        source: &[u8],
        selection: &Selection,
        operation: &str,
        request: &[u8],
        version: &[u8],
    ) -> Result<Self> {
        if source.is_empty() || operation.is_empty() || version.is_empty() {
            return Err(Error::MissingSource);
        }
        let key = KEY.as_ref().map_err(Clone::clone)?;
        let mut identity = Identity(blake3::Hasher::new_keyed(key));
        (source, selection, operation, request, version).hash(&mut identity);
        Ok(Self(identity.0.finalize()))
    }

    /// Only a public byte or item offset and its tag enter the token.
    pub fn issue(&self, position: usize) -> String {
        let offset = (position as u64).to_le_bytes();
        let tag = blake3::keyed_hash(self.0.as_bytes(), &offset);
        let mut payload = [0; PAYLOAD_LEN];
        payload[..8].copy_from_slice(&offset);
        payload[8..].copy_from_slice(tag.as_bytes());
        URL_SAFE_NO_PAD.encode(payload)
    }

    /// Return the offset only after authentication. The caller checks the
    /// document boundary before it slices text or entries.
    pub fn resume(&self, token: &str) -> Result<usize> {
        let mut payload = [0; PAYLOAD_LEN];
        if token.len() != TOKEN_LEN
            || URL_SAFE_NO_PAD.decode_slice(token, &mut payload) != Ok(PAYLOAD_LEN)
        {
            return Err(Error::StaleSelection);
        }
        let (offset, tag) = payload
            .split_first_chunk::<8>()
            .ok_or(Error::StaleSelection)?;
        if blake3::keyed_hash(self.0.as_bytes(), offset) != *tag {
            return Err(Error::StaleSelection);
        }
        usize::try_from(u64::from_le_bytes(*offset)).map_err(|_| Error::StaleSelection)
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use musq::{
        Musq, QuerySurface, ReadOnlySandbox, SandboxQueryOptions, Scope, Selection, Value, query,
    };

    use super::Cursor;
    use crate::Error;

    /// Resolve a fresh selection with the same public projection for every
    /// tenant.
    async fn selected(path: &Path, tenant: i64) -> Selection {
        let surface = QuerySurface::builder()
            .table("items")
            .columns(["name"])
            .scope_tables(
                ["items"],
                Scope::equal(
                    "tenant",
                    Value::Integer {
                        value: tenant,
                        type_info: None,
                    },
                ),
            )
            .build()
            .unwrap();
        ReadOnlySandbox::from_surface(path, false, surface)
            .selection(&SandboxQueryOptions::new())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn resume_checks_private_scope_across_opens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.db");
        let pool = Musq::new()
            .create_if_missing(true)
            .open(&path)
            .await
            .unwrap();
        query("CREATE TABLE items(tenant INTEGER, name TEXT)")
            .execute(&pool)
            .await
            .unwrap();
        let bind = |selection: &Selection| {
            Cursor::new(b"source", selection, "schema_sql", b"", b"same document").unwrap()
        };
        let token = bind(&selected(&path, 1).await).issue(897);
        assert_eq!(bind(&selected(&path, 1).await).resume(&token).unwrap(), 897);
        assert_eq!(
            bind(&selected(&path, 2).await).resume(&token).unwrap_err(),
            Error::StaleSelection
        );
    }

    #[test]
    fn resume_binds_each_request_field() {
        let selection = Selection::default();
        let bind = |source: &str, operation: &str, request: &str, version: &str| {
            Cursor::new(
                source.as_bytes(),
                &selection,
                operation,
                request.as_bytes(),
                version.as_bytes(),
            )
            .unwrap()
        };
        let token = bind("original", "catalog", "prefix", "v1").issue(5);
        for changed in [
            bind("replacement", "catalog", "prefix", "v1"),
            bind("original", "describe", "prefix", "v1"),
            bind("original", "catalog", "other", "v1"),
            bind("original", "catalog", "prefix", "v2"),
            bind("original", "catalog", "prefixv", "1"),
        ] {
            assert_eq!(changed.resume(&token).unwrap_err(), Error::StaleSelection);
        }
    }

    #[test]
    fn resume_rejects_changed_offset_tag_and_malformed_tokens() {
        let selection = Selection::default();
        let cursor = Cursor::new(b"db", &selection, "catalog", b"", b"v1").unwrap();
        let token = cursor.issue(usize::MAX);
        assert_eq!(token.len(), super::TOKEN_LEN);
        assert_eq!(cursor.resume(&token).unwrap(), usize::MAX);
        for i in [0, 20] {
            let mut changed = token.clone();
            changed.replace_range(
                i..=i,
                if token.as_bytes()[i] == b'A' {
                    "B"
                } else {
                    "A"
                },
            );
            assert!(cursor.resume(&changed).is_err());
        }
        for invalid in [
            "",
            &token[1..],
            &format!("{token}="),
            &"!".repeat(super::TOKEN_LEN),
        ] {
            assert!(cursor.resume(invalid).is_err());
        }
        assert!(Cursor::new(b"", &selection, "catalog", b"", b"v1").is_err());
    }
}
