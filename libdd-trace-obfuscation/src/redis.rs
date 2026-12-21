// Copyright 2023-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use crate::redis_tokenizer::{RedisTokenType, RedisTokenizer};

const REDIS_TRUNCATION_MARK: &str = "...";
const MAX_REDIS_NB_COMMANDS: usize = 3;

/// Uppercase a single char to match Go's unicode.ToUpper (Unicode 15.0).
/// Rust uses Unicode 16.0 which added case pairs for U+16E80–U+16EFF (Bamum Supplement)
/// that Go 1.25 doesn't know about — keep those chars unchanged to match Go.
fn go_toupper(c: char) -> char {
    if (0x16E80..=0x16EFF).contains(&(c as u32)) {
        return c;
    }
    let mut upper = c.to_uppercase();
    match (upper.next(), upper.next()) {
        (Some(u), None) => u,
        _ => c,
    }
}

/// Quantizes a Redis query, returning `None` for empty input.
///
/// The dispatch gate (span type and tag presence) is the real precheck. The tokenizer rewrites
/// any non-empty command, so only empty input is skipped.
#[must_use]
pub fn quantize_redis(query: &str) -> Option<String> {
    if query.is_empty() {
        return None;
    }
    Some(quantize_redis_string(query))
}

/// Obfuscates a Redis command, returning `None` for empty input.
#[must_use]
pub fn obfuscate_redis(cmd: &str) -> Option<String> {
    if cmd.is_empty() {
        return None;
    }
    Some(obfuscate_redis_string(cmd))
}

/// Removes all Redis arguments, returning `None` for empty input.
#[must_use]
pub fn obfuscate_redis_remove_all_args(redis_cmd: &str) -> Option<String> {
    if redis_cmd.is_empty() {
        return None;
    }
    Some(remove_all_redis_args(redis_cmd))
}

/// Returns a quantized version of a Redis query, keeping only up to 3 command names.
pub fn quantize_redis_string(query: &str) -> String {
    let mut commands: Vec<String> = Vec::with_capacity(MAX_REDIS_NB_COMMANDS);
    let mut truncated = false;

    // Split on '\n' only (like Go's strings.IndexByte), preserving '\r' in line content
    for raw_line in query.split('\n') {
        if commands.len() >= MAX_REDIS_NB_COMMANDS {
            break;
        }

        // Go's QuantizeRedisString trims only ASCII spaces (strings.Trim(rawLine, " ")),
        // not all whitespace. Use trim_matches(' ') to match that behavior.
        let line = raw_line.trim_matches(' ');
        if line.is_empty() {
            continue;
        }

        // Go splits on spaces only (strings.SplitN(line, " ", 3)), not all whitespace.
        // Use split(' ').filter to match that behavior and preserve tab tokens.
        let mut tokens = line.split(' ').filter(|s| !s.is_empty());
        let Some(first) = tokens.next() else { continue };

        if first.ends_with(REDIS_TRUNCATION_MARK) {
            truncated = true;
            continue;
        }

        let cmd: String = first.chars().map(go_toupper).collect();
        let command = match cmd.as_bytes() {
            b"CLIENT" | b"CLUSTER" | b"COMMAND" | b"CONFIG" | b"DEBUG" | b"SCRIPT" => {
                match tokens.next() {
                    Some(sub) if sub.ends_with(REDIS_TRUNCATION_MARK) => {
                        truncated = true;
                        continue;
                    }
                    Some(sub) => {
                        format!("{cmd} {}", sub.chars().map(go_toupper).collect::<String>())
                    }
                    None => cmd,
                }
            }
            _ => cmd,
        };

        commands.push(command);
        truncated = false;
    }

    let mut result = commands.join(" ");
    if commands.len() == MAX_REDIS_NB_COMMANDS || truncated {
        if !result.is_empty() {
            result.push(' ');
        }
        result.push_str("...");
    }
    result
}

#[must_use]
pub fn obfuscate_redis_string(cmd: &str) -> String {
    // Go's newRedisTokenizer calls bytes.TrimSpace before tokenizing
    let cmd = cmd.trim();
    if cmd.is_empty() {
        return String::new();
    }
    let mut tokenizer = RedisTokenizer::new(cmd);
    // Capped so that a long, heavily obfuscated command doesn't keep an input-sized buffer in
    // the span: tracers cap raw commands at around 1 KiB anyway.
    let mut s = String::with_capacity(cmd.len().min(1024));
    let mut cmd: Option<&str> = None;
    let mut args: Vec<&str> = Vec::new();

    loop {
        let res = tokenizer.scan();
        match res.token_type {
            RedisTokenType::RedisTokenCommand => {
                if let Some(cmd) = cmd {
                    args = obfuscate_redis_cmd(&mut s, cmd, args);
                    s.push('\n');
                }
                cmd = Some(res.token);
                args.clear();
            }
            RedisTokenType::RedisTokenArgument => args.push(res.token),
        }
        if res.done {
            obfuscate_redis_cmd(&mut s, cmd.unwrap_or_default(), args);
            break;
        }
    }
    s
}

