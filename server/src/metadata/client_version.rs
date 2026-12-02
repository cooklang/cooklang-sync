use std::convert::Infallible;
use std::path::Path;

use rocket::request::{FromRequest, Outcome, Request};

/// Header every client since 0.4.12 sends with its version, e.g. "0.6.2".
const HEADER: &str = "x-client-version";

/// Image types that clients up to 0.6.2 do not sync.
const TYPES_NOT_IN_0_6_2: [&str; 5] = ["webp", "heic", "heif", "avif", "gif"];

const LAST_VERSION_WITHOUT_THEM: (u64, u64, u64) = (0, 6, 2);

/// The version the client reports in `x-client-version`, if it is readable.
///
/// Never fails the request: a client that sends no version, or one that
/// cannot be read, is taken for an old one.
#[derive(Debug, PartialEq)]
pub(crate) struct ClientVersion(Option<(u64, u64, u64)>);

#[rocket::async_trait]
impl<'r> FromRequest<'r> for ClientVersion {
    type Error = Infallible;

    async fn from_request(request: &'r Request<'_>) -> Outcome<Self, Self::Error> {
        Outcome::Success(ClientVersion::parse(request.headers().get_one(HEADER)))
    }
}

impl ClientVersion {
    fn parse(header: Option<&str>) -> Self {
        ClientVersion(header.and_then(|v| {
            // "0.6.3-rc.1" is read as 0.6.3.
            let release = v.trim().split(['-', '+']).next()?;
            let mut parts = release.split('.').map(|n| n.parse::<u64>().ok());
            let version = (parts.next()??, parts.next()??, parts.next()??);
            parts.next().is_none().then_some(version)
        }))
    }

    /// Whether this client syncs files of the type at `path`.
    ///
    /// A client that does not sync the type still downloads such a file when
    /// another client adds it, but its disk walk skips the type, so it takes
    /// the file for deleted and commits a delete. Those deletes say nothing
    /// about the file and must not be applied.
    pub(crate) fn syncs_type_of(&self, path: &str) -> bool {
        let added_after_0_6_2 = Path::new(path)
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                TYPES_NOT_IN_0_6_2
                    .iter()
                    .any(|t| ext.eq_ignore_ascii_case(t))
            });

        !added_after_0_6_2 || self.0.is_some_and(|v| v > LAST_VERSION_WITHOUT_THEM)
    }
}

#[cfg(test)]
mod tests {
    use super::ClientVersion;

    fn v(header: &str) -> ClientVersion {
        ClientVersion::parse(Some(header))
    }

    #[test]
    fn reads_a_release_version() {
        assert_eq!(v("0.6.2"), ClientVersion(Some((0, 6, 2))));
        assert_eq!(v("0.6.10"), ClientVersion(Some((0, 6, 10))));
    }

    #[test]
    fn reads_a_pre_release_as_its_release() {
        assert_eq!(v("0.6.3-rc.1"), ClientVersion(Some((0, 6, 3))));
        assert_eq!(v("0.6.3+build.5"), ClientVersion(Some((0, 6, 3))));
    }

    #[test]
    fn does_not_read_anything_else() {
        for header in ["", "garbage", "0.6", "0.6.x", "0.6.2.1", "v0.6.3", "-1.0.0"] {
            assert_eq!(v(header), ClientVersion(None), "{:?}", header);
        }
        assert_eq!(ClientVersion::parse(None), ClientVersion(None));
    }

    #[test]
    fn compares_versions_as_numbers() {
        assert!(!v("0.6.2").syncs_type_of("a.webp"));
        assert!(v("0.6.3").syncs_type_of("a.webp"));
        assert!(v("0.6.10").syncs_type_of("a.webp"));
        assert!(!v("0.5.99").syncs_type_of("a.webp"));
        assert!(v("1.0.0").syncs_type_of("a.webp"));
    }

    #[test]
    fn matches_the_type_in_any_case_and_folder() {
        let old = v("0.6.2");
        assert!(!old.syncs_type_of("Breakfast/IMG_0001.HEIC"));
        assert!(!old.syncs_type_of("Breakfast/IMG_0001.Gif"));
        assert!(old.syncs_type_of("Breakfast/IMG_0001.JPG"));
        assert!(old.syncs_type_of("webp/Pancakes.cook"));
        assert!(old.syncs_type_of("webp"));
        assert!(old.syncs_type_of(".bookmarks"));
    }

    #[test]
    fn takes_a_client_without_a_readable_version_for_an_old_one() {
        assert!(!ClientVersion::parse(None).syncs_type_of("a.avif"));
        assert!(!v("garbage").syncs_type_of("a.avif"));
        assert!(ClientVersion::parse(None).syncs_type_of("a.png"));
    }
}
