//! Which of two versions is newer.

use std::cmp::Ordering;

/// Compares versions such as `1.2.0`, `v1.3.0-beta.2`, `2026.01.31`, or `100`.
///
/// Follows Semantic Versioning: numbers count before text, `1.0.0-beta` comes before `1.0.0`, and
/// anything after a `+` does not matter. It never fails: missing parts and parts that are not
/// numbers count as zero, and there may be any number of parts.
#[must_use]
pub fn compare_versions(left: &str, right: &str) -> Ordering {
    let (left_numbers, left_stage) = split(left);
    let (right_numbers, right_stage) = split(right);
    left_numbers
        .cmp(&right_numbers)
        .then_with(|| match (left_stage, right_stage) {
            (None, None) => Ordering::Equal,
            (None, Some(_)) => Ordering::Greater,
            (Some(_), None) => Ordering::Less,
            (Some(left), Some(right)) => compare_stages(left, right),
        })
}

/// Returns whether `candidate` is newer than `current`, see [`compare_versions`].
#[must_use]
pub fn is_newer(candidate: &str, current: &str) -> bool {
    compare_versions(candidate, current).is_gt()
}

/// Splits a version into its numbers and what follows the first `-`.
fn split(version: &str) -> (Vec<u128>, Option<&str>) {
    let version = version.trim();
    let version = version.strip_prefix(['v', 'V']).unwrap_or(version);
    let version = version.split('+').next().unwrap_or_default();
    let (numbers, stage) = match version.split_once('-') {
        Some((numbers, stage)) => (numbers, Some(stage).filter(|stage| !stage.is_empty())),
        None => (version, None),
    };
    let mut numbers: Vec<u128> = numbers
        .split('.')
        .map(|part| part.trim().parse().unwrap_or(0))
        .collect();
    // `1.0` and `1` are the same version.
    while numbers.last() == Some(&0) {
        numbers.pop();
    }
    (numbers, stage)
}

fn compare_stages(left: &str, right: &str) -> Ordering {
    let (mut left, mut right) = (left.split('.'), right.split('.'));
    loop {
        let (left, right) = match (left.next(), right.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(left), Some(right)) => (left, right),
        };
        let order = match (left.parse::<u128>(), right.parse::<u128>()) {
            (Ok(left), Ok(right)) => left.cmp(&right),
            (Ok(_), Err(_)) => Ordering::Less,
            (Err(_), Ok(_)) => Ordering::Greater,
            (Err(_), Err(_)) => left.cmp(right),
        };
        if order.is_ne() {
            return order;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_in_order() {
        let ordered = [
            "0.9.10",
            "1.0.0-alpha",
            "1.0.0-alpha.1",
            "1.0.0-alpha.beta",
            "1.0.0-beta",
            "1.0.0-beta.2",
            "1.0.0-beta.11",
            "1.0.0-rc.1",
            "1.0.0",
            "1.0.0.1",
            "1.0.1",
            "1.2",
            "1.10",
            "2",
            "100",
            "2025.12.31",
            "2026.01.02",
            "20260131000000",
        ];
        for (index, older) in ordered.iter().enumerate() {
            assert_eq!(compare_versions(older, older), Ordering::Equal);
            for newer in &ordered[index + 1..] {
                assert!(is_newer(newer, older), "{newer} is newer than {older}");
                assert!(!is_newer(older, newer), "{older} is older than {newer}");
            }
        }
    }

    #[test]
    fn spelling_does_not_matter() {
        for (left, right) in [
            ("1.2.0", "v1.2"),
            ("V1.2.0+build.5", " 1.2.0+build.6 "),
            ("1.2.0-", "1.2.0"),
            ("unknown", "0"),
            ("", "0.0"),
        ] {
            assert_eq!(
                compare_versions(left, right),
                Ordering::Equal,
                "{left} {right}"
            );
        }
        assert!(is_newer("0.0.1", "dev"), "a release beats a private build");
    }
}