#[allow(
    clippy::too_many_lines,
    reason = "one match arm per Redis command shape, like the Agent's obfuscateRedisCmd"
)]
fn obfuscate_redis_cmd<'a>(str: &mut String, cmd: &'a str, mut args: Vec<&'a str>) -> Vec<&'a str> {
    str.push_str(cmd);
    if args.is_empty() {
        return args;
    }
    let mut uppercase_cmd = [0; 32]; // no redis cmd is longer than 32 chars
    let uppercase_cmd = ascii_uppercase(cmd, &mut uppercase_cmd).unwrap_or(&[]);
    match uppercase_cmd {
        b"AUTH" | b"MIGRATE" | b"HELLO" | b"ECHO" | b"PING"
            // Obfuscate everything after command:
            // • AUTH password
            // • MIGRATE host port key|"" destination-db timeout [COPY] [REPLACE] [AUTH password]
            //   [AUTH2 username password] [KEYS key [key ...]]
            // • HELLO [protover [AUTH username password] [SETNAME clientname]]
            // • ECHO message
            // • PING [message]
            if !args.is_empty() => {
                args.clear();
                args.push("?");
            }
        b"ACL" | b"GEOHASH" | b"GEOPOS" | b"GEODIST" | b"LPUSH" | b"LPUSHX" | b"RPUSH"
        | b"RPUSHX" | b"SREM" | b"ZREM" | b"SADD" | b"SMISMEMBER" | b"ZMSCORE" | b"PFADD"
        | b"ARINSERT"
            // Obfuscate all arguments after the first token:
            // • ACL SETUSER username on >password ~keys &channels +commands
            // • ACL GETUSER username
            // • ACL DELUSER username [username ...]
            // • ACL LIST
            // • ACL WHOAMI
            // • GEOHASH key member [member ...]
            // • GEOPOS key member [member ...]
            // • GEODIST key member1 member2 [unit]
            // • LPUSH key value [value ...]
            // • LPUSHX key value [value ...]
            // • RPUSH key value [value ...]
            // • RPUSHX key value [value ...]
            // • SMISMEMBER key member [member ...]
            // • SREM key member [member ...]
            // • ZREM key member [member ...]
            // • SADD key member [member ...]
            // • ZMSCORE key member [member ...]
            // • PFADD key element [element ...]
            // • ARINSERT key value [value ...]
            if args.len() > 1 => {
                args[1] = "?";
                args.drain(2..);
            }
        b"CLIENT" => {
            // Obfuscate the username of the USER filter, like ACL does.
            // • CLIENT KILL ip:port
            // • CLIENT KILL [ID client-id] [TYPE type] [USER username] [ADDR ip:port] [LADDR
            //   ip:port] [SKIPME yes|no] [MAXAGE maxage] ...
            if args[0].eq_ignore_ascii_case("KILL") {
                for i in (1..args.len().saturating_sub(1)).step_by(2) {
                    if args[i].eq_ignore_ascii_case("USER") {
                        args[i + 1] = "?";
                    }
                }
            }
        }
        b"APPEND" | b"GETSET" | b"LPOS" | b"GEORADIUSBYMEMBER" | b"GEORADIUSBYMEMBER_RO"
        | b"PUBLISH" | b"SETNX" | b"SISMEMBER" | b"SPUBLISH" | b"ZRANK"
        | b"ZREVRANK" | b"ZSCORE" => {
            // Obfuscate 2nd argument:
            // • APPEND key value
            // • GETSET key value
            // • LPOS key element [RANK rank] [COUNT num-matches] [MAXLEN len]
            // • GEORADIUSBYMEMBER key member radius m|km|ft|mi [WITHCOORD] [WITHDIST] [WITHHASH]
            // [COUNT count] [ASC|DESC] [STORE key] [STOREDIST key]
            // • GEORADIUSBYMEMBER_RO key member radius m|km|ft|mi [WITHCOORD] [WITHDIST]
            // [WITHHASH] [COUNT count] [ASC|DESC]
            // • PUBLISH channel message
            // • SETNX key value
            // • SISMEMBER key member
            // • SPUBLISH shardchannel message
            // • ZRANK key member
            // • ZREVRANK key member
            // • ZSCORE key member
            args = obfuscate_redis_args_n(args, 1);
        }
        b"HSETNX" | b"LREM" | b"LSET" | b"SETBIT" | b"SETEX" | b"PSETEX" | b"SETRANGE"
        | b"ZINCRBY" | b"SMOVE" | b"RESTORE" | b"RESTORE-ASKING" => {
            // Obfuscate 3rd argument:
            // • HSETNX key field value
            // • LREM key count value
            // • LSET key index value
            // • SETBIT key offset value
            // • SETEX key seconds value
            // • PSETEX key milliseconds value
            // • SETRANGE key offset value
            // • ZINCRBY key increment member
            // • SMOVE source destination member
            // • RESTORE key ttl serialized-value [REPLACE]
            // • RESTORE-ASKING key ttl serialized-value [REPLACE] [ABSTTL] [IDLETIME seconds]
            //   [FREQ frequency]
            args = obfuscate_redis_args_n(args, 2);
        }
        b"LINSERT" => {
            // Obfuscate the pivot and the element, which are both list elements:
            // • LINSERT key BEFORE|AFTER pivot element
            args = obfuscate_redis_args_n(args, 2);
            args = obfuscate_redis_args_n(args, 3);
        }
        b"GEOADD" => {
            // Obfuscate every 3rd argument after potential optional ones.
            // • GEOADD key [NX|XX] [CH] longitude latitude member [longitude latitude member ...]
            let start = 1 + args
                .iter()
                .skip(1)
                .take_while(|arg| {
                    arg.eq_ignore_ascii_case("NX")
                        || arg.eq_ignore_ascii_case("XX")
                        || arg.eq_ignore_ascii_case("CH")
                })
                .count();
            args = obfuscate_redis_args_step(args, start, 3);
        }
        b"GEOSEARCH" | b"GEOSEARCHSTORE" => {
            // Obfuscate the argument following every FROMMEMBER.
            // • GEOSEARCH key <FROMMEMBER member | FROMLONLAT longitude latitude> <BYRADIUS radius
            // unit | BYBOX width height unit> [ASC|DESC] [COUNT count [ANY]] [WITHCOORD]
            // [WITHDIST] [WITHHASH]
            // • GEOSEARCHSTORE destination source <FROMMEMBER member | FROMLONLAT longitude
            // latitude> <BYRADIUS radius unit | BYBOX width height unit> [ASC|DESC] [COUNT count
            // [ANY]] [STOREDIST]
            let start = if uppercase_cmd == b"GEOSEARCHSTORE" {
                2 // skip destination and source
            } else {
                1 // skip key
            };
            args = obfuscate_redis_token_values(args, start, &["FROMMEMBER"]);
        }
        b"HMSET" | b"HSET" => {
            // Every 2nd argument starting from first.
            // • HSET key field value [field value ...]
            // • HMSET key field value [field value ...]
            args = obfuscate_redis_args_step(args, 1, 2);
        }
        b"XADD" => {
            // Every 2nd argument after the entry ID, skipping potential optional ones.
            // • XADD key [NOMKSTREAM] [KEEPREF|DELREF|ACKED] [IDMPAUTO producer-id|IDMP
            // producer-id idempotent-id] [MAXLEN|MINID [=|~] threshold [LIMIT count]] *|id field
            // value [field value ...]
            args = obfuscate_redis_xadd(args);
        }
        b"HSETEX" => {
            // Every 2nd argument of the numfields field/value pairs. The condition and
            // expiration flags can appear before or after the FIELDS block.
            // • HSETEX key [FNX|FXX] [EX seconds|PX milliseconds|EXAT unix-time-seconds|PXAT
            // unix-time-milliseconds|KEEPTTL] FIELDS numfields field value [field value ...]
            // Valkey also accepts the NX|XX key condition:
            // • HSETEX key [NX|XX] [FNX|FXX] [EX seconds|PX milliseconds|EXAT
            // unix-time-seconds|PXAT unix-time-milliseconds|KEEPTTL] FIELDS numfields field value
            // [field value ...]
            args = obfuscate_redis_hsetex(args);
        }
        b"EVAL" | b"EVAL_RO" | b"EVALSHA" | b"EVALSHA_RO" | b"FCALL" | b"FCALL_RO"
            // Obfuscate all arguments after the keys.
            // • EVAL script numkeys [key [key ...]] [arg [arg ...]]
            // • EVAL_RO script numkeys [key [key ...]] [arg [arg ...]]
            // • EVALSHA sha1 numkeys [key [key ...]] [arg [arg ...]]
            // • EVALSHA_RO sha1 numkeys [key [key ...]] [arg [arg ...]]
            // • FCALL function numkeys [key [key ...]] [arg [arg ...]]
            // • FCALL_RO function numkeys [key [key ...]] [arg [arg ...]]
            //
            // The script itself is kept on purpose, and so are the script of SCRIPT LOAD and the
            // library code of FUNCTION LOAD. Scripts are code: values are meant to be passed as
            // arguments, which are obfuscated here. Users need the script to tell which one ran,
            // and Redis itself shows scripts unredacted in SLOWLOG and MONITOR. Don't obfuscate
            // them.
            if args.len() >= 3 => {
                args = obfuscate_redis_script_args(args);
            }
        b"MSET" | b"MSETNX" => {
            // Every 2nd argument starting from command.
            // • MSET key value [key value ...]
            // • MSETNX key value [key value ...]
            args = obfuscate_redis_args_step(args, 0, 2);
        }
        b"COMMAND"
            if args.len() >= 3
                && (args[0].eq_ignore_ascii_case("GETKEYS")
                    || args[0].eq_ignore_ascii_case("GETKEYSANDFLAGS")) =>
        {
            // Obfuscate the command whose keys are extracted as if it had been sent on its own,
            // so that its keys are kept and its values are obfuscated.
            // • COMMAND GETKEYS command [arg [arg ...]]
            // • COMMAND GETKEYSANDFLAGS command [arg [arg ...]]
            if args[1].eq_ignore_ascii_case("COMMAND") {
                // COMMAND has no keys, so Redis rejects this. Obfuscate everything rather than
                // recurse, which also limits the recursion to a single level.
                args[2] = "?";
                args.truncate(3);
            } else {
                str.push(' ');
                str.push_str(args[0]);
                str.push(' ');
                let inner_cmd = args[1];
                args.drain(..2);
                return obfuscate_redis_cmd(str, inner_cmd, args);
            }
        }
        b"CONFIG" => {
            // Obfuscate every value of the SET sub-command.
            // • CONFIG SET parameter value [parameter value ...]
            if args[0].eq_ignore_ascii_case("SET") {
                args = obfuscate_redis_args_step(args, 1, 2);
            }
        }
        b"SENTINEL" => {
            // Obfuscate every value of the SET and CONFIG SET sub-commands.
            // • SENTINEL SET master-name option value [option value ...]
            // • SENTINEL CONFIG SET parameter value [parameter value ...]
            // SENTINEL DEBUG [parameter value ...] is kept on purpose: Redis only accepts a fixed
            // set of timer parameters with positive integer values (milliseconds), so there's
            // nothing sensitive to hide.
            if args[0].eq_ignore_ascii_case("SET")
                || (args[0].eq_ignore_ascii_case("CONFIG")
                    && args.get(1).is_some_and(|arg| arg.eq_ignore_ascii_case("SET")))
            {
                args = obfuscate_redis_args_step(args, 2, 2);
            }
        }
        b"BITFIELD" => {
            // Obfuscate 3rd argument to every SET sub-command:
            // • BITFIELD key [GET type offset] [SET type offset value] [INCRBY type offset
            // increment] [OVERFLOW WRAP|SAT|FAIL]
            args = obfuscate_redis_bitfield(args);
        }
        b"SSCAN" | b"ZSCAN" => {
            // Obfuscate the MATCH pattern, which is matched against member values.
            // • SSCAN key cursor [MATCH pattern] [COUNT count]
            // • ZSCAN key cursor [MATCH pattern] [COUNT count]
            // COUNT isn't skipped, so that a malformed COUNT without a value can't hide a
            // following MATCH pattern.
            let mut i = 2;
            while i < args.len() {
                if args[i].eq_ignore_ascii_case("MATCH") {
                    args = obfuscate_redis_args_n(args, i + 1);
                    i += 1;
                }
                i += 1;
            }
        }
        b"ZRANGEBYLEX" | b"ZREVRANGEBYLEX" | b"ZLEXCOUNT" | b"ZREMRANGEBYLEX" => {
            // Obfuscate the lexicographical range, made of member values.
            // • ZRANGEBYLEX key min max [LIMIT offset count]
            // • ZREVRANGEBYLEX key max min [LIMIT offset count]
            // • ZLEXCOUNT key min max
            // • ZREMRANGEBYLEX key min max
            args = obfuscate_redis_args_n(args, 1);
            args = obfuscate_redis_args_n(args, 2);
        }
        b"ZRANGE" | b"ZRANGESTORE" => {
            // Obfuscate the range when it is lexicographical.
            // • ZRANGE key start stop [BYSCORE|BYLEX] [REV] [LIMIT offset count] [WITHSCORES]
            // • ZRANGESTORE dst src min max [BYSCORE|BYLEX] [REV] [LIMIT offset count]
            let start = if uppercase_cmd == b"ZRANGESTORE" {
                2 // skip dst and src
            } else {
                1 // skip key
            };
            if args
                .iter()
                .skip(start + 2)
                .any(|arg| arg.eq_ignore_ascii_case("BYLEX"))
            {
                args = obfuscate_redis_args_n(args, start);
                args = obfuscate_redis_args_n(args, start + 1);
            }
        }
        b"ZADD" => {
            for i in 0..args.len() {
                if i == 0 {
                    continue; // key
                }
                let mut uppercase_arg = [0; 8];
                let uppercase_arg = ascii_uppercase(args[i], &mut uppercase_arg).unwrap_or(b"");
                match uppercase_arg {
                    b"NX" | b"XX" | b"GT" | b"LT" | b"CH" | b"INCR" => {}
                    _ => {
                        args = obfuscate_redis_args_step(args, i, 2);
                        break;
                    }
                }
            }
        }
        b"SET" => {
            // Obfuscate the value and the value compared by IFEQ, IFNE, IFDEQ and IFDNE.
            // • SET key value [NX|XX|IFEQ ifeq-value|IFNE ifne-value|IFDEQ ifdeq-digest|IFDNE
            //   ifdne-digest] [GET] [EX seconds|PX milliseconds|EXAT unix-time-seconds|PXAT
            //   unix-time-milliseconds|KEEPTTL]
            args = obfuscate_redis_args_n(args, 1);
            args = obfuscate_redis_token_values(args, 2, REDIS_COMPARE_TOKENS);
        }
        b"DELEX" => {
            // Obfuscate the value compared by IFEQ, IFNE, IFDEQ and IFDNE.
            // • DELEX key [IFEQ ifeq-value|IFNE ifne-value|IFDEQ ifdeq-digest|IFDNE
            //   ifdne-digest]
            args = obfuscate_redis_token_values(args, 1, REDIS_COMPARE_TOKENS);
        }
        b"MSETEX" => {
            // Obfuscate the value of every key/value pair.
            // • MSETEX numkeys key value [key value ...] [NX|XX] [EX seconds|PX milliseconds|EXAT
            //   unix-time-seconds|PXAT unix-time-milliseconds|KEEPTTL]
            args = obfuscate_redis_msetex(args);
        }
        b"SADDEX" | b"SEXPIRE" | b"SEXPIREAT" | b"SPEXPIRE" | b"SPEXPIREAT" | b"SPERSIST"
        | b"STTL" | b"SPTTL" | b"SEXPIRETIME" | b"SPEXPIRETIME" | b"ZMOVEMEMBER" => {
            // Obfuscate the members following MEMBERS nummembers.
            // • SADDEX key [MNX|MXX] [EX seconds|PX milliseconds|EXAT unix-time-seconds|PXAT
            //   unix-time-milliseconds|KEEPTTL] MEMBERS nummembers member [member ...]
            // • SEXPIRE key seconds [NX|XX|GT|LT] MEMBERS nummembers member [member ...]
            // • SEXPIREAT key unix-time-seconds [NX|XX|GT|LT] MEMBERS nummembers member [member
            //   ...]
            // • SPEXPIRE key milliseconds [NX|XX|GT|LT] MEMBERS nummembers member [member ...]
            // • SPEXPIREAT key unix-time-milliseconds [NX|XX|GT|LT] MEMBERS nummembers member
            //   [member ...]
            // • SPERSIST, STTL, SPTTL, SEXPIRETIME, SPEXPIRETIME key MEMBERS nummembers member
            //   [member ...]
            // • ZMOVEMEMBER source destination [NX|XX] MEMBERS num-members member [member ...]
            let start = if uppercase_cmd == b"ZMOVEMEMBER" {
                2 // skip source and destination
            } else {
                1 // skip key
            };
            args = obfuscate_redis_members(args, start);
        }
        b"ARSET" | b"ARRING" => {
            // Obfuscate all arguments after the second one.
            // • ARSET key index value [value ...]
            // • ARRING key size value [value ...]
            args = obfuscate_redis_args_from(args, 2);
        }
        b"ARMSET" => {
            // Every 2nd argument starting from first.
            // • ARMSET key index value [index value ...]
            args = obfuscate_redis_args_step(args, 1, 2);
        }
        b"AROP" => {
            // Obfuscate the value following MATCH.
            // • AROP key start end SUM|MIN|MAX|AND|OR|XOR|MATCH value|USED
            args = obfuscate_redis_token_values(args, 3, &["MATCH"]);
        }
        b"ARGREP" => {
            // Obfuscate the string or pattern of every predicate.
            // • ARGREP key start end EXACT string|MATCH string|GLOB pattern|RE pattern
            //   [EXACT string|MATCH string|GLOB pattern|RE pattern ...] [AND|OR|LIMIT
            //   limit|WITHVALUES|NOCASE ...]
            args = obfuscate_redis_argrep(args);
        }
        b"HIMPORT" => {
            // Obfuscate the values of the SET sub-command.
            // • HIMPORT SET key fieldset-name value [value ...]
            if args[0].eq_ignore_ascii_case("SET") {
                args = obfuscate_redis_args_from(args, 3);
            }
        }
        b"FUNCTION" => {
            // Obfuscate the serialized value of the RESTORE sub-command.
            // • FUNCTION RESTORE serialized-value [FLUSH|APPEND|REPLACE]
            // The library code of FUNCTION LOAD is kept on purpose, like the EVAL script: see the
            // EVAL case.
            if args[0].eq_ignore_ascii_case("RESTORE") {
                args = obfuscate_redis_args_n(args, 1);
            }
        }
        b"MODULE" => {
            // Obfuscate the module arguments and configuration values.
            // • MODULE LOAD path [arg [arg ...]]
            // • MODULE LOADEX path [CONFIG name value [CONFIG name value ...]] [ARGS args [args
            //   ...]]
            if args[0].eq_ignore_ascii_case("LOAD") {
                args = obfuscate_redis_args_from(args, 2);
            } else if args[0].eq_ignore_ascii_case("LOADEX") {
                args = obfuscate_redis_module_loadex(args);
            }
        }
        _ => {}
    }
    for arg in &args {
        str.push(' ');
        str.push_str(arg);
    }
    args
}

