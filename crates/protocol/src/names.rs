use std::fmt;

use serde::{Deserialize, Serialize};

const NAME_LENGTH_MIN: usize = 1;
const NAME_LENGTH_MAX: usize = 64;

/// A single-segment repository name.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct RepositoryName(String);

impl TryFrom<String> for RepositoryName {
    type Error = InvalidRepositoryName;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        validate_name(&name)?;
        Ok(Self(name))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidRepositoryName(pub String);

impl fmt::Display for InvalidRepositoryName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for InvalidRepositoryName {}

impl RepositoryName {
    pub fn parse(name: &str) -> Result<Self, InvalidRepositoryName> {
        validate_name(name)?;
        Ok(Self(name.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RepositoryName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl AsRef<str> for RepositoryName {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

fn validate_name(name: &str) -> Result<(), InvalidRepositoryName> {
    if name == "." || name == ".." {
        return Err(InvalidRepositoryName(format!(
            "repository name {name:?} is not allowed"
        )));
    }
    if !(NAME_LENGTH_MIN..=NAME_LENGTH_MAX).contains(&name.len()) {
        return Err(InvalidRepositoryName(format!(
            "repository name must be {NAME_LENGTH_MIN} to {NAME_LENGTH_MAX} characters"
        )));
    }
    let bytes = name.as_bytes();
    if !bytes.iter().all(|&byte| {
        byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'_' | b'-')
    }) || !bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        || !bytes.last().is_some_and(u8::is_ascii_alphanumeric)
    {
        return Err(InvalidRepositoryName(format!(
            "invalid repository name {name:?}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn valid_repository_name_strategy() -> impl Strategy<Value = String> {
        prop_oneof![
            "[a-z0-9]",
            (
                "[a-z0-9]",
                proptest::collection::vec("[a-z0-9._-]", 0..=62),
                "[a-z0-9]",
            )
                .prop_map(|(first, middle, last)| format!("{first}{}{last}", middle.concat())),
        ]
    }

    #[test]
    fn accepts_valid_names() {
        for name in [
            "a",
            "0",
            "z9",
            "a.b",
            "a_b",
            "a-b",
            "foo.bar-baz_1",
            &"a".repeat(64),
        ] {
            let parsed = RepositoryName::parse(name).expect("valid name");
            assert_eq!(parsed.as_str(), name);
            assert_eq!(parsed.to_string(), name);
            assert_eq!(parsed.as_ref(), name);
        }
    }

    #[test]
    fn deserialization_enforces_the_repository_name_grammar() {
        assert!(serde_json::from_str::<RepositoryName>(r#""a/b""#).is_err());
        assert_eq!(
            serde_json::from_str::<RepositoryName>(r#""a.b""#)
                .unwrap()
                .as_str(),
            "a.b"
        );
    }

    #[test]
    fn rejects_invalid_names() {
        for name in [
            "",
            ".",
            "..",
            "-foo",
            "foo-",
            "_foo",
            "foo_",
            ".foo",
            "foo.",
            "Foo",
            "foo/bar",
            "foo bar",
            &"a".repeat(65),
            "café",
        ] {
            assert!(
                RepositoryName::parse(name).is_err(),
                "expected rejection for {name:?}"
            );
        }
    }

    proptest! {
        #[test]
        fn accepts_generated_valid_names(name in valid_repository_name_strategy()) {
            let parsed = RepositoryName::parse(&name).expect("valid name");
            prop_assert_eq!(parsed.as_str(), name.as_str());
            let display = parsed.to_string();
            prop_assert_eq!(display.as_str(), name.as_str());
            prop_assert_eq!(parsed.as_ref(), name.as_str());
            prop_assert_eq!(RepositoryName::parse(parsed.as_str()).unwrap(), parsed);
        }

        #[test]
        fn arbitrary_names_parse_exactly_when_they_match_the_grammar(name in ".{0,80}") {
            let expected = (1..=64).contains(&name.len())
                && name != "."
                && name != ".."
                && name.bytes().all(|byte| {
                    byte.is_ascii_lowercase()
                        || byte.is_ascii_digit()
                        || matches!(byte, b'.' | b'_' | b'-')
                })
                && name.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
                && name.as_bytes().last().is_some_and(u8::is_ascii_alphanumeric);
            prop_assert_eq!(RepositoryName::parse(&name).is_ok(), expected);
        }
    }
}
