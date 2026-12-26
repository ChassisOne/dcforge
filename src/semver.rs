//! The parts of `semver` that are needed for the tags of Features.

use std::cmp::Ordering;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    numbers: [u64; 3],
    pre: Vec<Identifier>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Identifier {
    Number(u64),
    Text(String),
}

fn number(s: &str) -> Option<u64> {
    const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;
    let valid = s == "0" || !s.starts_with('0');
    let digits = !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let n = (valid && digits).then(|| s.parse().ok()).flatten()?;
    (n <= MAX_SAFE_INTEGER).then_some(n)
}

fn identifiers(s: &str) -> Option<Vec<Identifier>> {
    let valid = |b: u8| b.is_ascii_alphanumeric() || b == b'-';
    s.split('.')
        .map(|part| {
            if part.is_empty() || !part.bytes().all(valid) {
                None
            } else if part.bytes().all(|b| b.is_ascii_digit()) {
                number(part).map(Identifier::Number)
            } else {
                Some(Identifier::Text(part.to_owned()))
            }
        })
        .collect()
}

fn strip_prefix(s: &str) -> &str {
    let s = s.trim();
    s.strip_prefix('v').unwrap_or(s)
}

/// Splits off the prerelease, ignoring build metadata.
fn split(s: &str) -> (&str, Option<&str>) {
    let s = s.split('+').next().unwrap_or("");
    match s.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (s, None),
    }
}

impl Version {
    pub fn parse(s: &str) -> Option<Self> {
        if s.len() > 256 {
            return None;
        }
        let (core, pre) = split(strip_prefix(s));
        let numbers: Vec<_> = core.split('.').map(number).collect::<Option<_>>()?;
        Some(Version {
            numbers: numbers.try_into().ok()?,
            pre: pre.map_or(Some(Vec::new()), identifiers)?,
        })
    }

    pub fn is_at_least(&self, major: u64, minor: u64) -> bool {
        self.numbers >= [major, minor, 0]
    }

    pub fn major(&self) -> u64 {
        self.numbers[0]
    }

    pub fn minor(&self) -> u64 {
        self.numbers[1]
    }

    /// Whether a tag like `1`, `1.2`, `1.x` or `1.2.3` includes this version.
    pub fn satisfies(&self, range: &str) -> bool {
        if range.is_empty() {
            return self.pre.is_empty();
        }
        let (core, pre) = split(strip_prefix(range));
        let mut parts = Vec::new();
        let mut any = false;
        for part in core.split('.') {
            let is_wildcard = matches!(part, "x" | "X" | "*");
            any |= is_wildcard;
            match number(part) {
                _ if is_wildcard => {}
                Some(n) if !any => parts.push(n),
                _ => return false,
            }
        }
        if core.split('.').count() > 3 {
            return false;
        }
        let Some(pre) = pre.map_or(Some(Vec::new()), identifiers) else {
            return false;
        };
        if parts.len() == 3 {
            // Exact, so a prerelease only matches itself.
            return self.numbers == parts[..] && self.pre == pre;
        }
        pre.is_empty() && self.pre.is_empty() && self.numbers.starts_with(&parts)
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        // A release is later than its prereleases.
        let by_release = self.pre.is_empty().cmp(&other.pre.is_empty());
        let by_numbers = self.numbers.cmp(&other.numbers);
        by_numbers
            .then(by_release)
            .then_with(|| self.pre.cmp(&other.pre))
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_versions() {
        for valid in ["1.2.3", "v1.2.3", "1.2.3-a.1", "1.2.3-a-b+x"] {
            assert!(Version::parse(valid).is_some(), "{valid}");
        }
        for invalid in [
            "1", "1.2", "=1.2.3", "V1.2.3", "latest", "1.2.3.4", "01.2.3", "1.2.3-", "1.2.3-01", "",
        ] {
            assert!(Version::parse(invalid).is_none(), "{invalid}");
        }
    }

    #[test]
    fn orders_versions() {
        let sorted = [
            "1.0.0-1",
            "1.0.0-2",
            "1.0.0-10",
            "1.0.0-a",
            "1.0.0-a.1",
            "1.0.0",
            "1.2.0",
            "1.10.0",
        ];
        for pair in sorted.windows(2) {
            assert!(
                Version::parse(pair[0]) < Version::parse(pair[1]),
                "{pair:?}"
            );
        }
    }

    #[test]
    fn matches_ranges() {
        let satisfies = |v: &str, range: &str| Version::parse(v).unwrap().satisfies(range);
        for range in ["1", "1.2", "1.2.3", "v1", "1.x", "1.2.x", "x", ""] {
            assert!(satisfies("1.2.3", range), "{range}");
        }
        for range in [
            "2", "1.3", "1.2.4", "latest", "1.x.3", "1.2.3.4", "1-dev", "0",
        ] {
            assert!(!satisfies("1.2.3", range), "{range}");
        }
        assert!(!satisfies("1.2.3-a", "1"));
        assert!(satisfies("1.2.3-a", "1.2.3-a"));
        assert!(!satisfies("1.2.3-b", "1.2.3-a"));
    }
}
