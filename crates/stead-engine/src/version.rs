//! Deterministic version hashes over an entry point's full source closure.

use std::collections::BTreeMap;
use std::fmt::{self, Write as _};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const VERSION_DOMAIN: &[u8] = b"stead-engine:version:v1\0";

/// Deterministic SHA-256 version hash computed over a Workflow entry point's full source closure
/// (the entry file plus every relative module it imports).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct VersionHash(String);

impl VersionHash {
    /// Returns the 64-character lowercase hexadecimal SHA-256 digest.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Computes a deterministic hash over `entry_path` and every `(canonical_path, source)` pair
    /// in its source closure.
    pub(crate) fn compute(entry_path: &str, sources: &BTreeMap<String, String>) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(VERSION_DOMAIN);
        hash_len_prefixed(&mut hasher, entry_path.as_bytes());
        hasher.update((sources.len() as u64).to_le_bytes());
        for (path, source) in sources {
            hash_len_prefixed(&mut hasher, path.as_bytes());
            hash_len_prefixed(&mut hasher, source.as_bytes());
        }

        let digest = hasher.finalize();
        let mut hex = String::with_capacity(digest.len() * 2);
        for byte in digest {
            let _ = write!(hex, "{byte:02x}");
        }
        Self(hex)
    }
}

fn hash_len_prefixed(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

impl AsRef<str> for VersionHash {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for VersionHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::VersionHash;

    #[test]
    fn hash_is_deterministic_64_hex_chars_and_sensitive_to_closure_changes() {
        let mut closure = BTreeMap::new();
        closure.insert("triage.ts".to_owned(), "export default 1;\n".to_owned());
        closure.insert(
            "_lib/helper.ts".to_owned(),
            "export const x = 1;\n".to_owned(),
        );

        let h1 = VersionHash::compute("triage.ts", &closure);
        let h2 = VersionHash::compute("triage.ts", &closure);
        assert_eq!(h1, h2);
        assert_eq!(h1.as_str().len(), 64);
        assert!(
            h1.as_str()
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        );

        // Modifying an imported file changes the hash.
        let mut modified = closure.clone();
        modified.insert(
            "_lib/helper.ts".to_owned(),
            "export const x = 2;\n".to_owned(),
        );
        assert_ne!(h1, VersionHash::compute("triage.ts", &modified));

        // Moving bytes across a path/content boundary must not collide.
        let mut boundary_a = BTreeMap::new();
        boundary_a.insert("a".to_owned(), "bc".to_owned());
        let mut boundary_b = BTreeMap::new();
        boundary_b.insert("ab".to_owned(), "c".to_owned());
        assert_ne!(
            VersionHash::compute("a", &boundary_a),
            VersionHash::compute("a", &boundary_b)
        );
    }
}
