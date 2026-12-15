use crate::memory::Ctx;
use serde::Deserialize;
use sha2::{Digest, Sha256};

/// Constant-time comparison of a presented secret with the expected one (length is not hidden).
/// The token of an `Authorization: Bearer <token>` value. The scheme matches
/// case-insensitively (RFC 9110 section 11.1: `bearer x` and `BEARER x` are valid) and may be
/// followed by more than one space.
pub fn bearer(v: &str) -> Option<&str> {
    let (scheme, rest) = v.trim_start().split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then(|| rest.trim())
        .filter(|t| !t.is_empty())
}

pub fn token_matches(given: &str, expected: &str) -> bool {
    given.len() == expected.len()
        && given
            .bytes()
            .zip(expected.bytes())
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0
}

#[derive(Deserialize, Clone)]
pub struct TokenEntry {
    pub sha256: String,
    pub actor: String,
    pub scopes: Vec<String>,
    #[serde(default)]
    pub projects: Vec<String>,
}

impl TokenEntry {
    fn ctx(&self, run_id: Option<String>) -> Ctx {
        Ctx {
            actor: self.actor.clone(),
            scopes: self.scopes.clone(),
            projects: self.projects.clone(),
            run_id,
        }
    }
}

#[derive(Default, Clone)]
pub struct Tokens(pub Vec<TokenEntry>);

impl Tokens {
    pub fn load(path: &str) -> Result<Self, String> {
        let s = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
        Ok(Self(serde_json::from_str(&s).map_err(|e| e.to_string())?))
    }

    /// Resolve an `Authorization: Bearer` header value to a request context.
    pub fn resolve(&self, header: Option<&str>, run_id: Option<String>) -> Option<Ctx> {
        let tok = bearer(header?)?;
        let h = hex::encode(Sha256::digest(tok.as_bytes()));
        self.0.iter().find(|t| t.sha256 == h).map(|t| t.ctx(run_id))
    }
}

#[cfg(test)]
mod tests {
    use super::{bearer, token_matches};

    #[test]
    fn bearer_scheme_is_case_insensitive() {
        assert_eq!(bearer("Bearer abc"), Some("abc"));
        assert_eq!(bearer("bearer abc"), Some("abc"));
        assert_eq!(bearer("BEARER   abc "), Some("abc"));
        assert_eq!(bearer("Basic abc"), None);
        assert_eq!(bearer("Bearer "), None);
        assert_eq!(bearer("Bearerabc"), None);
    }

    #[test]
    fn token_compare() {
        assert!(token_matches("abcdefghijklmnop", "abcdefghijklmnop"));
        assert!(!token_matches("abcdefghijklmnoq", "abcdefghijklmnop"));
        assert!(!token_matches("short", "abcdefghijklmnop"));
        assert!(!token_matches("", "abcdefghijklmnop"));
    }
}
