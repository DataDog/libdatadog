// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0
//! Checks on the agent version reported by `/info`.

use semver::Version;

/// The first agent supporting V1, which came with the stats defect below.
const V1_STATS_LANG_FIRST: &str = "7.73.0";

/// The first agent whose stats for V1 payloads keep `lang`: the fix (datadog-agent #50485) was
/// backported to 7.79.x only, never to 7.77.x or 7.78.x.
const V1_STATS_LANG_FIXED_IN: &str = "7.79.0-rc.6";

/// The first agent that samples and computes stats for V1 chunks by their `env` / `version`
/// attributes (datadog-agent #60813, milestone 7.87.0).
const V1_CHUNK_ENV_VERSION_IN: &str = "7.87.0-rc.1";

/// Whether an agent reporting `version` in `/info` drops `lang` from the stats it computes for V1
/// payloads, which breaks Service Remapping: Datadog Agents from 7.73.0 up to 7.79.0-rc.6. Mirrors
/// dd-trace-go's `agentOmitsLangInV1Stats` (`ddtrace/tracer/agent_version.go`).
///
/// Fails open: other trace agent implementations (e.g. serverless agents) report versions of their
/// own, so any version outside that range, or that isn't `MAJOR.MINOR.PATCH[-PRE][+BUILD]` semver,
/// is not affected.
///
/// Delete this check once 7.78 is out of support.
pub(super) fn agent_omits_lang_in_v1_stats(version: &str) -> bool {
    let (Ok(first), Ok(fixed_in), Ok(version)) = (
        Version::parse(V1_STATS_LANG_FIRST),
        Version::parse(V1_STATS_LANG_FIXED_IN),
        Version::parse(version),
    ) else {
        return false;
    };
    (first..fixed_in).contains(&version)
}

/// Whether an agent reporting `version` in `/info` prefers V1 chunk `env` / `version` attributes
/// over the payload-level values, or `None` if `version` isn't semver. `/info` has no flag for it.
/// `7.87.0-devel` builds predate the change.
pub(super) fn agent_supports_v1_chunk_env_version(version: &str) -> Option<bool> {
    let supported_in = Version::parse(V1_CHUNK_ENV_VERSION_IN).ok()?;
    Version::parse(version).ok().map(|v| v >= supported_in)
}

#[cfg(test)]
mod tests {
    use super::{agent_omits_lang_in_v1_stats, agent_supports_v1_chunk_env_version};

    #[cfg_attr(miri, ignore = "pure version parsing; no unsafe in path")]
    #[test]
    fn agents_reading_v1_chunk_env_version() {
        for (version, supported) in [
            ("7.86.9", Some(false)),
            ("7.87.0-devel", Some(false)),
            ("7.87.0-devel+git.42.abcdef1", Some(false)),
            ("7.87.0-rc.0", Some(false)),
            ("7.87.0-rc.1", Some(true)),
            ("7.87.0", Some(true)),
            ("8.0.0", Some(true)),
            ("garbage", None),
            ("v7.87.0", None),
        ] {
            assert_eq!(
                agent_supports_v1_chunk_env_version(version),
                supported,
                "{version:?}"
            );
        }
    }

    #[cfg_attr(miri, ignore = "pure version parsing; no unsafe in path")]
    #[test]
    fn agents_dropping_lang_from_v1_stats() {
        for version in [
            "7.73.0",
            "7.73.0+build.1",
            "7.76.2",
            "7.77.0",
            "7.78.9",
            "7.78.0-devel+git.42.abcdef1",
            "7.79.0-rc.5",
            "7.79.0-rc.5+build.1",
            "7.79.0-rc",
            "7.79.0-beta.10",
        ] {
            assert!(agent_omits_lang_in_v1_stats(version), "{version:?}");
        }
    }

    #[cfg_attr(miri, ignore = "pure version parsing; no unsafe in path")]
    #[test]
    fn versions_before_v1_support() {
        for version in [
            "7.72.9",
            "7.73.0-rc.1",
            "7.73.0-devel",
            // An agent built without version ldflags, or another implementation's own version.
            "6.0.0",
            "1.2.3",
            "0.0.0",
        ] {
            assert!(!agent_omits_lang_in_v1_stats(version), "{version:?}");
        }
    }

    #[cfg_attr(miri, ignore = "pure version parsing; no unsafe in path")]
    #[test]
    fn agents_with_the_v1_stats_fix() {
        for version in [
            "7.79.0-rc.6",
            "7.79.0-rc.10",
            "7.79.0-rc.6+build.1",
            "7.79.0",
            "7.79.1-rc.1",
            "7.80.1",
            "7.100.0",
            "8.0.0",
        ] {
            assert!(!agent_omits_lang_in_v1_stats(version), "{version:?}");
        }
    }

    #[cfg_attr(miri, ignore = "pure version parsing; no unsafe in path")]
    #[test]
    fn unparseable_versions() {
        for version in [
            "",
            "abc",
            "dev",
            "datadogexporter-otelcol-0.155.0",
            "1.2",
            "7",
            "v7.77.0",
            "V7.77.0",
            "7.77.0.1",
            "7.77.",
            "7.77.99999999999999999999",
            "08.77.0",
            "7.077.0",
            "7.77.0-rc.01",
            "7.77-rc.1",
            "7.77.0-",
            "7.77.0+",
            "7.77.0-rc..1",
            "7.77.0-rc_1",
            "7.77.0-rc.1+",
            "7.77.0 ",
            "7.77.0-rc\u{e9}",
        ] {
            assert!(!agent_omits_lang_in_v1_stats(version), "{version:?}");
        }
    }
}
