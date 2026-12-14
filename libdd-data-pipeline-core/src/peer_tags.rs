// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use libdd_trace_semantics::default_peer_tag_keys;

/// The peer tag keys for stats computed without an Agent: the registry defaults merged with
/// `configured`, sorted and deduplicated, with empty keys dropped. Empty when `enabled` is false.
pub fn merged_default_peer_tags(configured: &[String], enabled: bool) -> Vec<String> {
    if !enabled {
        return Vec::new();
    }
    let defaults = default_peer_tag_keys();
    let mut keys = Vec::with_capacity(defaults.len() + configured.len());
    keys.extend(defaults.iter().map(|&k| k.to_owned()));
    keys.extend(configured.iter().filter(|k| !k.is_empty()).cloned());
    keys.sort_unstable();
    keys.dedup();
    keys
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_configured_returns_defaults() {
        let keys = merged_default_peer_tags(&[], true);
        let expected: Vec<String> = default_peer_tag_keys()
            .iter()
            .map(|&k| k.to_owned())
            .collect();
        assert_eq!(keys, expected);
    }

    #[test]
    fn merges_sorts_and_deduplicates() {
        let configured = vec![
            "z.custom".to_owned(),
            "db.system".to_owned(),
            "a.custom".to_owned(),
            "a.custom".to_owned(),
        ];
        let keys = merged_default_peer_tags(&configured, true);
        assert!(keys.windows(2).all(|w| w[0] < w[1]));
        assert!(keys.contains(&"a.custom".to_owned()));
        assert!(keys.contains(&"z.custom".to_owned()));
        assert!(keys.contains(&"db.system".to_owned()));
        assert_eq!(keys.len(), default_peer_tag_keys().len() + 2);
    }

    #[test]
    fn drops_empty_configured_keys() {
        let configured = vec![String::new(), "custom.peer".to_owned(), String::new()];
        let keys = merged_default_peer_tags(&configured, true);
        assert!(!keys.iter().any(String::is_empty));
        assert!(keys.contains(&"custom.peer".to_owned()));
        assert_eq!(keys.len(), default_peer_tag_keys().len() + 1);
    }

    #[test]
    fn disabled_returns_empty() {
        let configured = vec!["custom.peer".to_owned()];
        assert!(merged_default_peer_tags(&configured, false).is_empty());
        assert!(merged_default_peer_tags(&[], false).is_empty());
    }
}
