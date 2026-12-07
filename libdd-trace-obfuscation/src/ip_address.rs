// Copyright 2024-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use alloc::borrow::Cow;
use core::net::Ipv6Addr;
use libdd_regex::Regex;
use std::{collections::HashSet, sync::LazyLock};

const ALLOWED_IP_ADDRESSES: [&str; 5] = [
    // localhost
    "127.0.0.1",
    "::1",
    // link-local cloud provider metadata server addresses
    "169.254.169.254",
    "fd00:ec2::254",
    // ECS task metadata
    "169.254.170.2",
];

const PREFIX_REGEX_LITERAL: &str = r"^((?:dnspoll|ftp|file|http|https):/{2,3})";
static PREFIX_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    #[allow(clippy::unwrap_used)]
    Regex::new(PREFIX_REGEX_LITERAL).unwrap()
});

/// Quantizes a comma separated list of hosts.
///
/// Each entry which is an IP address is replaced using quantizeIP. Duplicate entries
/// post-quantization or collapsed into a single unique value. Entries which are not IP addresses
/// are left unchanged. Comma-separated host lists are common for peer tags like
/// peer.cassandra.contact.points, peer.couchbase.seed.nodes, peer.kafka.bootstrap.servers
///
/// The quantized value is return as a `Cow` containing the input slice `s` if no modification was
/// done or a new String if the value has been modified.
///
/// This quantization is used to reduce cardinality on peer tags in trace metrics. As such it is
/// not exhaustive and some ip format may not be obfuscated.
/// The reference implementation lives in [dd-go](https://github.com/DataDog/dd-go/blob/393e6de733807b20597d80b1e5103d6e823d8a0c/trace/pkg/peertags/peer_tags.go#L56)
#[must_use]
pub fn quantize_peer_ip_addresses<'a>(s: &'a str) -> Cow<'a, str> {
    let values = s.split(',');
    let mut should_return_new_string = false; // Set to true if the function should return a modified
    // version of the string

    let quantized_values = values
        .map(|v| {
            if let Some(quantize_string) = quantize_ip(v) {
                should_return_new_string = true;
                Cow::from(quantize_string)
            } else {
                Cow::from(v)
            }
        })
        .collect::<Vec<Cow<'a, str>>>();

    // Quantized value list without duplicates
    let mut quantized_values_dedup: Vec<&str> = Vec::new();
    let mut quantized_values_set: HashSet<&str> = HashSet::new();

    for quantized_value in &quantized_values {
        if quantized_values_set.insert(quantized_value) {
            quantized_values_dedup.push(quantized_value);
        } else {
            should_return_new_string = true;
        }
    }
    if should_return_new_string {
        Cow::from(quantized_values_dedup.join(","))
    } else {
        Cow::from(s)
    }
}

/// Replace valid ip address in `s` to allow quantization.
///
/// The ip is replaced if it is a valid IPv4 or v6. IPv6 addresses may carry a zone (`fe80::1%eth0`)
/// and bracketed hosts may be IPv4 (`[1.2.3.4]:80`).
///
/// # Caveats
/// - IPv6 with suffix are not detected e.g. `::1-foo`
fn quantize_ip(s: &str) -> Option<String> {
    let (prefix, stripped_s) = split_prefix(s);
    if let Some((ip, suffix, tail)) = parse_ip(stripped_s)
        && !ALLOWED_IP_ADDRESSES.contains(&ip)
    {
        return Some(format!("{prefix}blocked-ip-address{suffix}{tail}"));
    }
    None
}

/// Split the ip prefix, can be either a provider specific prefix or a protocol
fn split_prefix(s: &str) -> (&str, &str) {
    if let Some(tail) = s.strip_prefix("ip-") {
        ("ip-", tail)
    } else if let Some(protocol) = PREFIX_REGEX.find(s) {
        s.split_at(protocol.end())
    } else {
        ("", s)
    }
}

/// Check if `s` starts with a valid ip.
///
/// If it does return `Some((ip, suffix, tail))`, else return `None`. The quantized value is
/// `blocked-ip-address{suffix}{tail}`: `suffix` is the text that follows the ip inside a bracketed
/// host (e.g. `.foo` in `[1.2.3.4.foo]:80`), and `tail` is the rest of the input.
fn parse_ip(s: &str) -> Option<(&str, &str, &str)> {
    if let Some(bracketed) = s.strip_prefix('[') {
        return parse_bracketed_ip(bracketed);
    }
    parse_unbracketed_ip(s).map(|(ip, tail)| (ip, "", tail))
}