/// Tokens introducing a value that a conditional `SET` or `DELEX` compares with the stored value.
/// The IFDEQ and IFDNE digests are obfuscated too, since the digest of a guessable value reveals
/// that value.
const REDIS_COMPARE_TOKENS: &[&str] = &["IFEQ", "IFNE", "IFDEQ", "IFDNE"];

/// Obfuscates the argument following every token of `tokens`, starting at `start`.
fn obfuscate_redis_token_values<'a>(
    mut args: Vec<&'a str>,
    start: usize,
    tokens: &[&str],
) -> Vec<&'a str> {
    let mut i = start;
    while i + 1 < args.len() {
        if tokens
            .iter()
            .any(|token| args[i].eq_ignore_ascii_case(token))
        {
            // Skip the value, so that a value spelled like a token isn't taken for one.
            i += 1;
            args[i] = "?";
        }
        i += 1;
    }
    args
}

/// Collapses all arguments from index `n` into a single `?`.
fn obfuscate_redis_args_from(mut args: Vec<&str>, n: usize) -> Vec<&str> {
    if args.len() > n {
        args[n] = "?";
        args.truncate(n + 1);
    }
    args
}

/// Obfuscates every value of an `MSETEX` command.
/// • MSETEX numkeys key value [key value ...] [NX|XX] [EX seconds|PX milliseconds|EXAT
///   unix-time-seconds|PXAT unix-time-milliseconds|KEEPTTL]
fn obfuscate_redis_msetex(mut args: Vec<&str>) -> Vec<&str> {
    // The key/value pairs end after numkeys and 2 * numkeys arguments.
    let pairs_end = args[0]
        .parse::<usize>()
        .ok()
        .filter(|&numkeys| numkeys > 0)
        .and_then(|numkeys| numkeys.checked_mul(2))
        .and_then(|n| n.checked_add(1))
        .filter(|&end| end <= args.len());
    let Some(pairs_end) = pairs_end else {
        // numkeys is invalid or larger than the arguments allow: fail closed by obfuscating
        // everything after numkeys.
        return obfuscate_redis_args_from(args, 1);
    };
    for i in (2..pairs_end).step_by(2) {
        args[i] = "?";
    }
    // Tracers join arguments with unquoted spaces, so a numkeys lower than the real number of
    // pairs leaves values after the pairs. Anything there that isn't a known flag means
    // numkeys is wrong: fail closed by obfuscating everything after the pairs.
    if skip_redis_expire_flags(&args, pairs_end, REDIS_MSETEX_CONDITIONS) < args.len() {
        return obfuscate_redis_args_from(args, pairs_end);
    }
    args
}

/// Obfuscates every value of an `HSETEX` command. Like Redis, accepts the condition and
/// expiration flags both before and after the `FIELDS` block, and Valkey's `NX`/`XX` key
/// condition besides `FNX`/`FXX`.
/// • HSETEX key [NX|XX] [FNX|FXX] [EX seconds|PX milliseconds|EXAT unix-time-seconds|PXAT
///   unix-time-milliseconds|KEEPTTL] FIELDS numfields field value [field value ...]
fn obfuscate_redis_hsetex(mut args: Vec<&str>) -> Vec<&str> {
    let fields = skip_redis_expire_flags(&args, 1, REDIS_HSETEX_CONDITIONS);
    let Some(arg) = args.get(fields) else {
        // No FIELDS block, so no values.
        return args;
    };
    if !arg.eq_ignore_ascii_case("FIELDS") {
        // Unknown argument, like the SETEX-style `HSETEX key seconds field value` of some other
        // servers: fail closed by obfuscating everything after the key.
        return obfuscate_redis_args_from(args, 1);
    }
    let Some(numfields) = args.get(fields + 1) else {
        return args;
    };
    // Like the Agent's strconv.ParseInt(numfields, 10, 64), an unparsable or out of range
    // numfields is invalid. Parsing 64 bits keeps the output independent of the platform's usize.
    let numfields = match numfields.parse::<i64>() {
        Ok(numfields) if numfields > 0 => numfields,
        // numfields is invalid, likely missing: fail closed by obfuscating everything after it.
        _ => return obfuscate_redis_args_from(args, fields + 2),
    };
    // clamp numfields so that a huge value can't overflow pairs_end
    let numfields = usize::try_from(numfields).map_or(args.len(), |n| n.min(args.len()));
    let pairs_end = (fields + 2 + 2 * numfields).min(args.len());
    for i in (fields + 3..pairs_end).step_by(2) {
        args[i] = "?";
    }
    if skip_redis_expire_flags(&args, pairs_end, REDIS_HSETEX_CONDITIONS) < args.len() {
        // Unknown arguments after the pairs, likely because numfields is wrong: fail closed by
        // obfuscating everything after the pairs.
        return obfuscate_redis_args_from(args, pairs_end);
    }
    args
}

/// Condition flags accepted by `MSETEX`.
const REDIS_MSETEX_CONDITIONS: &[&str] = &["NX", "XX"];
/// Condition flags accepted by `HSETEX`: `FNX` and `FXX` in Redis, also `NX` and `XX` in Valkey.
const REDIS_HSETEX_CONDITIONS: &[&str] = &["NX", "XX", "FNX", "FXX"];

/// Returns the index of the first argument from `i` that is neither one of the `conditions`
/// flags nor an expiration flag (with its value), or `args.len()` if there is none.
///
/// An expiration flag only counts as one when its argument is an integer, as Redis requires:
/// otherwise the flag is returned as an unknown argument, so a field or value that happens to be
/// named `EX` can't keep the value after it.
fn skip_redis_expire_flags(args: &[&str], mut i: usize, conditions: &[&str]) -> usize {
    while let Some(arg) = args.get(i) {
        if arg.eq_ignore_ascii_case("KEEPTTL")
            || conditions.iter().any(|flag| arg.eq_ignore_ascii_case(flag))
        {
            i += 1;
        } else if ["EX", "PX", "EXAT", "PXAT"]
            .iter()
            .any(|flag| arg.eq_ignore_ascii_case(flag))
        {
            // Like the Agent's strconv.ParseInt(value, 10, 64).
            if args
                .get(i + 1)
                .is_some_and(|value| value.parse::<i64>().is_err())
            {
                return i;
            }
            i += 2; // seconds|milliseconds|unix-time
        } else {
            return i;
        }
    }
    args.len()
}

/// Collapses the members following the first `MEMBERS nummembers` found from `start` into a
/// single `?`. The members are the last arguments of these commands.
fn obfuscate_redis_members(args: Vec<&str>, start: usize) -> Vec<&str> {
    match args
        .iter()
        .skip(start)
        .position(|arg| arg.eq_ignore_ascii_case("MEMBERS"))
    {
        // `i` is relative to `skip(start)`; keep MEMBERS and nummembers.
        Some(i) => obfuscate_redis_args_from(args, start + i + 2),
        // No MEMBERS block: fail closed by obfuscating everything from `start`.
        None => obfuscate_redis_args_from(args, start),
    }
}

/// Obfuscates the string or pattern of every `ARGREP` predicate.
/// • ARGREP key start end EXACT string|MATCH string|GLOB pattern|RE pattern [...] [AND|OR|LIMIT
///   limit|WITHVALUES|NOCASE ...]
fn obfuscate_redis_argrep(mut args: Vec<&str>) -> Vec<&str> {
    let mut i = 3; // skip key, start and end
    while i < args.len() {
        let mut uppercase_arg = [0; 16];
        let uppercase_arg = ascii_uppercase(args[i], &mut uppercase_arg).unwrap_or(b"");
        match uppercase_arg {
            b"EXACT" | b"MATCH" | b"GLOB" | b"RE" => {
                if i + 1 < args.len() {
                    args[i + 1] = "?";
                }
                i += 2;
            }
            b"AND" | b"OR" | b"WITHVALUES" | b"NOCASE" => i += 1,
            b"LIMIT" => i += 2, // limit
            // Unknown token: fail closed by obfuscating everything from here.
            _ => return obfuscate_redis_args_from(args, i),
        }
    }
    args
}

/// Obfuscates the configuration values and the arguments of a `MODULE LOADEX` command.
/// • MODULE LOADEX path [CONFIG name value [CONFIG name value ...]] [ARGS args [args ...]]
fn obfuscate_redis_module_loadex(mut args: Vec<&str>) -> Vec<&str> {
    let mut i = 2; // skip LOADEX and path
    while i < args.len() {
        if args[i].eq_ignore_ascii_case("CONFIG") {
            if i + 2 < args.len() {
                args[i + 2] = "?";
            }
            i += 3; // name value
        } else if args[i].eq_ignore_ascii_case("ARGS") {
            return obfuscate_redis_args_from(args, i + 1);
        } else {
            // Unknown token: fail closed by obfuscating everything from here.
            return obfuscate_redis_args_from(args, i);
        }
    }
    args
}

