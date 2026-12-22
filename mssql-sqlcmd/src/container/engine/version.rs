// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The version of the Docker Engine API a request is made against.
//!
//! An engine states the newest version it speaks and the oldest it still
//! accepts. Docker refuses a request for a version newer than its own, so the
//! client asks for the newest version both sides know; Podman answers any.

use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ApiVersion {
    major: u32,
    minor: u32,
}

impl ApiVersion {
    pub const fn new(major: u32, minor: u32) -> Self {
        Self { major, minor }
    }

    /// Reads `1.44`.
    pub fn parse(text: &str) -> Option<Self> {
        let (major, minor) = text.trim().split_once('.')?;
        Some(Self::new(major.parse().ok()?, minor.parse().ok()?))
    }
}

impl fmt::Display for ApiVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

/// The oldest version the client can work with, which is what Docker 19.03 and
/// Podman 3.4 (Ubuntu 22.04's) speak. Container creation takes the image's
/// platform from 1.41; older engines ignore it, and the platform is already
/// given when the image is pulled.
pub const OLDEST: ApiVersion = ApiVersion::new(1, 40);

/// The newest version the client knows, which is the one go-sqlcmd uses.
pub const NEWEST: ApiVersion = ApiVersion::new(1, 45);

/// Why an engine and the client share no version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Incompatible {
    /// The engine's newest version is older than [`OLDEST`].
    EngineTooOld(ApiVersion),
    /// The engine's oldest version is newer than [`NEWEST`].
    EngineTooNew(ApiVersion),
}

/// The version to ask for, given what the engine says it speaks.
pub fn negotiate(
    engine_newest: ApiVersion,
    engine_oldest: ApiVersion,
) -> Result<ApiVersion, Incompatible> {
    let version = engine_newest.min(NEWEST);
    if version < OLDEST {
        return Err(Incompatible::EngineTooOld(engine_newest));
    }
    if version < engine_oldest {
        return Err(Incompatible::EngineTooNew(engine_oldest));
    }
    Ok(version)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(major: u32, minor: u32) -> ApiVersion {
        ApiVersion::new(major, minor)
    }

    #[test]
    fn reads_and_shows_versions() {
        assert_eq!(ApiVersion::parse("1.44"), Some(v(1, 44)));
        assert_eq!(ApiVersion::parse(" 1.57 "), Some(v(1, 57)));
        assert_eq!(v(1, 44).to_string(), "1.44");
        for bad in ["", "1", "1.x", "a.1", "1.2.3."] {
            assert_eq!(ApiVersion::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn versions_compare_by_number_not_by_text() {
        assert!(v(1, 9) < v(1, 44));
        assert!(v(1, 45) < v(2, 0));
    }

    #[test]
    fn the_client_asks_for_the_newest_version_both_know() {
        // Docker 29 speaks up to 1.57, Podman 5.8 up to 1.44.
        assert_eq!(negotiate(v(1, 57), v(1, 40)), Ok(NEWEST));
        assert_eq!(negotiate(v(1, 44), v(1, 24)), Ok(v(1, 44)));
        // Ubuntu 22.04's Podman 3.4 speaks 1.40.
        assert_eq!(negotiate(v(1, 40), v(1, 24)), Ok(v(1, 40)));
    }

    #[test]
    fn an_engine_that_is_too_old_or_too_new_is_refused() {
        assert_eq!(
            negotiate(v(1, 39), v(1, 12)),
            Err(Incompatible::EngineTooOld(v(1, 39)))
        );
        assert_eq!(
            negotiate(v(1, 80), v(1, 50)),
            Err(Incompatible::EngineTooNew(v(1, 50)))
        );
    }
}
