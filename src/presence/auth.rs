use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fmt;
use std::path::Path;
use subtle::ConstantTimeEq;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Principal {
    machine: String,
}

impl Principal {
    pub fn machine(&self) -> &str {
        &self.machine
    }
}

#[derive(Clone)]
pub struct Authenticator {
    tokens: HashMap<String, [u8; 32]>,
}

impl Authenticator {
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, AuthConfigError> {
        let contents = std::fs::read_to_string(path).map_err(|_| AuthConfigError)?;
        Self::from_toml(&contents)
    }

    pub fn from_toml(contents: &str) -> Result<Self, AuthConfigError> {
        let config: FileConfig = toml::from_str(contents).map_err(|_| AuthConfigError)?;
        if config.machines.is_empty() {
            return Err(AuthConfigError);
        }
        let mut tokens: HashMap<String, [u8; 32]> = HashMap::with_capacity(config.machines.len());
        for registration in config.machines {
            if !valid_machine(&registration.machine) || registration.token_sha256.is_empty() {
                return Err(AuthConfigError);
            }
            let digest = decode_digest(&registration.token_sha256).ok_or(AuthConfigError)?;
            if tokens.contains_key(&registration.machine)
                || tokens
                    .values()
                    .any(|known| bool::from(known.ct_eq(&digest)))
            {
                return Err(AuthConfigError);
            }
            tokens.insert(registration.machine, digest);
        }
        Ok(Self { tokens })
    }

    pub fn authenticate(&self, authorization: &str) -> Result<Principal, AuthError> {
        let (scheme, token) = authorization.split_once(' ').ok_or(AuthError)?;
        if !scheme.eq_ignore_ascii_case("Bearer")
            || token.is_empty()
            || token.chars().any(char::is_whitespace)
        {
            return Err(AuthError);
        }
        let candidate: [u8; 32] = Sha256::digest(token.as_bytes()).into();

        // Check every registered digest so lookup time does not reveal a match.
        let mut matched: Option<&str> = None;
        for (machine, expected) in &self.tokens {
            if bool::from(expected.ct_eq(&candidate)) {
                matched = Some(machine);
            }
        }
        matched
            .map(|machine| Principal {
                machine: machine.to_owned(),
            })
            .ok_or(AuthError)
    }

    pub fn authorize_read(&self, _principal: &Principal) -> Result<(), AuthError> {
        Ok(())
    }

    pub fn authorize_mutation(
        &self,
        principal: &Principal,
        target_machine: &str,
    ) -> Result<(), AuthError> {
        if principal.machine == target_machine {
            Ok(())
        } else {
            Err(AuthError)
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    machines: Vec<Registration>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Registration {
    machine: String,
    token_sha256: String,
}

fn valid_machine(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 63
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value.as_bytes()[value.len() - 1].is_ascii_alphanumeric()
}

fn decode_digest(value: &str) -> Option<[u8; 32]> {
    if value.len() != 64 {
        return None;
    }
    let mut result = [0; 32];
    for (index, pair) in value.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        let high = hex_value(pair[0])?;
        let low = hex_value(pair[1])?;
        result[index] = (high << 4) | low;
    }
    Some(result)
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[derive(Clone, Copy)]
pub struct AuthConfigError;

impl fmt::Display for AuthConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid presence authorization configuration")
    }
}

impl fmt::Debug for AuthConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl std::error::Error for AuthConfigError {}

#[derive(Clone, Copy)]
pub struct AuthError;

impl fmt::Display for AuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("unauthorized")
    }
}

impl fmt::Debug for AuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl std::error::Error for AuthError {}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN_A: &str = "token-for-machine-a";
    const TOKEN_B: &str = "token-for-machine-b";

    fn config() -> String {
        format!(
            "[[machines]]\nmachine = \"a\"\ntoken_sha256 = \"{}\"\n\
             [[machines]]\nmachine = \"b\"\ntoken_sha256 = \"{}\"\n",
            hex_digest(TOKEN_A),
            hex_digest(TOKEN_B)
        )
    }

    fn hex_digest(token: &str) -> String {
        Sha256::digest(token.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    #[test]
    fn enrolled_machine_can_read_fleet_and_mutate_own_record() {
        let auth = Authenticator::from_toml(&config()).unwrap();
        let principal = auth.authenticate(&format!("bEaReR {TOKEN_A}")).unwrap();
        assert_eq!(principal.machine(), "a");
        assert!(auth.authorize_read(&principal).is_ok());
        assert!(auth.authorize_mutation(&principal, "a").is_ok());
    }

    #[test]
    fn rejects_missing_malformed_and_unknown_tokens() {
        let auth = Authenticator::from_toml(&config()).unwrap();
        assert!(auth.authenticate("").is_err());
        assert!(auth.authenticate("Basic abc").is_err());
        assert!(auth.authenticate("Bearer ").is_err());
        assert!(auth.authenticate("Bearer token with space").is_err());
        assert!(auth.authenticate("Bearer unknown").is_err());
    }

    #[test]
    fn denies_cross_machine_mutation_but_allows_fleet_read() {
        let auth = Authenticator::from_toml(&config()).unwrap();
        let principal = auth.authenticate(&format!("Bearer {TOKEN_A}")).unwrap();
        assert!(auth.authorize_read(&principal).is_ok());
        assert!(auth.authorize_mutation(&principal, "b").is_err());
    }

    #[test]
    fn rejects_invalid_empty_and_duplicate_registrations() {
        let invalid = [
            "",
            "[[machines]]\nmachine = \"\"\ntoken_sha256 = \"00\"",
            "[[machines]]\nmachine = \"a\"\ntoken_sha256 = \"\"",
            "[[machines]]\nmachine = \"a\"\ntoken_sha256 = \"nope\"",
            "[[machines]]\nmachine = \"a\"\ntoken_sha256 = \"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"\n[[machines]]\nmachine = \"a\"\ntoken_sha256 = \"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\"",
            "[[machines]]\nmachine = \"a\"\ntoken_sha256 = \"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"\n[[machines]]\nmachine = \"b\"\ntoken_sha256 = \"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"",
        ];
        for value in invalid {
            assert!(Authenticator::from_toml(value).is_err());
        }
    }
}
