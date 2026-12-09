// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0
//! Checks on the agent version reported by `/info`.

use semver::Version;

/// The first agent whose stats for V1 payloads keep `lang`: the fix (datadog-agent #50485) was
/// backported to 7.79.x only, never to 7.77.x or 7.78.x.
const V1_STATS_LANG_FIXED_IN: &str = "7.79.0-rc.6";

/// The first agent that samples and computes stats for V1 chunks by their `env` / `version`
/// attributes (datadog-agent #60813, milestone 7.87.0).
const V1_CHUNK_ENV_VERSION_IN: &str = "7.87.0-rc.1";

/// Whether to send V1 traces to an agent reporting `version` in `/info`, or `None` if `version`
/// isn't `MAJOR.MINOR.PATCH[-PRE][+BUILD]` semver (e.g. a serverless agent's scheme).
///
/// Agents before 7.79.0-rc.6 drop `lang` from the stats they compute for V1 payloads, which breaks
/// Service Remapping, and V1 is opt-in before 7.77 anyway. The pre-release cut mirrors
/// dd-trace-go's `agentOmitsLangInV1Stats` (`ddtrace/tracer/agent_version.go`).
pub(super) fn agent_supports_v1_traces(version: &str) -> Option<bool> {
    let fixed_in = Version::parse(V1_STATS_LANG_FIXED_IN).ok()?;
    Version::parse(version).ok().map(|v| v >= fixed_in)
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
    use super::{agent_supports_v1_chunk_env_version, agent_supports_v1_traces};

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
    fn agents_before_the_v1_stats_fix() {
        for version in [
            "7.73.0",
            "7.76.2",
            "7.77.0",
            "7.78.9",
            "7.78.0-devel+git.42.abcdef1",
            "7.79.0-rc.5",
            "7.79.0-rc.5+build.1",
            "7.79.0-rc",
            "7.79.0-beta.10",
            "6.0.0",
            "1.2.3",
        ] {
            assert_eq!(
                agent_supports_v1_traces(version),
                Some(false),
                "{version:?}"
            );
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
            assert_eq!(agent_supports_v1_traces(version), Some(true), "{version:?}");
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
            assert_eq!(agent_supports_v1_traces(version), None, "{version:?}");
        }
    }
}
