//! What `td clone <address>` was given, and what it means.
//!
//! Two shapes reach this module. `forge.ts.net/monorepo` (or
//! `https://forge.ts.net/repos/monorepo`) names one repository on a
//! self-hosted forge: the forge origin is spoken to at the root, and the
//! repository's API lives under `/repos/<name>`. `server:13013` is a classic
//! one-repository server, which keeps the meaning it always had. An explicit
//! `http://` or `https://` URL settles the scheme itself, which is how a forge
//! repository is reached over plain HTTP in a test.
//!
//! A repository name is one segment validated by
//! [`RepositoryName`]: lowercase `[a-z0-9._-]`, 1 to 64 characters, first and
//! last alphanumeric. Checking it here means a typo costs a message, not a
//! round trip.

use jj_tandem_client::http_client::ConnectorTarget;
use jj_tandem_protocol::names::RepositoryName;

/// Where a clone points, and the repository it asks for when the host serves
/// more than one.
#[derive(Debug)]
pub struct CloneTarget {
    /// The forge origin every control-plane request is built on.
    pub forge_url: String,
    /// The base URL the repository's own API is built on, path prefix included.
    pub base_url: String,
    /// The repository name, when the address named one.
    pub repo: Option<RepositoryName>,
}

impl CloneTarget {
    pub fn parse(address: &str) -> Result<Self, String> {
        let address = address.trim();
        if address.is_empty() {
            return Err(
                "no address: clone takes <host>[/repos]/<repo> or <host>:<port>".to_string(),
            );
        }

        let (scheme, rest) = match address.split_once("://") {
            Some((scheme, rest)) => {
                let scheme = scheme.to_ascii_lowercase();
                if scheme != "http" && scheme != "https" {
                    return Err(format!(
                        "unsupported scheme {scheme:?} in {address:?}; tandem speaks HTTP, so use \
                         host:port or an http(s):// URL"
                    ));
                }
                (Some(scheme), rest)
            }
            None => (None, address),
        };

        let rest = rest.trim_end_matches('/');
        let (host, path) = match rest.split_once('/') {
            Some((host, path)) => (host, Some(path)),
            None => (rest, None),
        };
        if host.is_empty() {
            return Err(format!("no host in {address:?}"));
        }

        let repo = match path {
            None => None,
            Some(path) => Some(Self::parse_name(address, path)?),
        };

        let scheme = scheme.unwrap_or_else(|| {
            // A repository address names the self-hosted forge, whose
            // transport is HTTPS. A bare host:port is the classic
            // one-repository server, where the operator terminates TLS or does
            // not. A host that wants the other answer says so with an explicit
            // scheme.
            if repo.is_some() {
                "https".to_string()
            } else {
                "http".to_string()
            }
        });

        let forge_url = format!("{scheme}://{host}");
        ConnectorTarget::parse(&forge_url)
            .map_err(|error| format!("invalid address {address:?}: {error}"))?;
        let base_url = match &repo {
            Some(repo) => format!("{forge_url}/repos/{}", repo.as_str()),
            None => forge_url.clone(),
        };

        Ok(Self {
            forge_url,
            base_url,
            repo,
        })
    }

