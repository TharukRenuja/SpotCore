//! Validated executable stems, independent of user-facing application names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HelperNames {
    engine: String,
    native: String,
}
impl Default for HelperNames {
    fn default() -> Self {
        Self {
            engine: "spotcore-qt-engine".into(),
            native: "spotcore-native".into(),
        }
    }
}
impl HelperNames {
    /// Uses a portable lowercase app ID, never a path or a display name.
    pub fn for_app(id: &str) -> Result<Self, crate::Error> {
        if id.is_empty()
            || id.len() > 64
            || !id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            || !id.as_bytes()[0].is_ascii_lowercase()
        {
            return Err(crate::Error::InvalidInput(
                "helper app ID must start with a lowercase letter and contain only lowercase letters, digits or hyphens (maximum 64 bytes)",
            ));
        }
        Ok(Self {
            engine: format!("{id}-engine"),
            native: format!("{id}-native"),
        })
    }
    pub fn engine(&self) -> &str {
        &self.engine
    }
    pub fn native(&self) -> &str {
        &self.native
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn names_are_portable_and_cannot_escape_the_install_directory() {
        let names = HelperNames::for_app("spotdesk").unwrap();
        assert_eq!(names.engine(), "spotdesk-engine");
        assert_eq!(names.native(), "spotdesk-native");
        for id in ["", "../app", "a/b", "A", "-app", "a.exe", "a\\b"] {
            assert!(HelperNames::for_app(id).is_err(), "{id}");
        }
    }
}
