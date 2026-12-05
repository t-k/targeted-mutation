//! A type whose `==` and whose order disagree: two releases with the same number are
//! not the same release unless their labels match, and neither is the newer one.

use std::cmp::Ordering;

#[derive(Clone, Copy, Debug)]
pub struct Release {
    pub number: u32,
    pub label: u8,
}

impl PartialEq for Release {
    fn eq(&self, other: &Release) -> bool {
        self.number == other.number && self.label == other.label
    }
}

impl PartialOrd for Release {
    fn partial_cmp(&self, other: &Release) -> Option<Ordering> {
        self.number.partial_cmp(&other.number)
    }
}

/// Whether `ours` is to be replaced by `theirs`. Inside the guard the two can still
/// compare as equal in order: `theirs > ours` and `theirs >= ours` are not the same.
pub fn supersedes(theirs: Release, ours: Release) -> bool {
    if theirs != ours {
        return theirs > ours;
    }
    false
}

/// The same type under the name of a float: it is still not a number.
pub mod aliased {
    #[allow(non_camel_case_types)]
    type f64 = super::Release;

    pub fn supersedes(theirs: f64, ours: f64) -> bool {
        if theirs != ours {
            return theirs > ours;
        }
        false
    }
}

/// The same shape on numbers, where `!=` does rule out the equal case.
pub fn outbids(bid: u32, standing: u32) -> bool {
    if bid != standing {
        return bid > standing;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(number: u32, label: u8) -> Release {
        Release { number, label }
    }

    #[test]
    fn releases_are_equal_by_number_and_label() {
        assert!(release(1, 0) == release(1, 0));
        assert!(release(1, 0) != release(1, 1));
        assert!(release(1, 0) != release(2, 0));
        assert_eq!(
            release(1, 0).partial_cmp(&release(1, 1)),
            Some(Ordering::Equal)
        );
        assert_eq!(
            release(1, 0).partial_cmp(&release(2, 0)),
            Some(Ordering::Less)
        );
    }

    // No test compares two releases of one number with different labels.
    #[test]
    fn a_higher_number_supersedes() {
        assert!(supersedes(release(2, 0), release(1, 0)));
        assert!(!supersedes(release(1, 0), release(2, 0)));
        assert!(!supersedes(release(1, 0), release(1, 0)));
        assert!(aliased::supersedes(release(2, 0), release(1, 0)));
        assert!(!aliased::supersedes(release(1, 0), release(2, 0)));
        assert!(!aliased::supersedes(release(1, 0), release(1, 0)));
    }

    #[test]
    fn a_higher_bid_outbids() {
        assert!(outbids(2, 1));
        assert!(!outbids(1, 2));
        assert!(!outbids(1, 1));
    }
}
