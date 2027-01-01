//! Shared lowercase DNS syntax. Callers own field-specific limits and normalization.
pub(crate) fn valid_dns_label(value: &str) -> bool {
    (1..=63).contains(&value.len())
        && !value.starts_with('-')
        && !value.ends_with('-')
        && value
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
}

pub(crate) fn valid_dns_subdomain(value: &str) -> bool {
    value.len() <= 253 && value.split('.').all(valid_dns_label)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resource_labels_and_subdomains() {
        for name in ["", "-a", "a-", "A", "a_b", "域", ".a", "a.", "a..b", "a.-b"] {
            assert!(!valid_dns_subdomain(name), "{name}");
        }
        assert!(valid_dns_label("0"));
        assert!(valid_dns_subdomain("1.a--b"));
        assert!(!valid_dns_label("a.b"));
        assert!(!valid_dns_subdomain(&"a".repeat(64)));
        let longest = format!("{}{}", "a".repeat(63), ".a".repeat(95));
        assert!(valid_dns_subdomain(&longest));
        assert!(!valid_dns_subdomain(&format!("{longest}a")));
    }
}