/// Check if `s` starts with a valid ip which is not enclosed in brackets. If it does return
/// Some((ip, suffix)), else return None.
fn parse_unbracketed_ip(s: &str) -> Option<(&str, &str)> {
    for ch in s.chars() {
        // Determine the version of the ip
        match ch {
            '0'..='9' => {}
            '.' | '-' | '_' => return parse_ip_v4(s, ch),
            ':' | 'A'..='F' | 'a'..='f' if is_ip_v6(s) => {
                return Some((s, ""));
            }
            _ => return None,
        }
    }
    None
}

/// Parse a host in the `[host]:port` format, `s` being the input without the leading `[`.
///
/// - An IPv6 host (with an optional zone) is accepted whatever follows the closing `]`.
/// - Any other host is accepted only in a well formed `[host]:port`, as defined by the Datadog
///   Agent's `splitHostPort`: the `]` is directly followed by `:`, and the port contains no `:`,
///   `[` or `]`. The host must then start with a valid IPv4, which may be followed by a suffix.
fn parse_bracketed_ip(s: &str) -> Option<(&str, &str, &str)> {
    let (host, tail) = s.split_once(']')?;
    // As in the Agent's `splitHostPort`, a bracketed host can't contain a second `[`, whatever
    // the host is (this also rejects `[1.2.3.4[x]:80`)
    if host.contains('[') {
        return None;
    }
    if is_ip_v6(host) {
        return Some((host, "", tail));
    }
    let port = tail.strip_prefix(':')?;
    if port.contains([':', '[', ']']) {
        return None;
    }
    let (ip, suffix) = parse_unbracketed_ip(host)?;
    Some((ip, suffix, tail))
}

/// Check if `s` is a valid IPv6 address, with an optional zone (`fe80::1%eth0`).
///
/// As in Go's `netip.ParseAddr`, everything after the first `%` is the zone, which can't be empty.
fn is_ip_v6(s: &str) -> bool {
    let addr = match s.split_once('%') {
        Some((_, "")) => return false,
        Some((addr, _zone)) => addr,
        None => s,
    };
    addr.parse::<Ipv6Addr>().is_ok()
}

