//! Administrative validation for typed feeds. Package protocols own their identity rules.

use onepack_core::auth::InvalidName;
use onepack_core::{FeedFormat, PublishPattern};

/// Validate the grant at both administrative entry points before it reaches storage.
pub fn publish_pattern(format: FeedFormat, raw: &str) -> Result<PublishPattern, InvalidName> {
    let body = raw.strip_suffix('*').unwrap_or(raw);
    let invalid = || InvalidName(raw.to_owned());
    match format {
        FeedFormat::NuGet => {
            if raw.len() > 101 || raw.contains(['@', '/']) {
                return Err(invalid());
            }
        }
        FeedFormat::Npm => {
            // The generic pattern parser checks the separator and wildcard positions.
            if !body.is_ascii()
                || body.bytes().any(|c| c.is_ascii_uppercase())
                || body
                    .trim_start_matches('@')
                    .split('/')
                    .any(|part| part.starts_with(['.', '_']))
            {
                return Err(invalid());
            }
        }
        FeedFormat::PyPi if raw != "*" => {
            // Match a normalized PEP 503 key, including a possible prefix separator.
            if body.len() > 100
                || !body.starts_with(|c: char| c.is_ascii_alphanumeric())
                || !raw.ends_with('*') && !body.ends_with(|c: char| c.is_ascii_alphanumeric())
            {
                return Err(invalid());
            }
            let mut normalized = String::new();
            for c in body.chars() {
                match c {
                    '-' | '_' | '.' => {
                        if !normalized.ends_with('-') {
                            normalized.push('-');
                        }
                    }
                    c if c.is_ascii_alphanumeric() => normalized.push(c.to_ascii_lowercase()),
                    _ => return Err(invalid()),
                }
            }
            if raw.ends_with('*') {
                normalized.push('*');
            }
            return PublishPattern::parse(&normalized);
        }
        FeedFormat::PyPi => {}
    }
    PublishPattern::parse(raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns_are_scoped_to_the_feed_format() {
        use FeedFormat::*;
        let scoped = publish_pattern(Npm, "@acme/*").unwrap();
        assert!(scoped.matches("@acme/widgets"));
        assert!(!scoped.matches("@other/widgets"));
        for bad in [
            "@acme/",
            "@acme",
            "acme/widgets",
            "@acme/a/b",
            "Bad",
            "_bad",
            "@org/..",
        ] {
            assert!(publish_pattern(Npm, bad).is_err(), "{bad}");
        }
        for format in [NuGet, PyPi] {
            assert!(publish_pattern(format, "@acme/*").is_err());
        }
        assert!(
            publish_pattern(PyPi, "Hemia._-*")
                .unwrap()
                .matches("hemia-core")
        );
        assert!(
            publish_pattern(PyPi, "Hemia.Logging")
                .unwrap()
                .matches("hemia-logging")
        );
        assert!(
            publish_pattern(NuGet, "Hemia.Logging")
                .unwrap()
                .matches("hemia.logging")
        );
    }
}