/// Obfuscates every value of an `XADD` command, after the entry ID and the optional arguments.
/// • XADD key [NOMKSTREAM] [KEEPREF|DELREF|ACKED] [IDMPAUTO producer-id|IDMP producer-id
///   idempotent-id] [MAXLEN|MINID [=|~] threshold [LIMIT count]] *|id field value [field value
///   ...]
fn obfuscate_redis_xadd(mut args: Vec<&str>) -> Vec<&str> {
    let mut i = 1;
    while i < args.len() {
        let mut uppercase_arg = [0; 16];
        let uppercase_arg = ascii_uppercase(args[i], &mut uppercase_arg).unwrap_or(b"");
        match uppercase_arg {
            b"NOMKSTREAM" | b"KEEPREF" | b"DELREF" | b"ACKED" => i += 1,
            // IDMPAUTO producer-id, LIMIT count
            b"IDMPAUTO" | b"LIMIT" => i += 2,
            b"IDMP" => i += 3, // producer-id idempotent-id
            b"MAXLEN" | b"MINID" => {
                i += 1;
                if i < args.len() && (args[i] == "=" || args[i] == "~") {
                    i += 1;
                }
                i += 1; // threshold
            }
            _ => break,
        }
    }
    // args[i] is the entry ID
    if i < args.len() && !(args.len() - i - 1).is_multiple_of(2) {
        // Field/value pairs are misaligned, likely due to an unknown option:
        // fail closed by obfuscating everything after the key.
        args[1] = "?";
        args.drain(2..);
        return args;
    }
    obfuscate_redis_args_step(args, i + 1, 2)
}

/// Collapses the arguments following the keys of an `EVAL`-like command into a single `?`.
/// • EVAL script numkeys [key [key ...]] [arg [arg ...]]
fn obfuscate_redis_script_args(mut args: Vec<&str>) -> Vec<&str> {
    let mut start = 2;
    // Like the Agent's strconv.ParseInt(numkeys, 10, 64), an unparsable or out of range numkeys
    // counts as no keys. Parsing 64 bits keeps the output independent of the platform's usize.
    if let Ok(numkeys) = args[1].parse::<i64>()
        && numkeys > 0
    {
        // clamp numkeys so that a huge value can't overflow start
        start += usize::try_from(numkeys).map_or(args.len(), |n| n.min(args.len()));
    }
    if start < args.len() {
        args[start] = "?";
        args.drain(start + 1..);
    }
    args
}

/// Obfuscates the value of every `SET` sub-command of a `BITFIELD` command.
/// • BITFIELD key [GET type offset] [SET type offset value] [INCRBY type offset increment]
///   [OVERFLOW WRAP|SAT|FAIL]
fn obfuscate_redis_bitfield(mut args: Vec<&str>) -> Vec<&str> {
    let mut n = 0;
    for (i, slot) in args.iter_mut().enumerate() {
        // Keep the original token: a masked "SET" value is still recognized as the next SET
        // sub-command.
        let arg = *slot;
        if n > 0 && i - n == 3 {
            *slot = "?";
            n = 0;
        }
        if arg.eq_ignore_ascii_case("SET") {
            n = i;
        }
    }
    args
}

fn obfuscate_redis_args_n(mut args: Vec<&str>, n: usize) -> Vec<&str> {
    if args.len() > n {
        args[n] = "?";
    }
    args
}

fn obfuscate_redis_args_step(mut args: Vec<&str>, start: usize, step: usize) -> Vec<&str> {
    if start + step > args.len() {
        return args;
    }
    for i in ((start + step - 1)..args.len()).step_by(step) {
        args[i] = "?";
    }
    args
}

#[must_use]
pub fn remove_all_redis_args(redis_cmd: &str) -> String {
    let mut redis_cmd_iter = redis_cmd.split_whitespace().peekable();
    let mut obfuscated_cmd = String::new();

    // If the redis command is empty, return immediately. Otherwise, store the command token.
    let Some(cmd) = redis_cmd_iter.next() else {
        return obfuscated_cmd;
    };
    obfuscated_cmd.push_str(cmd);

    // If there are no tokens left in the iterator, return the obfuscated result with just the
    // command.
    if redis_cmd_iter.peek().is_none() {
        return obfuscated_cmd;
    }

    obfuscated_cmd.push(' ');

    let mut uppercase_cmd = [0; 32];
    let uppercase_cmd = ascii_uppercase(cmd, &mut uppercase_cmd).unwrap_or(&[]);
    match uppercase_cmd {
        b"BITFIELD" => {
            obfuscated_cmd.push('?');
            for a in redis_cmd_iter {
                let mut uppercase_arg = [0; 8];
                let uppercase_arg = ascii_uppercase(a, &mut uppercase_arg).unwrap_or(b"");
                if uppercase_arg == b"SET" || uppercase_arg == b"GET" || uppercase_arg == b"INCRBY"
                {
                    obfuscated_cmd.push_str(format!(" {a} ?").as_str());
                }
            }
        }
        b"CONFIG" => {
            let a = redis_cmd_iter.next().unwrap_or_default();
            let mut uppercase_arg = [0; 16];
            let uppercase_arg = ascii_uppercase(a, &mut uppercase_arg).unwrap_or(b"");
            if uppercase_arg == b"GET"
                || uppercase_arg == b"SET"
                || uppercase_arg == b"RESETSTAT"
                || uppercase_arg == b"REWRITE"
            {
                obfuscated_cmd.push_str(format!("{a} ?").as_str());
            } else {
                obfuscated_cmd.push('?');
            }
        }
        _ => {
            obfuscated_cmd.push('?');
        }
    }

    obfuscated_cmd
}

fn ascii_uppercase<'a>(s: &str, dest: &'a mut [u8]) -> Option<&'a [u8]> {
    if s.len() > dest.len() {
        return None;
    }
    for (i, c) in s.as_bytes().iter().enumerate() {
        if c.is_ascii() {
            dest[i] = c.to_ascii_uppercase();
        }
    }
    Some(&dest[0..s.len()])
}

#[cfg(test)]
mod tests {
    use duplicate::duplicate_item;

    use super::{obfuscate_redis_string, quantize_redis_string, remove_all_redis_args};

