//! Protocol versions and negotiation (spec §6.5 "Handshake", §6.7 "Version skew").
//!
//! Same major means compatible; minor changes are additive only. Each side offers one
//! entry per major it speaks, carrying the highest minor it knows for that major. The
//! negotiated version is the highest common major with the lower of the two minors.

use crate::pb;

/// A protocol version, `major.minor`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProtocolVersion {
    /// Incompatible changes bump the major.
    pub major: u32,
    /// Additive changes bump the minor.
    pub minor: u32,
}

impl ProtocolVersion {
    /// Creates a version.
    #[must_use]
    pub const fn new(major: u32, minor: u32) -> Self {
        Self { major, minor }
    }
}

impl std::fmt::Display for ProtocolVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

impl From<ProtocolVersion> for pb::ProtocolVersion {
    fn from(v: ProtocolVersion) -> Self {
        pb::ProtocolVersion { major: v.major, minor: v.minor }
    }
}

impl From<pb::ProtocolVersion> for ProtocolVersion {
    fn from(v: pb::ProtocolVersion) -> Self {
        ProtocolVersion { major: v.major, minor: v.minor }
    }
}

/// The protocol version this build implements.
pub const CURRENT: ProtocolVersion = ProtocolVersion::new(1, 0);

/// Versions a daemon of this build serves.
pub const DAEMON_SUPPORTED: &[ProtocolVersion] = &[CURRENT];

/// Versions a client (GUI or CLI) of this build speaks. Spec §6.7 requires the GUI to
/// support the current and the previous protocol major; major 1 is the first, so there is
/// no previous major yet. When major 2 is introduced, major 1 MUST stay in this list.
pub const CLIENT_SUPPORTED: &[ProtocolVersion] = &[CURRENT];

/// Negotiation failed: the two sides share no protocol major.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("no protocol major in common (ours: {ours:?}, theirs: {theirs:?})")]
pub struct NegotiationError {
    /// Majors offered by this side.
    pub ours: Vec<u32>,
    /// Majors offered by the peer.
    pub theirs: Vec<u32>,
}

fn highest_minor(offers: &[ProtocolVersion], major: u32) -> Option<u32> {
    offers.iter().filter(|v| v.major == major).map(|v| v.minor).max()
}

/// Picks the version two peers will speak: the highest major both offer, with the lower
/// of the two sides' minors for that major. The result is the same whichever side calls.
pub fn negotiate(
    ours: &[ProtocolVersion],
    theirs: &[ProtocolVersion],
) -> Result<ProtocolVersion, NegotiationError> {
    ours.iter()
        .filter_map(|v| {
            let our_minor = highest_minor(ours, v.major)?;
            let their_minor = highest_minor(theirs, v.major)?;
            Some(ProtocolVersion::new(v.major, our_minor.min(their_minor)))
        })
        .max()
        .ok_or_else(|| NegotiationError {
            ours: ours.iter().map(|v| v.major).collect(),
            theirs: theirs.iter().map(|v| v.major).collect(),
        })
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    const fn v(major: u32, minor: u32) -> ProtocolVersion {
        ProtocolVersion::new(major, minor)
    }

    #[test]
    fn same_version_negotiates_to_itself() {
        assert_eq!(negotiate(&[v(1, 0)], &[v(1, 0)]), Ok(v(1, 0)));
    }

    #[test]
    fn same_major_uses_the_lower_minor() {
        assert_eq!(negotiate(&[v(1, 5)], &[v(1, 2)]), Ok(v(1, 2)));
        assert_eq!(negotiate(&[v(1, 2)], &[v(1, 5)]), Ok(v(1, 2)));
    }

    #[test]
    fn new_gui_speaks_previous_major_to_an_old_daemon() {
        // Spec §6.7: a one-release-old daemon is always usable.
        let gui = [v(2, 3), v(1, 9)];
        let old_daemon = [v(1, 7)];
        assert_eq!(negotiate(&gui, &old_daemon), Ok(v(1, 7)));
    }

    #[test]
    fn highest_common_major_wins() {
        assert_eq!(negotiate(&[v(3, 0), v(2, 4)], &[v(2, 9), v(3, 1), v(1, 0)]), Ok(v(3, 0)));
    }

    #[test]
    fn no_common_major_is_an_error() {
        let err = negotiate(&[v(3, 0), v(2, 0)], &[v(1, 4)]).unwrap_err();
        assert_eq!(err.ours, vec![3, 2]);
        assert_eq!(err.theirs, vec![1]);
    }

    #[test]
    fn empty_offer_is_an_error() {
        assert!(negotiate(&[v(1, 0)], &[]).is_err());
        assert!(negotiate(&[], &[v(1, 0)]).is_err());
    }

    #[test]
    fn duplicate_majors_use_the_highest_minor_offered() {
        assert_eq!(negotiate(&[v(1, 1), v(1, 4)], &[v(1, 9)]), Ok(v(1, 4)));
    }

    #[test]
    fn this_build_is_compatible_with_itself() {
        assert_eq!(negotiate(CLIENT_SUPPORTED, DAEMON_SUPPORTED), Ok(CURRENT));
    }

    fn offers() -> impl Strategy<Value = Vec<ProtocolVersion>> {
        proptest::collection::vec((0u32..6, 0u32..10).prop_map(|(a, b)| v(a, b)), 0..6)
    }

    proptest! {
        #[test]
        fn negotiation_is_symmetric(a in offers(), b in offers()) {
            prop_assert_eq!(negotiate(&a, &b).ok(), negotiate(&b, &a).ok());
        }

        #[test]
        fn result_is_offered_by_both_and_never_exceeds_either(a in offers(), b in offers()) {
            if let Ok(n) = negotiate(&a, &b) {
                let a_minor = highest_minor(&a, n.major);
                let b_minor = highest_minor(&b, n.major);
                prop_assert!(a_minor.is_some() && b_minor.is_some());
                prop_assert_eq!(Some(n.minor), a_minor.min(b_minor));
                // No higher common major exists.
                for x in &a {
                    if x.major > n.major {
                        prop_assert!(highest_minor(&b, x.major).is_none());
                    }
                }
            } else {
                for x in &a {
                    prop_assert!(highest_minor(&b, x.major).is_none());
                }
            }
        }
    }
}
