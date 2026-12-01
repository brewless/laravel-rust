//! Comparing secrets without telling how much of one was right.

/// Whether two strings are the same, in time that depends only on the length of what was given.
///
/// Like PHP's `hash_equals`: a different length is a different secret, and for the same length
/// every byte is compared, whichever one differs first.
#[must_use]
pub fn same(known: &str, given: &str) -> bool {
    let (known, given) = (known.as_bytes(), given.as_bytes());

    if known.len() != given.len() {
        return false;
    }

    let mut difference = 0u8;
    for (a, b) in known.iter().zip(given) {
        difference |= a ^ b;
    }

    std::hint::black_box(difference) == 0
}

/// Whether what was given is one of the secrets. Every secret is compared and none cuts the loop
/// short, so the answer costs the same work whichever one matched.
#[must_use]
pub fn accepted(secrets: &[String], given: &str) -> bool {
    let mut accepted = false;

    for secret in secrets {
        accepted = same(secret, given) || accepted;
    }

    accepted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_secret_is_the_same() {
        assert!(same("test-secret", "test-secret"));
        assert!(same("", ""));
    }

    #[test]
    fn another_secret_is_not() {
        assert!(!same("test-secret", "test-secreT"));
        assert!(!same("test-secret", "Test-secret"));
        assert!(!same("test-secret", "test-secret "));
        assert!(!same("test-secret", ""));
        assert!(!same("", "x"));
    }

    #[test]
    fn either_of_two_secrets_is_accepted() {
        let secrets = vec!["new".to_owned(), "old".to_owned()];

        assert!(accepted(&secrets, "new"));
        assert!(accepted(&secrets, "old"));
        assert!(!accepted(&secrets, "older"));
        assert!(!accepted(&[], ""));
    }
}