    #[duplicate_item(
    test_name input expected;
    [test_quantize_redis_string_client] ["CLIENT"] ["CLIENT"];
    [test_quantize_redis_string_client_list] ["CLIENT LIST"] ["CLIENT LIST"];
    [test_quantize_redis_string_client_truncated] ["CLIENT ..."] ["..."];
    [test_quantize_redis_string_get_lowercase] ["get my_key"] ["GET"];
    [test_quantize_redis_string_set] ["SET le_key le_value"] ["SET"];
    [test_quantize_redis_string_set_with_newlines] ["\n\n  \nSET foo bar  \n  \n\n  "] ["SET"];
    [test_quantize_redis_string_config_set] ["CONFIG SET parameter value"] ["CONFIG SET"];
    [test_quantize_redis_string_two_cmds] ["SET toto tata \n \n  EXPIRE toto 15  "] ["SET EXPIRE"];
    [test_quantize_redis_string_mset] ["MSET toto tata toto tata toto tata \n "] ["MSET"];
    [test_quantize_redis_string_max_cmds] ["MULTI\nSET k1 v1\nSET k2 v2\nSET k3 v3\nSET k4 v4\nDEL to_del\nEXEC"] ["MULTI SET SET ..."];
    [test_quantize_redis_string_truncation_first] ["GET..."] ["..."];
    [test_quantize_redis_string_truncation_arg] ["GET k..."] ["GET"];
    [test_quantize_redis_string_truncation_third] ["GET k1\nGET k2\nG..."] ["GET GET ..."];
    [test_quantize_redis_string_truncation_after_max] ["GET k1\nGET k2\nDEL k3\nGET k..."] ["GET GET DEL ..."];
    [test_quantize_redis_string_truncation_hdel] ["GET k1\nGET k2\nHDEL k3 a\nG..."] ["GET GET HDEL ..."];
    [test_quantize_redis_string_truncation_mid] ["GET k...\nDEL k2\nMS..."] ["GET DEL ..."];
    [test_quantize_redis_string_truncation_early] ["GET k...\nDE...\nMS..."] ["GET ..."];
    [test_quantize_redis_string_truncation_then_cmd] ["GET k1\nDE...\nGET k2"] ["GET GET"];
    [test_quantize_redis_string_truncation_complex] ["GET k1\nDE...\nGET k2\nHDEL k3 a\nGET k4\nDEL k5"] ["GET GET HDEL ..."];
    [test_quantize_redis_string_unknown] ["UNKNOWN 123"] ["UNKNOWN"];
    [fuzzing_3286489773] ["ꭺ"] ["Ꭺ"];
    [fuzzing_2812552373] ["\t"] ["\t"];
    [fuzzing_crlf] ["\r\n"] ["\r"];
    [fuzzing_box_char] ["𖺻"] ["𖺻"];
    )]
    #[cfg_attr(miri, ignore = "pure redis string obfuscation; no unsafe in path")]
    #[test]
    fn test_name() {
        let result = quantize_redis_string(input);
        assert_eq!(result, expected);
    }

    #[duplicate_item(
    test_name input expected;
    [test_obfuscate_redis_string_1] ["AUTH my-secret-password"] ["AUTH ?"];
    [test_obfuscate_redis_string_2] ["AUTH james my-secret-password"] ["AUTH ?"];
    [test_obfuscate_redis_string_3] ["AUTH"] ["AUTH"];
    [test_obfuscate_redis_string_migrate_basic] ["MIGRATE host port key destination-db timeout"] ["MIGRATE ?"];
    [test_obfuscate_redis_string_migrate_with_flags] ["MIGRATE host port key destination-db timeout COPY REPLACE"] ["MIGRATE ?"];
    [test_obfuscate_redis_string_migrate_with_keys] [r#"MIGRATE host port "" destination-db timeout KEYS key1 key2 key3"#] ["MIGRATE ?"];
    [test_obfuscate_redis_string_migrate_no_args] ["MIGRATE"] ["MIGRATE"];
    [test_obfuscate_redis_string_hello_version] ["HELLO 3"] ["HELLO ?"];
    [test_obfuscate_redis_string_hello_auth] ["HELLO 3 AUTH username password"] ["HELLO ?"];
    [test_obfuscate_redis_string_hello_auth_setname] ["HELLO 3 AUTH username password SETNAME clientname"] ["HELLO ?"];
    [test_obfuscate_redis_string_hello_no_args] ["HELLO"] ["HELLO"];
    [test_obfuscate_redis_string_acl_setuser] ["ACL SETUSER alice on >password ~* &* +@all"] ["ACL SETUSER ?"];
    [test_obfuscate_redis_string_acl_setuser_complex] ["ACL SETUSER bob on >mysecretpassword ~keys:* resetchannels &channel:* +@all -@dangerous"] ["ACL SETUSER ?"];
    [test_obfuscate_redis_string_acl_getuser] ["ACL GETUSER alice"] ["ACL GETUSER ?"];
    [test_obfuscate_redis_string_acl_deluser] ["ACL DELUSER alice"] ["ACL DELUSER ?"];
    [test_obfuscate_redis_string_acl_deluser_multi] ["ACL DELUSER alice bob charlie"] ["ACL DELUSER ?"];
    [test_obfuscate_redis_string_acl_list] ["ACL LIST"] ["ACL LIST"];
    [test_obfuscate_redis_string_acl_whoami] ["ACL WHOAMI"] ["ACL WHOAMI"];
    [test_obfuscate_redis_string_acl_no_args] ["ACL"] ["ACL"];
    [test_obfuscate_redis_string_4] ["APPEND key value"] ["APPEND key ?"];
    [test_obfuscate_redis_string_5] ["GETSET key value"] ["GETSET key ?"];
    [test_obfuscate_redis_string_6] ["LPUSHX key value"] ["LPUSHX key ?"];
    [test_obfuscate_redis_string_7] ["GEORADIUSBYMEMBER key member radius m|km|ft|mi [WITHCOORD] [WITHDIST] [WITHHASH] [COUNT count] [ASC|DESC] [STORE key] [STOREDIST key]"] ["GEORADIUSBYMEMBER key ? radius m|km|ft|mi [WITHCOORD] [WITHDIST] [WITHHASH] [COUNT count] [ASC|DESC] [STORE key] [STOREDIST key]"];
    [test_obfuscate_redis_string_8] ["RPUSHX key value"] ["RPUSHX key ?"];
    [test_obfuscate_redis_string_9] ["SET key value"] ["SET key ?"];
    [test_obfuscate_redis_string_10] ["SET key value [expiration EX seconds|PX milliseconds] [NX|XX]"] ["SET key ? [expiration EX seconds|PX milliseconds] [NX|XX]"];
    [test_obfuscate_redis_string_11] ["SETNX key value"] ["SETNX key ?"];
    [test_obfuscate_redis_string_12] ["SISMEMBER key member"] ["SISMEMBER key ?"];
    [test_obfuscate_redis_string_13] ["ZRANK key member"] ["ZRANK key ?"];
    [test_obfuscate_redis_string_14] ["ZREVRANK key member"] ["ZREVRANK key ?"];
    [test_obfuscate_redis_string_15] ["ZSCORE key member"] ["ZSCORE key ?"];
    [test_obfuscate_redis_string_16] ["BITFIELD key GET type offset SET type offset value INCRBY type"] ["BITFIELD key GET type offset SET type offset ? INCRBY type"];
    [test_obfuscate_redis_string_17] ["BITFIELD key SET type offset value INCRBY type"] ["BITFIELD key SET type offset ? INCRBY type"];
    [test_obfuscate_redis_string_18] ["BITFIELD key GET type offset INCRBY type"] ["BITFIELD key GET type offset INCRBY type"];
    [test_obfuscate_redis_string_19] ["BITFIELD key SET type offset"] ["BITFIELD key SET type offset"];
    [test_obfuscate_redis_string_20] ["CONFIG SET parameter value"] ["CONFIG SET parameter ?"];
    [test_obfuscate_redis_string_21] ["CONFIG foo bar baz"] ["CONFIG foo bar baz"];
    [test_obfuscate_redis_string_22] ["GEOADD key longitude latitude member longitude latitude member longitude latitude member"] ["GEOADD key longitude latitude ? longitude latitude ? longitude latitude ?"];
    [test_obfuscate_redis_string_23] ["GEOADD key longitude latitude member longitude latitude member"] ["GEOADD key longitude latitude ? longitude latitude ?"];
    [test_obfuscate_redis_string_24] ["GEOADD key longitude latitude member"] ["GEOADD key longitude latitude ?"];
    [test_obfuscate_redis_string_25] ["GEOADD key longitude latitude"] ["GEOADD key longitude latitude"];
    [test_obfuscate_redis_string_26] ["GEOADD key"] ["GEOADD key"];
    [test_obfuscate_redis_string_27] ["GEOHASH key\nGEOPOS key\n GEODIST key"] ["GEOHASH key\nGEOPOS key\nGEODIST key"];
    [test_obfuscate_redis_string_28] ["GEOHASH key member\nGEOPOS key member\nGEODIST key member\n"] ["GEOHASH key ?\nGEOPOS key ?\nGEODIST key ?"];
    [test_obfuscate_redis_string_29] ["GEOHASH key member member member\nGEOPOS key member member \n  GEODIST key member member member"] ["GEOHASH key ?\nGEOPOS key ?\nGEODIST key ?"];
    [test_obfuscate_redis_string_30] ["GEOPOS key member [member ...]"] ["GEOPOS key ?"];
    [test_obfuscate_redis_string_31] ["SREM key member [member ...]"] ["SREM key ?"];
    [test_obfuscate_redis_string_32] ["ZREM key member [member ...]"] ["ZREM key ?"];
    [test_obfuscate_redis_string_33] ["SADD key member [member ...]"] ["SADD key ?"];
    [test_obfuscate_redis_string_34] ["GEODIST key member1 member2 [unit]"] ["GEODIST key ?"];
    [test_obfuscate_redis_string_35] ["LPUSH key value [value ...]"] ["LPUSH key ?"];
    [test_obfuscate_redis_string_36] ["RPUSH key value [value ...]"] ["RPUSH key ?"];
    [test_obfuscate_redis_string_37] ["HSET key field value \nHSETNX key field value\nBLAH"] ["HSET key field ?\nHSETNX key field ?\nBLAH"];
    [test_obfuscate_redis_string_38] ["HSET key field value"] ["HSET key field ?"];
    [test_obfuscate_redis_string_39] ["HSETNX key field value"] ["HSETNX key field ?"];
    [test_obfuscate_redis_string_40] ["LREM key count value"] ["LREM key count ?"];
    [test_obfuscate_redis_string_41] ["LSET key index value"] ["LSET key index ?"];
    [test_obfuscate_redis_string_42] ["SETBIT key offset value"] ["SETBIT key offset ?"];
    [test_obfuscate_redis_string_43] ["SETRANGE key offset value"] ["SETRANGE key offset ?"];
    [test_obfuscate_redis_string_44] ["SETEX key seconds value"] ["SETEX key seconds ?"];
    [test_obfuscate_redis_string_45] ["PSETEX key milliseconds value"] ["PSETEX key milliseconds ?"];
    [test_obfuscate_redis_string_46] ["ZINCRBY key increment member"] ["ZINCRBY key increment ?"];
    [test_obfuscate_redis_string_47] ["SMOVE source destination member"] ["SMOVE source destination ?"];
    [test_obfuscate_redis_string_48] ["RESTORE key ttl serialized-value [REPLACE]"] ["RESTORE key ttl ? [REPLACE]"];
    [test_obfuscate_redis_string_49] ["LINSERT key BEFORE pivot value"] ["LINSERT key BEFORE ? ?"];
    [test_obfuscate_redis_string_50] ["LINSERT key AFTER pivot value"] ["LINSERT key AFTER ? ?"];
    [test_obfuscate_redis_string_51] ["HMSET key field value field value"] ["HMSET key field ? field ?"];
    [test_obfuscate_redis_string_52] ["HMSET key field value \n HMSET key field value\n\n "] ["HMSET key field ?\nHMSET key field ?"];
    [test_obfuscate_redis_string_53] ["HMSET key field"] ["HMSET key field"];
    [test_obfuscate_redis_string_54] ["MSET key value key value"] ["MSET key ? key ?"];
    [test_obfuscate_redis_string_55] ["HMSET key field"] ["HMSET key field"];
    [test_obfuscate_redis_string_56] ["MSET\nMSET key value"] ["MSET\nMSET key ?"];
    [test_obfuscate_redis_string_57] ["MSET key value"] ["MSET key ?"];
    [test_obfuscate_redis_string_58] ["MSETNX key value key value"] ["MSETNX key ? key ?"];
    [test_obfuscate_redis_string_59] ["ZADD key score member score member"] ["ZADD key score ? score ?"];
    [test_obfuscate_redis_string_60] ["ZADD key NX score member score member"] ["ZADD key NX score ? score ?"];
    [test_obfuscate_redis_string_61] ["ZADD key NX CH score member score member"] ["ZADD key NX CH score ? score ?"];
    [test_obfuscate_redis_string_62] ["ZADD key NX CH INCR score member score member"] ["ZADD key NX CH INCR score ? score ?"];
    [test_obfuscate_redis_string_63] ["ZADD key XX INCR score member score member"] ["ZADD key XX INCR score ? score ?"];
    [test_obfuscate_redis_string_64] ["ZADD key XX INCR score member"] ["ZADD key XX INCR score ?"];
    [test_obfuscate_redis_string_65] ["ZADD key XX INCR score"] ["ZADD key XX INCR score"];
    [test_obfuscate_redis_string_zadd_gt] ["ZADD key GT CH score member score member"] ["ZADD key GT CH score ? score ?"];
    [test_obfuscate_redis_string_zadd_lt] ["ZADD key XX LT score member"] ["ZADD key XX LT score ?"];
    [test_obfuscate_redis_string_66] [r"
CONFIG command
SET k v
                        "] [r"CONFIG command
SET k ?"];
    [test_obfuscate_redis_string_67] ["HSET key field value field value"] ["HSET key field ? field ?"];
    [test_obfuscate_redis_string_config_set_multi] ["CONFIG SET maxmemory 1gb requirepass s3cret"] ["CONFIG SET maxmemory ? requirepass ?"];
    [test_obfuscate_redis_string_config_set_multi_lowercase] ["config set p1 v1 p2 v2 p3 v3"] ["config set p1 ? p2 ? p3 ?"];
    [test_obfuscate_redis_string_config_set_odd] ["CONFIG SET p1 v1 p2"] ["CONFIG SET p1 ? p2"];
    [test_obfuscate_redis_string_geoadd_nx] ["GEOADD key NX 13.36 38.11 member"] ["GEOADD key NX 13.36 38.11 ?"];
    [test_obfuscate_redis_string_geoadd_xx_ch] ["GEOADD key XX CH 13.36 38.11 member1 15.08 37.50 member2"] ["GEOADD key XX CH 13.36 38.11 ? 15.08 37.50 ?"];
    [test_obfuscate_redis_string_geoadd_ch_lowercase] ["geoadd key ch 13.36 38.11 member"] ["geoadd key ch 13.36 38.11 ?"];
    [test_obfuscate_redis_string_geoadd_options_only] ["GEOADD key NX CH"] ["GEOADD key NX CH"];
    [test_obfuscate_redis_string_georadiusbymember_ro] ["GEORADIUSBYMEMBER_RO key member 10 km WITHDIST"] ["GEORADIUSBYMEMBER_RO key ? 10 km WITHDIST"];
    [test_obfuscate_redis_string_georadiusbymember_ro_lowercase] ["georadiusbymember_ro key member 10 km"] ["georadiusbymember_ro key ? 10 km"];
    [test_obfuscate_redis_string_smismember] ["SMISMEMBER key member1 member2"] ["SMISMEMBER key ?"];
    [test_obfuscate_redis_string_smismember_lowercase] ["smismember key member"] ["smismember key ?"];
    [test_obfuscate_redis_string_zmscore] ["ZMSCORE key member1 member2"] ["ZMSCORE key ?"];
    [test_obfuscate_redis_string_zmscore_lowercase] ["zmscore key member"] ["zmscore key ?"];
    [test_obfuscate_redis_string_geosearch_frommember] ["GEOSEARCH key FROMMEMBER member BYRADIUS 10 km ASC"] ["GEOSEARCH key FROMMEMBER ? BYRADIUS 10 km ASC"];
    [test_obfuscate_redis_string_geosearch_frommember_last] ["geosearch key bybox 10 20 km frommember member"] ["geosearch key bybox 10 20 km frommember ?"];
    [test_obfuscate_redis_string_geosearch_fromlonlat] ["GEOSEARCH key FROMLONLAT 13.36 38.11 BYRADIUS 10 km"] ["GEOSEARCH key FROMLONLAT 13.36 38.11 BYRADIUS 10 km"];
    [test_obfuscate_redis_string_geosearchstore_frommember] ["GEOSEARCHSTORE dest src FROMMEMBER member BYRADIUS 10 km STOREDIST"] ["GEOSEARCHSTORE dest src FROMMEMBER ? BYRADIUS 10 km STOREDIST"];
    [test_obfuscate_redis_string_geosearchstore_key_named_frommember] ["GEOSEARCHSTORE frommember src FROMLONLAT 13.36 38.11 BYRADIUS 10 km"] ["GEOSEARCHSTORE frommember src FROMLONLAT 13.36 38.11 BYRADIUS 10 km"];
    [test_obfuscate_redis_string_geosearch_frommember_no_member] ["GEOSEARCH key FROMMEMBER"] ["GEOSEARCH key FROMMEMBER"];
    [test_obfuscate_redis_string_geosearch_frommember_twice] ["GEOSEARCH key FROMMEMBER alice FROMMEMBER secret BYRADIUS 10 km"] ["GEOSEARCH key FROMMEMBER ? FROMMEMBER ? BYRADIUS 10 km"];
    [test_obfuscate_redis_string_geosearchstore_frommember_twice] ["GEOSEARCHSTORE dest src frommember alice FROMMEMBER secret BYBOX 1 2 km"] ["GEOSEARCHSTORE dest src frommember ? FROMMEMBER ? BYBOX 1 2 km"];
    [test_obfuscate_redis_string_geosearch_member_named_frommember] ["GEOSEARCH key FROMMEMBER FROMMEMBER BYRADIUS 10 km"] ["GEOSEARCH key FROMMEMBER ? BYRADIUS 10 km"];
    [test_obfuscate_redis_string_sentinel_set] ["SENTINEL SET mymaster auth-pass s3cret"] ["SENTINEL SET mymaster auth-pass ?"];
    [test_obfuscate_redis_string_sentinel_set_multi] ["sentinel set mymaster quorum 2 auth-pass s3cret"] ["sentinel set mymaster quorum ? auth-pass ?"];
    [test_obfuscate_redis_string_sentinel_config_set] ["SENTINEL CONFIG SET sentinel-pass s3cret"] ["SENTINEL CONFIG SET sentinel-pass ?"];
    [test_obfuscate_redis_string_sentinel_config_set_multi] ["SENTINEL CONFIG SET resolve-hostnames yes sentinel-pass s3cret"] ["SENTINEL CONFIG SET resolve-hostnames ? sentinel-pass ?"];
    [test_obfuscate_redis_string_sentinel_config_get] ["SENTINEL CONFIG GET sentinel-pass"] ["SENTINEL CONFIG GET sentinel-pass"];
    [test_obfuscate_redis_string_sentinel_other] ["SENTINEL GET-MASTER-ADDR-BY-NAME mymaster"] ["SENTINEL GET-MASTER-ADDR-BY-NAME mymaster"];
    [test_obfuscate_redis_string_sentinel_config_only] ["SENTINEL CONFIG"] ["SENTINEL CONFIG"];
    [test_obfuscate_redis_string_sentinel_debug] ["SENTINEL DEBUG ping-period 1000"] ["SENTINEL DEBUG ping-period 1000"];
    [test_obfuscate_redis_string_eval_script_kept] ["EVAL \"return redis.call('set',KEYS[1],ARGV[1])\" 1 key value"] ["EVAL \"return redis.call('set',KEYS[1],ARGV[1])\" 1 key ?"];
    [test_obfuscate_redis_string_linsert_no_element] ["LINSERT key BEFORE pivot"] ["LINSERT key BEFORE ?"];
    [test_obfuscate_redis_string_command_getkeys] ["COMMAND GETKEYS SET key value"] ["COMMAND GETKEYS SET key ?"];
    [test_obfuscate_redis_string_command_getkeysandflags] ["command getkeysandflags LINSERT key BEFORE pivot element"] ["command getkeysandflags LINSERT key BEFORE ? ?"];
    [test_obfuscate_redis_string_command_getkeys_auth] ["COMMAND GETKEYS AUTH s3cret"] ["COMMAND GETKEYS AUTH ?"];
    [test_obfuscate_redis_string_command_getkeys_command] ["COMMAND GETKEYS COMMAND GETKEYS SET key value"] ["COMMAND GETKEYS COMMAND ?"];
    [test_obfuscate_redis_string_command_getkeys_no_args] ["COMMAND GETKEYS DBSIZE"] ["COMMAND GETKEYS DBSIZE"];
    [test_obfuscate_redis_string_command_info] ["COMMAND INFO get set"] ["COMMAND INFO get set"];
    [test_obfuscate_redis_string_sscan_match] ["SSCAN key 0 MATCH alice* COUNT 10"] ["SSCAN key 0 MATCH ? COUNT 10"];
    [test_obfuscate_redis_string_zscan_match_lowercase] ["zscan key 0 count 10 match alice*"] ["zscan key 0 count 10 match ?"];
    [test_obfuscate_redis_string_sscan_count_without_value] ["SSCAN key 0 COUNT MATCH alice*"] ["SSCAN key 0 COUNT MATCH ?"];
    [test_obfuscate_redis_string_sscan_no_match] ["SSCAN key 0 COUNT 10"] ["SSCAN key 0 COUNT 10"];
    [test_obfuscate_redis_string_publish] ["PUBLISH channel message"] ["PUBLISH channel ?"];
    [test_obfuscate_redis_string_spublish_lowercase] ["spublish channel message"] ["spublish channel ?"];
    [test_obfuscate_redis_string_publish_no_message] ["PUBLISH channel"] ["PUBLISH channel"];
    [test_obfuscate_redis_string_xadd] ["XADD stream * field value"] ["XADD stream * field ?"];
    [test_obfuscate_redis_string_xadd_explicit_id] ["XADD stream 1526919030474-0 f1 v1 f2 v2"] ["XADD stream 1526919030474-0 f1 ? f2 ?"];
    [test_obfuscate_redis_string_xadd_options_lowercase] ["xadd stream nomkstream maxlen ~ 1000 limit 100 * field value"] ["xadd stream nomkstream maxlen ~ 1000 limit 100 * field ?"];
    [test_obfuscate_redis_string_xadd_minid] ["XADD stream MINID 1526919030474 * field value"] ["XADD stream MINID 1526919030474 * field ?"];
    [test_obfuscate_redis_string_xadd_maxlen_exact] ["XADD stream MAXLEN = 10 * f1 v1 f2 v2"] ["XADD stream MAXLEN = 10 * f1 ? f2 ?"];
    [test_obfuscate_redis_string_xadd_no_fields] ["XADD stream *"] ["XADD stream *"];
    [test_obfuscate_redis_string_xadd_truncated_option] ["XADD stream MAXLEN"] ["XADD stream MAXLEN"];
    [test_obfuscate_redis_string_xadd_keepref] ["XADD stream KEEPREF * field value"] ["XADD stream KEEPREF * field ?"];
    [test_obfuscate_redis_string_xadd_delref] ["xadd stream nomkstream delref maxlen ~ 10 * f1 v1 f2 v2"] ["xadd stream nomkstream delref maxlen ~ 10 * f1 ? f2 ?"];
    [test_obfuscate_redis_string_xadd_acked] ["XADD stream ACKED MINID 0 * field value"] ["XADD stream ACKED MINID 0 * field ?"];
    [test_obfuscate_redis_string_xadd_idmp] ["XADD s IDMP p1 req-1 * f v"] ["XADD s IDMP p1 req-1 * f ?"];
    [test_obfuscate_redis_string_xadd_idmpauto] ["xadd s idmpauto p1 maxlen ~ 10 * f1 v1 f2 v2"] ["xadd s idmpauto p1 maxlen ~ 10 * f1 ? f2 ?"];
    [test_obfuscate_redis_string_xadd_unknown_option] ["XADD s UNKNOWNOPT * f v"] ["XADD s ?"];
    [test_obfuscate_redis_string_lpos] ["LPOS key element"] ["LPOS key ?"];
    [test_obfuscate_redis_string_lpos_options] ["lpos key element RANK -1 COUNT 2 MAXLEN 100"] ["lpos key ? RANK -1 COUNT 2 MAXLEN 100"];
    [test_obfuscate_redis_string_hsetex] ["HSETEX key FIELDS 1 field value"] ["HSETEX key FIELDS 1 field ?"];
    [test_obfuscate_redis_string_hsetex_options] ["hsetex key fnx ex 60 fields 2 f1 v1 f2 v2"] ["hsetex key fnx ex 60 fields 2 f1 ? f2 ?"];
    [test_obfuscate_redis_string_hsetex_key_named_fields] ["HSETEX fields KEEPTTL FIELDS 1 field value"] ["HSETEX fields KEEPTTL FIELDS 1 field ?"];
    [test_obfuscate_redis_string_hsetex_no_value] ["HSETEX key FIELDS 1 field"] ["HSETEX key FIELDS 1 field"];
    [test_obfuscate_redis_string_hsetex_flags_after_fields] ["HSETEX key FIELDS 1 field value FXX PX 500"] ["HSETEX key FIELDS 1 field ? FXX PX 500"];
    [test_obfuscate_redis_string_hsetex_missing_numfields] ["HSETEX key FIELDS email alice@example.com"] ["HSETEX key FIELDS email ?"];
    [test_obfuscate_redis_string_hsetex_negative_numfields] ["HSETEX key FIELDS -1 field value"] ["HSETEX key FIELDS -1 ?"];
    [test_obfuscate_redis_string_hsetex_out_of_range_numfields] ["HSETEX key FIELDS 9223372036854775808 field value"] ["HSETEX key FIELDS 9223372036854775808 ?"];
    [test_obfuscate_redis_string_hsetex_dangling_expiration] ["HSETEX key FIELDS 1 f v EX"] ["HSETEX key FIELDS 1 f ? EX"];
    [test_obfuscate_redis_string_hsetex_fields_only] ["HSETEX key FIELDS"] ["HSETEX key FIELDS"];
    [test_obfuscate_redis_string_hsetex_non_numeric_expiration] ["hsetex key fields 1 f v exat later"] ["hsetex key fields 1 f ? ?"];
    [test_obfuscate_redis_string_hsetex_negative_expiration] ["HSETEX key FIELDS 1 f v EX -1"] ["HSETEX key FIELDS 1 f ? EX -1"];
    [test_obfuscate_redis_string_hsetex_valkey_condition_after_fields] ["HSETEX key FIELDS 1 f v NX FXX"] ["HSETEX key FIELDS 1 f ? NX FXX"];
    [test_obfuscate_redis_string_eval] [r#"EVAL "return redis.call('set', KEYS[1], ARGV[1])" 1 key value"#] [r#"EVAL "return redis.call('set', KEYS[1], ARGV[1])" 1 key ?"#];
    [test_obfuscate_redis_string_evalsha] ["EVALSHA 1b936e3fe509bcbc9cd0664897bbe8fd0ac95f9e 2 k1 k2 a1 a2"] ["EVALSHA 1b936e3fe509bcbc9cd0664897bbe8fd0ac95f9e 2 k1 k2 ?"];
    [test_obfuscate_redis_string_fcall_lowercase] ["fcall myfunc 0 a1 a2"] ["fcall myfunc 0 ?"];
    [test_obfuscate_redis_string_fcall_ro] ["FCALL_RO myfunc 1 key arg"] ["FCALL_RO myfunc 1 key ?"];
    [test_obfuscate_redis_string_eval_ro] ["EVAL_RO script 1 key arg"] ["EVAL_RO script 1 key ?"];
    [test_obfuscate_redis_string_evalsha_ro] ["EVALSHA_RO sha 1 key arg"] ["EVALSHA_RO sha 1 key ?"];
    [test_obfuscate_redis_string_eval_no_args] ["EVAL script 2 k1 k2"] ["EVAL script 2 k1 k2"];
    [test_obfuscate_redis_string_eval_huge_numkeys] ["EVAL script 9223372036854775807 k1 k2"] ["EVAL script 9223372036854775807 k1 k2"];
    [test_obfuscate_redis_string_eval_overflowing_numkeys] ["EVAL script 99999999999999999999 k1 k2"] ["EVAL script 99999999999999999999 ?"];
    [test_obfuscate_redis_string_eval_invalid_numkeys] ["EVAL script notanumber k1 a1"] ["EVAL script notanumber ?"];
    [test_obfuscate_redis_string_eval_negative_numkeys] ["EVAL script -1 a1"] ["EVAL script -1 ?"];
    [test_obfuscate_redis_string_eval_no_keys] ["EVAL script 1"] ["EVAL script 1"];
    [test_obfuscate_redis_string_bitfield_multi_set] ["BITFIELD key SET i8 0 100 SET i8 8 200"] ["BITFIELD key SET i8 0 ? SET i8 8 ?"];
    [test_obfuscate_redis_string_bitfield_mixed] ["BITFIELD key set i8 0 100 INCRBY i8 0 5 OVERFLOW SAT SET u4 4 7 GET u4 4"] ["BITFIELD key set i8 0 ? INCRBY i8 0 5 OVERFLOW SAT SET u4 4 ? GET u4 4"];
    [test_obfuscate_redis_string_bitfield_value_named_set] ["BITFIELD key SET i8 0 SET"] ["BITFIELD key SET i8 0 ?"];
    [test_obfuscate_redis_string_bitfield_value_named_set_then_set] ["BITFIELD key SET i8 0 set SET u4 4 7"] ["BITFIELD key SET i8 0 ? SET u4 4 ?"];
    [test_obfuscate_redis_string_bitfield_value_named_set_starts_set] ["BITFIELD key SET i8 0 SET i8 0 100"] ["BITFIELD key SET i8 0 ? i8 0 ?"];
    [test_obfuscate_redis_string_zrangebylex] ["ZRANGEBYLEX key [aaa (g LIMIT 0 10"] ["ZRANGEBYLEX key ? ? LIMIT 0 10"];
    [test_obfuscate_redis_string_zrevrangebylex_lowercase] ["zrevrangebylex key (g [aaa"] ["zrevrangebylex key ? ?"];
    [test_obfuscate_redis_string_zlexcount] ["ZLEXCOUNT key - +"] ["ZLEXCOUNT key ? ?"];
    [test_obfuscate_redis_string_zremrangebylex] ["ZREMRANGEBYLEX key [alpha [omega"] ["ZREMRANGEBYLEX key ? ?"];
    [test_obfuscate_redis_string_zrangebylex_no_range] ["ZRANGEBYLEX key"] ["ZRANGEBYLEX key"];
    [test_obfuscate_redis_string_zrange_bylex] ["ZRANGE key [aaa (g BYLEX LIMIT 0 10"] ["ZRANGE key ? ? BYLEX LIMIT 0 10"];
    [test_obfuscate_redis_string_zrange_bylex_lowercase] ["zrange key (g [aaa bylex rev"] ["zrange key ? ? bylex rev"];
    [test_obfuscate_redis_string_zrange_index] ["ZRANGE key 0 -1 WITHSCORES"] ["ZRANGE key 0 -1 WITHSCORES"];
    [test_obfuscate_redis_string_zrange_byscore] ["ZRANGE key 0 10 BYSCORE"] ["ZRANGE key 0 10 BYSCORE"];
    [test_obfuscate_redis_string_zrangestore_bylex] ["ZRANGESTORE dst src [aaa (g BYLEX"] ["ZRANGESTORE dst src ? ? BYLEX"];
    [test_obfuscate_redis_string_zrangestore_index] ["ZRANGESTORE dst src 0 -1"] ["ZRANGESTORE dst src 0 -1"];
    [test_obfuscate_redis_string_zrange_bounds_named_bylex] ["ZRANGE key bylex bylex"] ["ZRANGE key bylex bylex"];
    [test_obfuscate_redis_string_lpushx_multi] ["LPUSHX key value1 value2 value3"] ["LPUSHX key ?"];
    [test_obfuscate_redis_string_rpushx_multi] ["RPUSHX key value1 value2 value3"] ["RPUSHX key ?"];
    [test_obfuscate_redis_string_pfadd] ["PFADD key element1 element2"] ["PFADD key ?"];
    [test_obfuscate_redis_string_pfadd_key_only] ["PFADD key"] ["PFADD key"];
    [test_obfuscate_redis_string_set_ifeq] ["SET key value IFEQ old-value"] ["SET key ? IFEQ ?"];
    [test_obfuscate_redis_string_set_ifne_options] ["set key value ifne old-value GET EX 60"] ["set key ? ifne ? GET EX 60"];
    [test_obfuscate_redis_string_set_ifdeq] ["SET key value IFDEQ 4b0d1c0e2f7a9b33 KEEPTTL"] ["SET key ? IFDEQ ? KEEPTTL"];
    [test_obfuscate_redis_string_set_ifdne] ["SET key value IFDNE 4b0d1c0e2f7a9b33"] ["SET key ? IFDNE ?"];
    [test_obfuscate_redis_string_set_value_named_ifeq] ["SET key IFEQ IFEQ ifeq EX 60"] ["SET key ? IFEQ ? EX 60"];
    [test_obfuscate_redis_string_set_ifeq_no_value] ["SET key value IFEQ"] ["SET key ? IFEQ"];
    [test_obfuscate_redis_string_set_nx_px] ["SET key value NX PX 100"] ["SET key ? NX PX 100"];
    [test_obfuscate_redis_string_delex] ["DELEX key"] ["DELEX key"];
    [test_obfuscate_redis_string_delex_ifeq] ["DELEX key IFEQ value"] ["DELEX key IFEQ ?"];
    [test_obfuscate_redis_string_delex_ifne_lowercase] ["delex key ifne value"] ["delex key ifne ?"];
    [test_obfuscate_redis_string_delex_ifdeq] ["DELEX key IFDEQ 4b0d1c0e2f7a9b33"] ["DELEX key IFDEQ ?"];
    [test_obfuscate_redis_string_delex_key_named_ifeq] ["DELEX ifeq IFNE value"] ["DELEX ifeq IFNE ?"];
    [test_obfuscate_redis_string_msetex] ["MSETEX 2 k1 v1 k2 v2 NX EX 60"] ["MSETEX 2 k1 ? k2 ? NX EX 60"];
    [test_obfuscate_redis_string_msetex_keepttl] ["msetex 1 key value keepttl"] ["msetex 1 key ? keepttl"];
    [test_obfuscate_redis_string_msetex_zero_numkeys] ["MSETEX 0 k1 v1"] ["MSETEX 0 ?"];
    [test_obfuscate_redis_string_msetex_zero_numkeys_only] ["MSETEX 0"] ["MSETEX 0"];
    [test_obfuscate_redis_string_msetex_too_few_pairs] ["MSETEX 3 k1 v1 k2 v2"] ["MSETEX 3 ?"];
    [test_obfuscate_redis_string_msetex_too_many_pairs] ["MSETEX 1 k1 v1 k2 v2"] ["MSETEX 1 k1 ? ?"];
    [test_obfuscate_redis_string_msetex_extra_value] ["MSETEX 1 session hello secret"] ["MSETEX 1 session ? ?"];
    [test_obfuscate_redis_string_msetex_flags] ["msetex 1 k v px 100 keepttl"] ["msetex 1 k ? px 100 keepttl"];
    [test_obfuscate_redis_string_msetex_unknown_after_flag] ["MSETEX 1 k v NX secret"] ["MSETEX 1 k ? ?"];
    [test_obfuscate_redis_string_msetex_dangling_expiration] ["MSETEX 1 k v EX"] ["MSETEX 1 k ? EX"];
    [test_obfuscate_redis_string_msetex_invalid_numkeys] ["MSETEX notanumber k1 v1"] ["MSETEX notanumber ?"];
    [test_obfuscate_redis_string_msetex_overflowing_numkeys] ["MSETEX 18446744073709551615 k1 v1"] ["MSETEX 18446744073709551615 ?"];
    [test_obfuscate_redis_string_msetex_no_field_condition] ["MSETEX 1 k v FNX"] ["MSETEX 1 k ? ?"];
    [test_obfuscate_redis_string_msetex_out_of_range_expiration] ["MSETEX 1 k v PX 9223372036854775808"] ["MSETEX 1 k ? ?"];
    [test_obfuscate_redis_string_client_kill_user] ["CLIENT KILL USER alice"] ["CLIENT KILL USER ?"];
    [test_obfuscate_redis_string_client_kill_user_as_value] ["CLIENT KILL ADDR user USER bob"] ["CLIENT KILL ADDR user USER ?"];
    [test_obfuscate_redis_string_client_list_user] ["CLIENT LIST USER alice"] ["CLIENT LIST USER alice"];
    [test_obfuscate_redis_string_saddex] ["SADDEX key MNX EX 60 MEMBERS 2 m1 m2"] ["SADDEX key MNX EX 60 MEMBERS 2 ?"];
    [test_obfuscate_redis_string_saddex_key_named_members] ["saddex members members 1 m1"] ["saddex members members 1 ?"];
    [test_obfuscate_redis_string_saddex_no_members] ["SADDEX key m1 m2"] ["SADDEX key ?"];
    [test_obfuscate_redis_string_sexpire] ["SEXPIRE key 60 NX MEMBERS 2 m1 m2"] ["SEXPIRE key 60 NX MEMBERS 2 ?"];
    [test_obfuscate_redis_string_sexpireat] ["SEXPIREAT key 1893456000 MEMBERS 1 m1"] ["SEXPIREAT key 1893456000 MEMBERS 1 ?"];
    [test_obfuscate_redis_string_spexpire] ["SPEXPIRE key 60000 GT MEMBERS 1 m1"] ["SPEXPIRE key 60000 GT MEMBERS 1 ?"];
    [test_obfuscate_redis_string_spexpireat] ["SPEXPIREAT key 1893456000000 MEMBERS 1 m1"] ["SPEXPIREAT key 1893456000000 MEMBERS 1 ?"];
    [test_obfuscate_redis_string_spersist] ["SPERSIST key MEMBERS 2 m1 m2"] ["SPERSIST key MEMBERS 2 ?"];
    [test_obfuscate_redis_string_sttl] ["STTL key MEMBERS 1 m1"] ["STTL key MEMBERS 1 ?"];
    [test_obfuscate_redis_string_spttl] ["spttl key members 1 m1"] ["spttl key members 1 ?"];
    [test_obfuscate_redis_string_sexpiretime] ["SEXPIRETIME key MEMBERS 1 m1"] ["SEXPIRETIME key MEMBERS 1 ?"];
    [test_obfuscate_redis_string_spexpiretime] ["SPEXPIRETIME key MEMBERS 1 m1"] ["SPEXPIRETIME key MEMBERS 1 ?"];
    [test_obfuscate_redis_string_sttl_no_members_count] ["STTL key MEMBERS"] ["STTL key MEMBERS"];
    [test_obfuscate_redis_string_zmovemember] ["ZMOVEMEMBER src dst XX MEMBERS 2 m1 m2"] ["ZMOVEMEMBER src dst XX MEMBERS 2 ?"];
    [test_obfuscate_redis_string_zmovemember_dst_named_members] ["ZMOVEMEMBER src members MEMBERS 1 m1"] ["ZMOVEMEMBER src members MEMBERS 1 ?"];
    [test_obfuscate_redis_string_arset] ["ARSET key 0 v1 v2"] ["ARSET key 0 ?"];
    [test_obfuscate_redis_string_armset] ["ARMSET key 0 v1 5 v2"] ["ARMSET key 0 ? 5 ?"];
    [test_obfuscate_redis_string_arinsert] ["arinsert key v1 v2"] ["arinsert key ?"];
    [test_obfuscate_redis_string_arring] ["ARRING key 10 v1 v2"] ["ARRING key 10 ?"];
    [test_obfuscate_redis_string_arop_match] ["AROP key 0 -1 MATCH value"] ["AROP key 0 -1 MATCH ?"];
    [test_obfuscate_redis_string_arop_sum] ["AROP key 0 -1 SUM"] ["AROP key 0 -1 SUM"];
    [test_obfuscate_redis_string_argrep] ["ARGREP key 0 -1 EXACT foo MATCH bar OR LIMIT 10 WITHVALUES NOCASE"] ["ARGREP key 0 -1 EXACT ? MATCH ? OR LIMIT 10 WITHVALUES NOCASE"];
    [test_obfuscate_redis_string_argrep_patterns] ["argrep key 0 100 glob user:* re ^a.*z$ and"] ["argrep key 0 100 glob ? re ? and"];
    [test_obfuscate_redis_string_argrep_string_named_match] ["ARGREP key 0 -1 EXACT MATCH"] ["ARGREP key 0 -1 EXACT ?"];
    [test_obfuscate_redis_string_argrep_unknown_token] ["ARGREP key 0 -1 EXACT foo UNKNOWN bar"] ["ARGREP key 0 -1 EXACT ? ?"];
    [test_obfuscate_redis_string_himport_set] ["HIMPORT SET key fieldset v1 v2"] ["HIMPORT SET key fieldset ?"];
    [test_obfuscate_redis_string_himport_prepare] ["HIMPORT PREPARE fieldset f1 f2"] ["HIMPORT PREPARE fieldset f1 f2"];
    [test_obfuscate_redis_string_restore_asking] ["RESTORE-ASKING key 0 serialized REPLACE ABSTTL"] ["RESTORE-ASKING key 0 ? REPLACE ABSTTL"];
    [test_obfuscate_redis_string_function_restore] ["FUNCTION RESTORE serialized REPLACE"] ["FUNCTION RESTORE ? REPLACE"];
    [test_obfuscate_redis_string_function_list] ["FUNCTION LIST LIBRARYNAME mylib"] ["FUNCTION LIST LIBRARYNAME mylib"];
    [test_obfuscate_redis_string_module_load] ["MODULE LOAD /path/to/module.so arg1 arg2"] ["MODULE LOAD /path/to/module.so ?"];
    [test_obfuscate_redis_string_module_load_no_args] ["MODULE LOAD /path/to/module.so"] ["MODULE LOAD /path/to/module.so"];
    [test_obfuscate_redis_string_module_loadex] ["MODULE LOADEX /path/to/module.so CONFIG name1 value1 CONFIG name2 value2 ARGS arg1 arg2"] ["MODULE LOADEX /path/to/module.so CONFIG name1 ? CONFIG name2 ? ARGS ?"];
    [test_obfuscate_redis_string_module_loadex_args_only] ["module loadex /path/to/module.so args arg1"] ["module loadex /path/to/module.so args ?"];
    [test_obfuscate_redis_string_module_loadex_unknown_token] ["MODULE LOADEX /path/to/module.so arg1 arg2"] ["MODULE LOADEX /path/to/module.so ?"];
    [test_obfuscate_redis_string_module_unload] ["MODULE UNLOAD mymodule"] ["MODULE UNLOAD mymodule"];
    [test_obfuscate_redis_string_echo] ["ECHO message"] ["ECHO ?"];
    [test_obfuscate_redis_string_ping] ["PING message"] ["PING ?"];
    [test_obfuscate_redis_string_ping_no_message] ["PING"] ["PING"];
    )]
    #[cfg_attr(miri, ignore = "pure redis string obfuscation; no unsafe in path")]
    #[test]
    fn test_name() {
        let result = obfuscate_redis_string(input);
        assert_eq!(result, expected);
    }

    #[duplicate_item(
    test_name input expected;
    [test_obfuscate_all_redis_args_1] [""] [""];
    [test_obfuscate_all_redis_args_2] ["SET key value"] ["SET ?"];
    [test_obfuscate_all_redis_args_3] ["GET k"] ["GET ?"];
    [test_obfuscate_all_redis_args_4] ["FAKECMD key value hash"] ["FAKECMD ?"];
    [test_obfuscate_all_redis_args_5] ["AUTH password"] ["AUTH ?"];
    [test_obfuscate_all_redis_args_6] ["GET"] ["GET"];
    [test_obfuscate_all_redis_args_7] ["CONFIG SET key value"] ["CONFIG SET ?"];
    [test_obfuscate_all_redis_args_8] ["CONFIG GET key"] ["CONFIG GET ?"];
    [test_obfuscate_all_redis_args_9] ["CONFIG key"] ["CONFIG ?"];
    [test_obfuscate_all_redis_args_10] ["BITFIELD key SET key value GET key"] ["BITFIELD ? SET ? GET ?"];
    [test_obfuscate_all_redis_args_11] ["BITFIELD key INCRBY value"] ["BITFIELD ? INCRBY ?"];
    [test_obfuscate_all_redis_args_12] ["BITFIELD secret key"] ["BITFIELD ?"];
    [test_obfuscate_all_redis_args_13] ["set key value"] ["set ?"];
    [test_obfuscate_all_redis_args_14] ["Get key"] ["Get ?"];
    [test_obfuscate_all_redis_args_15] ["config key"] ["config ?"];
    [test_obfuscate_all_redis_args_16] ["CONFIG get key"] ["CONFIG get ?"];
    [test_obfuscate_all_redis_args_17] ["bitfield key SET key value incrby 3"] ["bitfield ? SET ? incrby ?"];
    [test_obfuscate_fuzzing_unicode] ["\u{00b}ჸ"] ["ჸ"];
    [test_obfuscate_fuzzing_whitespaces] ["ჸ\n\tჸ"] ["ჸ ?"];
    )]
    #[cfg_attr(miri, ignore = "pure redis string obfuscation; no unsafe in path")]
    #[test]
    fn test_name() {
        let result = remove_all_redis_args(input);
        assert_eq!(result, expected);
    }

    /// A line of `tests/data/redis_go_parity.jsonl`.
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct RedisGoParityCase {
        /// Which Go function produced `out`: `quantize` (`QuantizeRedisString`), `obfuscate`
        /// (`ObfuscateRedisString`) or `remove_all_args` (`RemoveAllRedisArgs`).
        #[serde(rename = "fn")]
        func: String,
        #[serde(rename = "in")]
        input: String,
        /// What Go returns for `input`, with a default obfuscator config.
        out: String,
    }

    /// The Agent's Redis obfuscation test cases, as `(file line number, case)`.
    ///
    /// `tests/data/redis_go_parity.jsonl` is a byte-for-byte copy of
    /// `pkg/obfuscate/testdata/redis_obfuscation.jsonl` in DataDog/datadog-agent, which is the
    /// source of truth: change cases there, never here. `scripts/update-redis-go-parity.sh`
    /// refreshes the copy and the agent SHA pinned in `.github/workflows/verify-proto-files.yml`,
    /// which checks on every PR that the copy matches that SHA. A weekly job diffs it against the
    /// agent's `main`. Where we differ from Go, `REDIS_GO_PARITY_EXCEPTIONS` says what we return
    /// instead, and why.
    fn redis_go_parity() -> Vec<(usize, RedisGoParityCase)> {
        include_str!("../tests/data/redis_go_parity.jsonl")
            .lines()
            .enumerate()
            .map(|(i, line)| {
                let case = serde_json::from_str(line)
                    .unwrap_or_else(|err| panic!("redis_go_parity.jsonl:{}: {err}: {line}", i + 1));
                (i + 1, case)
            })
            .collect()
    }

    /// The Rust function that matches each Go function of the corpus.
    fn redis_go_parity_fn(func: &str) -> Option<fn(&str) -> String> {
        match func {
            "quantize" => Some(quantize_redis_string),
            "obfuscate" => Some(obfuscate_redis_string),
            "remove_all_args" => Some(remove_all_redis_args),
            _ => None,
        }
    }

    /// A corpus case where we deliberately return something other than Go.
    struct RedisGoParityException {
        /// The corpus `fn` of the case.
        func: &'static str,
        /// The corpus `in` of the case.
        input: &'static str,
        /// What we return instead of the corpus `out`.
        ours: &'static str,
        /// Why we differ from Go.
        reason: &'static str,
    }

    /// Where we differ from `redis_go_parity`. The test fails when an entry matches Go or no
    /// corpus line, so this list can only shrink. Empty: we match Go on every case today. Add an
    /// entry only for a deliberate difference or a known gap.
    const REDIS_GO_PARITY_EXCEPTIONS: &[RedisGoParityException] = &[];

    #[cfg_attr(miri, ignore = "pure redis string obfuscation; no unsafe in path")]
    #[test]
    fn test_redis_matches_go() {
        use core::fmt::Write;

        let cases = redis_go_parity();
        let mut errors = String::new();
        let mut used = vec![false; REDIS_GO_PARITY_EXCEPTIONS.len()];
        for (line, case) in &cases {
            let (func, input) = (case.func.as_str(), case.input.as_str());
            let Some(rust_fn) = redis_go_parity_fn(func) else {
                panic!("redis_go_parity.jsonl:{line}: unknown fn {func:?}");
            };
            let exception = REDIS_GO_PARITY_EXCEPTIONS
                .iter()
                .position(|e| e.func == func && e.input == input);
            let want = match exception {
                Some(e) => {
                    used[e] = true;
                    let exception = &REDIS_GO_PARITY_EXCEPTIONS[e];
                    if exception.ours == case.out {
                        let _ = writeln!(
                            errors,
                            "redis_go_parity.jsonl:{line}: {func} {input:?}: exception matches \
                             Go, remove it (was: {})",
                            exception.reason
                        );
                    }
                    exception.ours
                }
                None => case.out.as_str(),
            };
            let got = rust_fn(input);
            if got != want {
                let _ = writeln!(
                    errors,
                    "redis_go_parity.jsonl:{line}: {func} {input:?}\n  expected {want:?}\n  \
                     got      {got:?}"
                );
            }
        }
        for (exception, used) in REDIS_GO_PARITY_EXCEPTIONS.iter().zip(used) {
            if !used {
                let _ = writeln!(
                    errors,
                    "{} {:?}: exception without a corpus line",
                    exception.func, exception.input
                );
            }
        }
        assert!(errors.is_empty(), "{errors}");
    }
}