/// Check if `s` starts with a valid ipv4. If it does return Some(ip, suffix), else return None.
/// We implement a custom ipv4 parsing to allow `-` and `_` as separator.
fn parse_ip_v4(s: &str, sep: char) -> Option<(&str, &str)> {
    let mut field_value = 0;
    let mut field_digits = 0;
    let mut current_field = 0;
    let mut last_index = s.len();
    for (i, ch) in s.char_indices() {
        if let Some(digit) = ch.to_digit(10) {
            // A field can't have a leading 0
            if field_digits == 1 && field_value == 0 {
                return None;
            }
            field_value = field_value * 10 + digit;
            field_digits += 1;
            if field_value > 255 {
                return None;
            }
        } else if ch == sep {
            // A valid field has at least one digit
            if field_digits == 0 {
                return None;
            }
            // If we already have 4 fields, parsing is over
            if current_field == 3 {
                last_index = i;
                break;
            }
            field_value = 0;
            field_digits = 0;
            current_field += 1;
        } else {
            // An invalid character ends parsing
            last_index = i;
            break;
        }
    }
    // Check that we found at 4 fields and that the last one as at least one digit
    if field_digits > 0 && current_field == 3 {
        Some(s.split_at(last_index))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg_attr(miri, ignore = "pure ip-address string parsing; no unsafe in path")]
    #[test]
    fn test_split_prefix() {
        assert_eq!(split_prefix("ip-1.1.1.1"), ("ip-", "1.1.1.1"));
        assert_eq!(split_prefix("https://1.1.1.1"), ("https://", "1.1.1.1"));
        assert_eq!(split_prefix("ftp:///1.1.1.1"), ("ftp:///", "1.1.1.1"));
        assert_eq!(split_prefix("1.1.1.1"), ("", "1.1.1.1"));
        assert_eq!(split_prefix("foo,bar-1.1.1.1"), ("", "foo,bar-1.1.1.1"));
    }

    #[cfg_attr(miri, ignore = "pure ip-address string parsing; no unsafe in path")]
    #[test]
    #[allow(clippy::cognitive_complexity)]
    fn test_quantize_peer_ip_addresses() {
        // Special cases
        // - localhost
        assert_eq!(quantize_peer_ip_addresses("127.0.0.1"), "127.0.0.1");
        assert_eq!(quantize_peer_ip_addresses("::1"), "::1");
        // - link-local IP address, aka "metadata server" for various cloud providers
        assert_eq!(
            quantize_peer_ip_addresses("169.254.169.254"),
            "169.254.169.254"
        );
        assert_eq!(quantize_peer_ip_addresses("169.254.170.2"), "169.254.170.2");
        // blocking cases
        assert_eq!(quantize_peer_ip_addresses(""), "");
        assert_eq!(quantize_peer_ip_addresses("foo.dog"), "foo.dog");
        assert_eq!(
            quantize_peer_ip_addresses("192.168.1.1"),
            "blocked-ip-address"
        );
        assert_eq!(
            quantize_peer_ip_addresses("192.168.1.1.foo"),
            "blocked-ip-address.foo"
        );
        assert_eq!(
            quantize_peer_ip_addresses("192.168.1.1.2.3.4.5"),
            "blocked-ip-address.2.3.4.5"
        );
        assert_eq!(
            quantize_peer_ip_addresses("192_168_1_1"),
            "blocked-ip-address"
        );
        assert_eq!(
            quantize_peer_ip_addresses("192-168-1-1"),
            "blocked-ip-address"
        );
        assert_eq!(
            quantize_peer_ip_addresses("192-168-1-1.foo"),
            "blocked-ip-address.foo"
        );
        assert_eq!(
            quantize_peer_ip_addresses("192-168-1-1-foo"),
            "blocked-ip-address-foo"
        );
        assert_eq!(
            quantize_peer_ip_addresses("2001:db8:3333:4444:CCCC:DDDD:EEEE:FFFF"),
            "blocked-ip-address"
        );
        assert_eq!(
            quantize_peer_ip_addresses("2001:db8:3c4d:15::1a2f:1a2b"),
            "blocked-ip-address"
        );
        assert_eq!(
            quantize_peer_ip_addresses("[fe80::1ff:fe23:4567:890a]:8080"),
            "blocked-ip-address:8080"
        );
        assert_eq!(
            quantize_peer_ip_addresses("192.168.1.1:1234"),
            "blocked-ip-address:1234"
        );
        assert_eq!(
            quantize_peer_ip_addresses("dnspoll:///10.21.120.145:6400"),
            "dnspoll:///blocked-ip-address:6400"
        );
        assert_eq!(
            quantize_peer_ip_addresses("http://10.21.120.145:6400"),
            "http://blocked-ip-address:6400"
        );
        assert_eq!(
            quantize_peer_ip_addresses("https://10.21.120.145:6400"),
            "https://blocked-ip-address:6400"
        );
        assert_eq!(
            quantize_peer_ip_addresses(
                "192.168.1.1:1234,10.23.1.1:53,10.23.1.1,fe80::1ff:fe23:4567:890a,foo.dog"
            ),
            "blocked-ip-address:1234,blocked-ip-address:53,blocked-ip-address,foo.dog"
        );
        assert_eq!(
            quantize_peer_ip_addresses(
                "http://172.24.160.151:8091,172.24.163.33:8091,172.24.164.111:8091,172.24.165.203:8091,172.24.168.235:8091,172.24.170.130:8091"
            ),
            "http://blocked-ip-address:8091,blocked-ip-address:8091"
        );
        assert_eq!(
            quantize_peer_ip_addresses("10-60-160-172.my-service.namespace.svc.abc.cluster.local"),
            "blocked-ip-address.my-service.namespace.svc.abc.cluster.local"
        );
        assert_eq!(
            quantize_peer_ip_addresses("ip-10-152-4-129.ec2.internal"),
            "ip-blocked-ip-address.ec2.internal"
        );
        assert_eq!(quantize_peer_ip_addresses("1-foo"), "1-foo");
        assert_eq!(quantize_peer_ip_addresses("1-2-foo"), "1-2-foo");
        assert_eq!(quantize_peer_ip_addresses("1-2-3-foo"), "1-2-3-foo");
        assert_eq!(quantize_peer_ip_addresses("1-2-3-999"), "1-2-3-999");
        assert_eq!(quantize_peer_ip_addresses("1-2-999-foo"), "1-2-999-foo");
        assert_eq!(quantize_peer_ip_addresses("1-2-3-999-foo"), "1-2-3-999-foo");
        assert_eq!(
            quantize_peer_ip_addresses("1-2-3-4-foo"),
            "blocked-ip-address-foo"
        );
        assert_eq!(
            quantize_peer_ip_addresses("7-55-2-app.agent.datadoghq.com"),
            "7-55-2-app.agent.datadoghq.com"
        );
    }

    #[cfg_attr(miri, ignore = "pure ip-address string parsing; no unsafe in path")]
    #[test]
    fn test_is_ip_v6() {
        assert!(is_ip_v6("fe80::1"));
        assert!(is_ip_v6("fe80::1%eth0"));
        assert!(is_ip_v6("fe80::1%eth0:80"));
        assert!(is_ip_v6("::ffff:1.2.3.4%eth0"));
        // The zone can't be empty
        assert!(!is_ip_v6("fe80::1%"));
        // The address can't be missing
        assert!(!is_ip_v6("%eth0"));
        assert!(!is_ip_v6("fe80::zz%eth0"));
        // IPv4 isn't IPv6, with or without a zone
        assert!(!is_ip_v6("1.2.3.4"));
        assert!(!is_ip_v6("1.2.3.4%eth0"));
    }

    #[cfg_attr(miri, ignore = "pure ip-address string parsing; no unsafe in path")]
    #[test]
    #[allow(clippy::cognitive_complexity)]
    fn test_quantize_peer_ip_addresses_ipv6_zone() {
        assert_eq!(
            quantize_peer_ip_addresses("fe80::1%eth0"),
            "blocked-ip-address"
        );
        assert_eq!(
            quantize_peer_ip_addresses("[fe80::1%eth0]:80"),
            "blocked-ip-address:80"
        );
        assert_eq!(
            quantize_peer_ip_addresses("ip-fe80::1%eth0"),
            "ip-blocked-ip-address"
        );
        assert_eq!(
            quantize_peer_ip_addresses("http://[fe80::1%eth0]:80"),
            "http://blocked-ip-address:80"
        );
        assert_eq!(
            quantize_peer_ip_addresses("2001:db8::1%eth0"),
            "blocked-ip-address"
        );
        assert_eq!(
            quantize_peer_ip_addresses("::ffff:1.2.3.4%eth0"),
            "blocked-ip-address"
        );
        // Everything after the `%` is the zone, it can contain any character
        assert_eq!(
            quantize_peer_ip_addresses("fe80::1%eth-0.5"),
            "blocked-ip-address"
        );
        assert_eq!(
            quantize_peer_ip_addresses("[fe80::1%a:b]:80"),
            "blocked-ip-address:80"
        );
        // Without brackets, a port can't be told apart from the zone: `eth0:80` is the zone
        assert_eq!(
            quantize_peer_ip_addresses("fe80::1%eth0:80"),
            "blocked-ip-address"
        );
        // Allowed addresses with a zone are quantized
        assert_eq!(quantize_peer_ip_addresses("::1%lo0"), "blocked-ip-address");
        assert_eq!(
            quantize_peer_ip_addresses("[::1%lo0]:80"),
            "blocked-ip-address:80"
        );
        assert_eq!(
            quantize_peer_ip_addresses("fe80::1%eth0,fe80::2%eth1,foo.dog"),
            "blocked-ip-address,foo.dog"
        );
        // As for other bracketed IPv6, the port is optional
        assert_eq!(
            quantize_peer_ip_addresses("[fe80::1%eth0]"),
            "blocked-ip-address"
        );
        // Invalid zones
        assert_eq!(
            quantize_peer_ip_addresses("[fe80::1%[x]:80"),
            "[fe80::1%[x]:80"
        );
        assert_eq!(quantize_peer_ip_addresses("fe80::1%"), "fe80::1%");
        assert_eq!(quantize_peer_ip_addresses("%eth0"), "%eth0");
        assert_eq!(quantize_peer_ip_addresses("[fe80::1%]:80"), "[fe80::1%]:80");
        assert_eq!(quantize_peer_ip_addresses("[%eth0]:80"), "[%eth0]:80");
        assert_eq!(quantize_peer_ip_addresses("fe80::zz%eth0"), "fe80::zz%eth0");
    }

    #[cfg_attr(miri, ignore = "pure ip-address string parsing; no unsafe in path")]
    #[test]
    #[allow(clippy::cognitive_complexity)]
    fn test_quantize_peer_ip_addresses_bracketed_ipv4() {
        assert_eq!(
            quantize_peer_ip_addresses("[1.2.3.4]:80"),
            "blocked-ip-address:80"
        );
        assert_eq!(
            quantize_peer_ip_addresses("ip-[1.2.3.4]:80"),
            "ip-blocked-ip-address:80"
        );
        assert_eq!(
            quantize_peer_ip_addresses("http://[1.2.3.4]:80"),
            "http://blocked-ip-address:80"
        );
        assert_eq!(
            quantize_peer_ip_addresses("[1-2-3-4]:80"),
            "blocked-ip-address:80"
        );
        assert_eq!(
            quantize_peer_ip_addresses("[1.2.3.4]:80,1.2.3.4:80"),
            "blocked-ip-address:80"
        );
        // The text following the ip is kept in place
        assert_eq!(
            quantize_peer_ip_addresses("[1.2.3.4.foo]:80"),
            "blocked-ip-address.foo:80"
        );
        assert_eq!(
            quantize_peer_ip_addresses("[1.2.3.4%eth0]:80"),
            "blocked-ip-address%eth0:80"
        );
        assert_eq!(
            quantize_peer_ip_addresses("[1.2.3.4:5]:80"),
            "blocked-ip-address:5:80"
        );
        assert_eq!(
            quantize_peer_ip_addresses("[1.2.3.4]:80x"),
            "blocked-ip-address:80x"
        );
        // Empty port
        assert_eq!(
            quantize_peer_ip_addresses("[1.2.3.4]:"),
            "blocked-ip-address:"
        );
        // Allowed addresses
        assert_eq!(
            quantize_peer_ip_addresses("[127.0.0.1]:80"),
            "[127.0.0.1]:80"
        );
        assert_eq!(
            quantize_peer_ip_addresses("[169.254.169.254]:80"),
            "[169.254.169.254]:80"
        );
        // Not a well formed `[host]:port`
        assert_eq!(quantize_peer_ip_addresses("[1.2.3.4]"), "[1.2.3.4]");
        assert_eq!(quantize_peer_ip_addresses("[1.2.3.4]x"), "[1.2.3.4]x");
        assert_eq!(quantize_peer_ip_addresses("[1.2.3.4]x:80"), "[1.2.3.4]x:80");
        assert_eq!(
            quantize_peer_ip_addresses("[1.2.3.4]:80:90"),
            "[1.2.3.4]:80:90"
        );
        assert_eq!(quantize_peer_ip_addresses("[1.2.3.4]:8]0"), "[1.2.3.4]:8]0");
        assert_eq!(quantize_peer_ip_addresses("[1.2.3.4]:8[0"), "[1.2.3.4]:8[0");
        assert_eq!(quantize_peer_ip_addresses("[[1.2.3.4]:80"), "[[1.2.3.4]:80");
        assert_eq!(quantize_peer_ip_addresses("1[1.2.3.4]:80"), "1[1.2.3.4]:80");
        // Not an IPv4
        assert_eq!(quantize_peer_ip_addresses("[]:80"), "[]:80");
        assert_eq!(quantize_peer_ip_addresses("[1.2.3]:80"), "[1.2.3]:80");
        assert_eq!(
            quantize_peer_ip_addresses("[1.2.3.256]:80"),
            "[1.2.3.256]:80"
        );
        assert_eq!(quantize_peer_ip_addresses("[foo]:80"), "[foo]:80");
        assert_eq!(quantize_peer_ip_addresses("[.1.2.3.4]:80"), "[.1.2.3.4]:80");
    }

    #[cfg_attr(miri, ignore = "pure ip-address string parsing; no unsafe in path")]
    #[test]
    fn test_quantize_peer_ip_addresses_borrows_unchanged_input() {
        for s in ["foo.dog,bar.dog", "[1.2.3.4]x", "fe80::1%", "127.0.0.1"] {
            assert!(matches!(quantize_peer_ip_addresses(s), Cow::Borrowed(_)));
        }
    }
}