    fn parse_name(address: &str, path: &str) -> Result<RepositoryName, String> {
        let segments: Vec<&str> = path.split('/').collect();
        let raw_name = match segments.as_slice() {
            [name] => *name,
            ["repos", name] => *name,
            _ => {
                return Err(format!(
                    "{address:?} is not a repository address: expected <host>/<repository> or \
                     <host>/repos/<repository>"
                ));
            }
        };
        RepositoryName::parse(raw_name)
            .map_err(|error| format!("invalid repository address {address:?}: {error}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_forge_repository_address_has_a_single_segment_name() {
        let target = CloneTarget::parse("forge.ts.net/monorepo").expect("parse");
        assert_eq!(target.forge_url, "https://forge.ts.net");
        assert_eq!(target.base_url, "https://forge.ts.net/repos/monorepo");
        let repo = target.repo.as_ref().expect("a repository");
        assert_eq!(repo.as_str(), "monorepo");
    }

    #[test]
    fn an_explicit_repos_prefix_is_accepted() {
        let target = CloneTarget::parse("https://forge.ts.net/repos/monorepo").expect("parse");
        assert_eq!(target.forge_url, "https://forge.ts.net");
        assert_eq!(target.base_url, "https://forge.ts.net/repos/monorepo");
        assert_eq!(
            target.repo.as_ref().map(RepositoryName::as_str),
            Some("monorepo")
        );
    }

    #[test]
    fn a_classic_server_address_keeps_its_meaning() {
        let target = CloneTarget::parse("server:13013").expect("parse");
        assert_eq!(target.forge_url, "http://server:13013");
        assert_eq!(target.base_url, "http://server:13013");
        assert!(target.repo.is_none());
    }

    #[test]
    fn loopback_repo_addresses_use_http_only_when_the_scheme_says_so() {
        let implied = CloneTarget::parse("127.0.0.1:13013/monorepo").expect("parse");
        assert_eq!(implied.forge_url, "https://127.0.0.1:13013");
        assert_eq!(implied.base_url, "https://127.0.0.1:13013/repos/monorepo");

        for address in [
            "http://127.0.0.1:13013/monorepo",
            "http://127.0.0.1:13013/repos/monorepo",
        ] {
            let explicit = CloneTarget::parse(address).expect("parse");
            assert_eq!(explicit.forge_url, "http://127.0.0.1:13013");
            assert_eq!(explicit.base_url, "http://127.0.0.1:13013/repos/monorepo");
            assert_eq!(
                explicit.repo.as_ref().map(RepositoryName::as_str),
                Some("monorepo")
            );
        }
    }

    #[test]
    fn an_explicit_scheme_is_kept() {
        let target = CloneTarget::parse("https://example.test/repos/repo").expect("parse");
        assert_eq!(target.forge_url, "https://example.test");
        assert_eq!(target.base_url, "https://example.test/repos/repo");
        let plain = CloneTarget::parse("http://example.test:8080").expect("parse");
        assert_eq!(plain.forge_url, "http://example.test:8080");
        assert_eq!(plain.base_url, "http://example.test:8080");
        assert!(plain.repo.is_none());
    }

    #[test]
    fn a_second_path_segment_must_be_prefixed_by_repos() {
        let error =
            CloneTarget::parse("tandem.land/laurynas/my-project").expect_err("two segments");
        assert!(
            error.contains("tandem.land/laurynas/my-project")
                && error.contains("/repos/<repository>"),
            "{error}"
        );
    }

    #[test]
    fn three_segments_are_not_a_repository_name() {
        let error = CloneTarget::parse("tandem.land/a/b/c").expect_err("three segments");
        assert!(error.contains("tandem.land/a/b/c"), "{error}");
    }

    #[test]
    fn a_name_is_lowercase_and_bounded() {
        let too_long = "x".repeat(65);
        for bad in [
            "tandem.land/Laurynas".to_string(),
            "tandem.land/-leading".to_string(),
            "tandem.land/trailing-".to_string(),
            "tandem.land/has space".to_string(),
            "tandem.land/exclaim!".to_string(),
            format!("tandem.land/{too_long}"),
        ] {
            assert!(
                CloneTarget::parse(&bad).is_err(),
                "{bad} was accepted as a repository address"
            );
        }
    }

    #[test]
    fn a_name_may_carry_digits_dots_and_hyphens() {
        let target = CloneTarget::parse("tandem.land/my.repo_2").expect("parse");
        let repo = target.repo.as_ref().expect("a repository");
        assert_eq!(repo.as_str(), "my.repo_2");
    }

    #[test]
    fn malformed_hosts_fail_before_connecting() {
        for address in [
            "host#fragment/repo",
            "host?query/repo",
            "host:bad/repo",
            "bad host/repo",
        ] {
            let err = CloneTarget::parse(address).expect_err(address);
            assert!(err.contains(address), "{err}");
        }
    }

    #[test]
    fn an_empty_address_names_what_is_missing() {
        let error = CloneTarget::parse("").expect_err("empty");
        assert!(error.contains("address"), "{error}");
    }
}
