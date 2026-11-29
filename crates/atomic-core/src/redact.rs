// SPDX-License-Identifier: Apache-2.0

//! Secrets out of what atomic writes about itself: its log lines, its spans'
//! attributes, and error messages that may carry a provider's response.
//!
//! A secret is found by its shape (the formats of well-known API keys and
//! tokens, JSON Web Tokens, private key blocks), even right after an escape
//! or a terminal colour, or by a name beside it: a value assigned to a
//! secret's name (`password`, `api_key`, `AWS_SECRET_KEY`, `AccountKey`,
//! `DB_PASS`), or a credential-looking value assigned to a name that hints
//! at one (`token`, `pass`); an authorization or cookie header; a password
//! or token in a URL; a value after a secret-named command-line flag; a
//! secret-named field in JSON; and a header given as a name and value pair.
//! Every rule is one pass over the text, and callers bound what they redact
//! ([`excerpt`], [`bounded`], [`tail`]).
//!
//! The known-format finder (its table of prefixes, the JSON Web Token scan,
//! the AWS access key ID check, the private key block finder and the rule
//! for where a token may start) is adapted from rig-core's redaction module
//! (MIT); see THIRD-PARTY-NOTICES.md.
//!
//! This is best effort, and it over-matches on purpose: a password in prose, a
//! bare random string or anything encoded is not found, and a wrong match only
//! loses a little text from a log. So it is applied to what atomic reports
//! about a run, never to what a model reads or writes, where it would damage
//! code.

use regex::{Captures, Regex};
use serde_json::Value;
use std::borrow::Cow;
use std::io::Write as _;
use std::sync::LazyLock;

#[cfg(test)]
mod tests;

/// What a secret is replaced with.
pub const REDACTED: &str = "[REDACTED]";

/// Parts of a name that make it a secret's name on their own: `password`,
/// `DB_PASSWORD`, `client_secret`.
const STRONG_PARTS: &[&str] = &[
    "password",
    "passwd",
    "passphrase",
    "passcode",
    "pwd",
    "secret",
    "secrets",
    "apikey",
];
/// Endings of a name's parts run together that make it a secret's name:
/// `apikey`, `MyPassWord`, `clientsecret`.
const STRONG_ENDINGS: &[&str] = &[
    "password",
    "passwd",
    "passphrase",
    "secret",
    "apikey",
    "accesskey",
    "secretkey",
    "privatekey",
    "accountkey",
    "subscriptionkey",
    "authkey",
    "accesstoken",
    "authtoken",
    "refreshtoken",
];
/// Parts that name a secret when another part qualifies them (`DB_PASS`,
/// `GH_PAT`, `accessToken`, `X-Amz-Signature`), and only hint at one alone
/// (`pass`, `token`).
const WEAK_PARTS: &[&str] = &[
    "credential",
    "credentials",
    "token",
    "pass",
    "pat",
    "signature",
    "sig",
    "auth",
    "cookie",
    "authorization",
];
/// Words that make the `token` right after them a count of tokens or a kind
/// of token rather than a credential: `max_token`, `prompt_token`,
/// `error_token`, `next_token`.
const TOKEN_KINDS: &[&str] = &[
    "max",
    "min",
    "count",
    "total",
    "limit",
    "num",
    "used",
    "prompt",
    "completion",
    "reasoning",
    "error",
    "next",
    "eos",
    "bos",
    "special",
];
/// Words that make the `tokens` right after them a count, though `token`
/// alone after them may be a credential: `input_tokens`, but
/// `--input-token`.
const COUNTED_KINDS: &[&str] = &["input", "output", "cached"];
/// What makes `key` a secret's name: `api_key`, `AccountKey`,
/// `Ocp-Apim-Subscription-Key`. `key` alone, `primary_key` or `KeyError`
/// are not.
const KEY_QUALIFIERS: &[&str] = &[
    "api",
    "access",
    "secret",
    "private",
    "auth",
    "account",
    "subscription",
    "client",
    "master",
    "encryption",
    "signing",
    "sas",
    "storage",
    "app",
    "service",
    "license",
    "ssh",
    "deploy",
    "webhook",
    "session",
];
/// Parts that say a name is about a secret rather than one: its size, its
/// kind, where it is kept. `max_tokens`, `token_count`, `api_key_env` and
/// `token_file` hold no secret.
const NOT_SECRET_PARTS: &[&str] = &[
    "count",
    "max",
    "min",
    "limit",
    "usage",
    "total",
    "len",
    "length",
    "size",
    "budget",
    "input",
    "output",
    "prompt",
    "completion",
    "cached",
    "reasoning",
    "type",
    "kind",
    "name",
    "url",
    "uri",
    "endpoint",
    "env",
    "file",
    "path",
    "expires",
    "expiry",
    "ttl",
    "timeout",
    "header",
    "error",
    "method",
    "mode",
    "scheme",
    "provider",
    "source",
    "policy",
    "strategy",
    "format",
    "version",
    "status",
    "state",
];
/// Values that are words, not secrets, even beside a secret's name:
/// `token: expired`, `password: required`, `ExpiredToken: The token…`.
const STOPWORDS: &[&str] = &[
    "a",
    "an",
    "the",
    "is",
    "are",
    "was",
    "were",
    "be",
    "been",
    "not",
    "no",
    "yes",
    "ok",
    "on",
    "off",
    "to",
    "of",
    "for",
    "in",
    "and",
    "or",
    "it",
    "this",
    "that",
    "set",
    "unset",
    "none",
    "null",
    "nil",
    "true",
    "false",
    "undefined",
    "required",
    "optional",
    "missing",
    "invalid",
    "expired",
    "revoked",
    "denied",
    "refused",
    "rejected",
    "failed",
    "empty",
    "unknown",
    "error",
    "provided",
    "present",
    "absent",
    "hidden",
    "redacted",
    "masked",
    "string",
    "str",
    "boolean",
    "bool",
    "number",
    "int",
    "integer",
    "object",
    "array",
    "any",
    "value",
    "default",
];
/// The most of any input atomic redacts in one piece: longer text is cut
/// first (see [`excerpt`]), so a huge provider body or stderr costs little.
pub const MAX_TEXT: usize = 64 * 1024;
/// How deep JSON text inside JSON strings is opened. Each level doubles its
/// escaping, and opening without a bound could overflow the stack. Deeper,
/// a string that starts as JSON does is hidden whole (see
/// [`redact_string`]).
const MAX_NESTED_JSON: usize = 4;

/// Token formats of well-known providers: a prefix, and the least number of
/// characters after it.
const KEY_PREFIXES: &[(&str, usize)] = &[
    ("sk-ant-", 16),
    ("gsk_", 20),
    ("xai-", 20),
    ("nvapi-", 20),
    ("npm_", 30),
    ("whsec_", 20),
    ("xoxe-", 10),
    ("xapp-", 10),
    ("sk-proj-", 16),
    ("sk-svcacct-", 16),
    ("sk-", 32),
    ("AIza", 30),
    ("github_pat_", 22),
    ("ghp_", 30),
    ("gho_", 30),
    ("ghu_", 30),
    ("ghs_", 30),
    ("ghr_", 30),
    ("glpat-", 20),
    ("xoxa-", 10),
    ("xoxb-", 10),
    ("xoxp-", 10),
    ("xoxr-", 10),
    ("xoxs-", 10),
    ("sk_live_", 16),
    ("sk_test_", 16),
    ("rk_live_", 16),
    ("rk_test_", 16),
    ("hf_", 30),
];

/// Formats whose prefix ends in a dot: Google OAuth access tokens and
/// SendGrid keys (which have a second dotted part).
const DOTTED_PREFIXES: &[(&str, usize)] = &[("ya29.", 20), ("SG.", 16)];

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("these patterns are fixed, and a test compiles them all")
}

/// A command-line flag and its value: `--password x`, at the start of the
/// text or after a space, a quote, a bracket or a comma, and as two items of
/// an argument list, `"--token", "abc"`. A value may be quoted with escaped
/// quotes, `--password \"x\"`, as in a command held in JSON in a string, at
/// any depth of escaping.
static FLAG: LazyLock<Regex> = LazyLock::new(|| regex(&flag_pattern()));
/// [`FLAG`] where a text starts, and nowhere after.
static FLAG_AT_START: LazyLock<Regex> =
    LazyLock::new(|| regex(&format!("^(?:{})", flag_pattern())));
fn flag_pattern() -> String {
    format!(
        r#"(?:^|[\s"'\[,])(--?([A-Za-z0-9][A-Za-z0-9-]*){separator})({escaped}"[^"\n]*"|'[^'\n]*'|\[REDACTED\]|[^\s"',\]-][^\s"',\]]*)"#,
        separator = FLAG_SEPARATOR,
        escaped = escaped_quoted(),
    )
}
/// What separates a flag from its value: space, or the escaped or plain
/// quotes and comma between two items of an argument list.
const FLAG_SEPARATOR: &str = r#"(?:\s+|\\*["']\s*,\s*\\*["'])"#;
/// The alternatives of [`FLAG`]'s value for one in escaped quotes, `\"x\"`
/// or `\\\"x\\\"`, tried before a bare value would take the backslash:
/// closed by the first quote after it, which must be escaped as the opening
/// one is. A quote escaped otherwise is another value's, and the value is
/// then read as a bare one, by its backslashes alone.
fn escaped_quoted() -> String {
    let mut alternatives = String::new();
    for escapes in 1..=MAX_QUOTE_ESCAPES {
        for quote in ['"', '\''] {
            alternatives.push_str(&format!(
                r"\\{{{escapes}}}{quote}(?:[^{quote}\n]*[^\\{quote}\n])?\\{{{escapes}}}{quote}|"
            ));
        }
    }
    alternatives
}
/// The most backslashes before a quote [`FLAG`] reads as escaping it.
const MAX_QUOTE_ESCAPES: usize = 8;
/// A flag and what separates it from its value, as [`FLAG`] reads them.
static FLAG_HEAD: LazyLock<Regex> = LazyLock::new(|| {
    regex(&format!(
        r#"(?:^|[\s"'\[,])--?([A-Za-z0-9][A-Za-z0-9-]*){FLAG_SEPARATOR}"#
    ))
});
/// An authorization, cookie or API key header and its value, to the end of
/// the line or the quote around it.
static HEADER: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r#"(?i)\b((?:proxy-)?authorization|(?:set-)?cookie|x-api-key|x-auth-token)(\\*["']?[ \t]*:[ \t]*\\*["']?)([^\n"'\\]+)"#,
    )
});
// A quote inside a header parameter may be an HTTP token character
// (apostrophe) or the start of a quoted value, rather than the surrounding
// log message's delimiter. Consume the ambiguous header through end of line.
const HTTP_TOKEN_BYTE: &str = r"[a-zA-Z0-9!#$%&'*+.^_`|~-]";
static QUOTED_HEADER_PARAMETER: LazyLock<Regex> = LazyLock::new(|| {
    regex(&format!(
        r#"(?i)\b((?:proxy-)?authorization|(?:set-)?cookie)(\\*["']?[ \t]*:[ \t]*\\*["']?)(?:[^\n"'\\]*=(?:[^\n"'\\]*\\*'|[ \t]*\\*")|(?:{t}+[ \t]+)?{t}*'{t}*[ \t]*=|{t}*'{t}*[ \t]+[a-z0-9._~+/=-])[^\n]*"#,
        t = HTTP_TOKEN_BYTE,
    ))
});
static SCHEME: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?i)\b(bearer|basic)(\s+)([a-z0-9._~+/=-]{8,})"));
/// A name and value pair written as JSON text, or as Python writes a
/// dict, its quotes escaped to any depth, name first: `"name": "X-Api-Key",
/// "value": "`, with `key`, `header` or `headerName` for `name` and
/// `headerValue` for `value`, in any case (`Name`, `Value`), and up to
/// four other fields between, up to the value's opening quote, whose
/// backslashes are the second group and which the third is, or the bracket
/// that opens a value of more than a string, the fourth.
static PAIR_NAME_FIRST: LazyLock<Regex> = LazyLock::new(|| {
    regex(&format!(
        r#"{PAIR_KEY}\s*:\s*\\*["']{PAIR_NAME_TEXT}\\*["'](?:\s*,\s*{PAIR_FIELD}){{0,4}}?\s*,\s*{PAIR_VALUE_KEY}\s*:\s*(?:(\\*)(["'])|([{{\[]))"#
    ))
});
/// The same pair, value first: `"value": "`, up to its opening quote.
static PAIR_VALUE_OPEN: LazyLock<Regex> =
    LazyLock::new(|| regex(&format!(r#"{PAIR_VALUE_KEY}\s*:\s*(\\*)(["'])"#)));
/// What follows a value given first, from its closing quote: `", "name":
/// "X-Api-Key"`, with up to four other fields between.
static PAIR_NAME_AFTER: LazyLock<Regex> = LazyLock::new(|| regex(&pair_name_after(r#"\\*["']"#)));
/// The same, with the name's closing quote cut off where the text ends.
static PAIR_NAME_CUT: LazyLock<Regex> = LazyLock::new(|| regex(&pair_name_after(r"\z")));
/// [`PAIR_NAME_AFTER`]'s pattern, with what ends the name.
fn pair_name_after(end: &str) -> String {
    format!(
        r#"^\\*["']\s*,\s*(?:{PAIR_FIELD}\s*,\s*){{0,4}}?{PAIR_KEY}\s*:\s*\\*["']{PAIR_NAME_TEXT}{end}"#
    )
}
/// A pair as an array, `["X-Api-Key", "`, up to its value's opening quote.
static PAIR_LISTED: LazyLock<Regex> = LazyLock::new(|| {
    regex(&format!(
        r#"\[\s*\\*["']{PAIR_NAME_TEXT}\\*["']\s*,\s*(\\*)(["'])"#
    ))
});
/// A field that names a pair, `"name"`, in any case.
const PAIR_KEY: &str = r#"\\*["'](?i:name|key|header|headername)\\*["']"#;
/// A pair's name, which may hold `\u` escapes, as the first group.
const PAIR_NAME_TEXT: &str = r#"((?:[^"'\\\n]|\\+u[0-9a-fA-F]{4}){1,128})"#;
/// The field that holds a pair's value, `"value"`, in any case.
const PAIR_VALUE_KEY: &str = r#"\\*["'](?i:value|headervalue)\\*["']"#;
/// Another field of a pair's object, between its name and value: a word,
/// then a short string, number or word.
const PAIR_FIELD: &str = r#"\\*["'][A-Za-z_][A-Za-z0-9_.-]{0,63}\\*["']\s*:\s*(?:\\*["'][^"'\\\n]{0,128}\\*["']|[A-Za-z0-9.+-]{1,32})"#;
/// A URL's password, to the last `@` before its host.
static URL_PASSWORD: LazyLock<Regex> =
    LazyLock::new(|| regex(r#"(?i)\b([a-z][a-z0-9+.-]*://[^\s/:@'"]*:)([^\s/'"]+)(@)"#));
/// A URL whose user is a token, as `https://TOKEN@host` gives one to git.
static URL_USERINFO: LazyLock<Regex> =
    LazyLock::new(|| regex(r#"(?i)\b([a-z][a-z0-9+.-]*://)([^\s/:@'"]+)(@)"#));
/// References to a secret rather than the secret: `$NAME`, `${NAME}`,
/// `${{ expression }}`, `%NAME%`, `{{ template }}`, `<placeholder>` and
/// masks such as `***`.
static REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"^(?:\$\{?[A-Z_][A-Z0-9_]*\}?|\$\{\{[^{}]*\}\}|%[A-Za-z_][A-Za-z0-9_]*%|\{\{[^{}]*\}\}|<[^<>\n]{1,64}>|\*{3,}|x{3,}|X{3,}|\.{3,}|…)$",
    )
});
/// Webhook URLs whose path is their secret: Slack's, Discord's and
/// Microsoft Teams', and Telegram's bot URLs, whose token is a number, a
/// colon and the secret (`/botinfo` is not one). The host is kept, the path
/// redacted.
static WEBHOOK: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"(?i)\b(https?://(?:hooks\.slack\.com/(?:services|workflows|triggers)/|(?:canary\.|ptb\.)?discord(?:app)?\.com/api/(?:v[0-9]+/)?webhooks/|[a-z0-9-]+\.webhook\.office\.com/webhookb2/|outlook\.office\.com/webhook/))[A-Za-z0-9@/_.%:-]+|\b(https?://api\.telegram\.org/(?:file/)?bot)[0-9]+:[A-Za-z0-9@/_.%:-]+",
    )
});
static PRIVATE_KEY: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^-----BEGIN ([A-Z ]*PRIVATE KEY|PGP PRIVATE KEY BLOCK)-----"));

/// The parts of a name, lower-cased: split at punctuation and where lower
/// case turns to upper, so `AWS_SECRET_KEY`, `AccountKey` and
/// `X-Amz-Signature` all have their secret word as a part.
fn name_parts(name: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut part = String::new();
    let mut previous_lower = false;
    for c in name.chars() {
        if !c.is_ascii_alphanumeric() {
            parts.extend((!part.is_empty()).then(|| std::mem::take(&mut part)));
            previous_lower = false;
            continue;
        }
        if c.is_ascii_uppercase() && previous_lower {
            parts.push(std::mem::take(&mut part));
        }
        previous_lower = c.is_ascii_lowercase() || c.is_ascii_digit();
        part.push(c.to_ascii_lowercase());
    }
    parts.extend((!part.is_empty()).then_some(part));
    parts
}

/// How surely a name says its value is a secret.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Strength {
    /// Not a secret's name.
    None,
    /// A hint, such as `token` or `pass` alone: the value is a secret only
    /// if it looks like a credential.
    Weak,
    /// A secret's name, such as `password` or `api_key`: any value that is
    /// not a reference, a placeholder or a word is a secret.
    Strong,
}

/// How surely `name` names a secret. A dotted path is judged by its last
/// segment: `input.password` names a password, `process.env.API_KEY` a key.
fn strength(name: &str) -> Strength {
    let last = name.rsplit('.').next().unwrap_or(name);
    let parts = name_parts(last);
    // `auth_method`, `secret_version`, `token_count`: about a secret, said
    // by the name's last word. `PROVIDER_API_KEY` is a key.
    if parts
        .last()
        .is_none_or(|part| NOT_SECRET_PARTS.contains(&part.as_str()))
    {
        return Strength::None;
    }
    let joined = parts.concat();
    let qualified_key = parts
        .windows(2)
        .any(|pair| pair[1] == "key" && KEY_QUALIFIERS.contains(&pair[0].as_str()));
    if qualified_key
        || parts
            .iter()
            .any(|part| STRONG_PARTS.contains(&part.as_str()))
        || STRONG_ENDINGS.iter().any(|end| joined.ends_with(end))
    {
        return Strength::Strong;
    }
    // `key` unqualified, as in `OPENAI_KEY` or `primaryKey`, only hints:
    // `cache-key: v1-deps` holds no secret.
    if parts.iter().any(|part| part == "key") || joined.ends_with("key") {
        return Strength::Weak;
    }
    let weak =
        parts.iter().any(|part| WEAK_PARTS.contains(&part.as_str())) || joined.ends_with("token");
    // `max_token`, `prompt_token`, `input_tokens`, `nextToken`: a count or a
    // kind of token, which only hints, said by the word right before
    // `token`. Never in an all-upper-case name, an environment variable's,
    // where `INPUT_TOKEN` is how GitHub Actions passes a token, and never
    // for `pass` or `auth`: `INPUT_PASS` and `PROVIDER_TOKEN` are secrets'
    // names.
    let upper = !last.bytes().any(|b| b.is_ascii_lowercase());
    let about = !upper
        && parts.windows(2).any(|pair| match pair[1].as_str() {
            "token" => TOKEN_KINDS.contains(&pair[0].as_str()),
            "tokens" => {
                TOKEN_KINDS.contains(&pair[0].as_str()) || COUNTED_KINDS.contains(&pair[0].as_str())
            }
            _ => false,
        });
    match (weak, parts.len()) {
        (false, _) => Strength::None,
        (true, 2..) if about => Strength::Weak,
        // `DB_PASS`, `GH_PAT`, `accessToken`: qualified.
        (true, 2..) => Strength::Strong,
        (true, _) => Strength::Weak,
    }
}

/// Whether a value under `name` is a secret, whatever it looks like.
pub fn is_secret_name(name: &str) -> bool {
    strength(name) == Strength::Strong
}

/// The largest character boundary of `s` at or before byte `at`.
fn floor_boundary(s: &str, at: usize) -> usize {
    let mut at = at.min(s.len());
    while !s.is_char_boundary(at) {
        at -= 1;
    }
    at
}

fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

/// The length of the token at the start of `s`.
fn token_len(s: &str) -> usize {
    s.find(|c: char| !is_token_char(c)).unwrap_or(s.len())
}

/// How long the known-format secret starting `rest` is, if one does.
fn known_shape(rest: &str) -> Option<usize> {
    for (prefix, least) in DOTTED_PREFIXES {
        if let Some(tail) = rest.strip_prefix(prefix) {
            let mut len = token_len(tail);
            if len < *least {
                continue;
            }
            // A second dotted part, as SendGrid's keys have.
            if tail[len..].starts_with('.') && token_len(&tail[len + 1..]) >= *least {
                len += 1 + token_len(&tail[len + 1..]);
            }
            return Some(prefix.len() + len);
        }
    }
    let token = &rest[..token_len(rest)];
    for (prefix, least) in KEY_PREFIXES {
        if let Some(tail) = token.strip_prefix(prefix)
            && tail.len() >= *least
            && tail.chars().any(|c| c.is_ascii_alphabetic())
        {
            return Some(token.len());
        }
    }
    // An AWS access key ID: four letters, then sixteen upper-case letters or
    // digits.
    if token.len() == 20
        && (token.starts_with("AKIA") || token.starts_with("ASIA"))
        && token[4..]
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
    {
        return Some(20);
    }
    // A JSON Web Token: two base64url segments that open with `{"`, and a
    // signature, joined by dots.
    let mut at = 0;
    for _ in 0..2 {
        let part = &rest[at..];
        let len = token_len(part);
        if !part.starts_with("eyJ") || len < 10 || !part[len..].starts_with('.') {
            return None;
        }
        at += len + 1;
    }
    Some(at + token_len(&rest[at..]))
}

/// How many bytes after a backslash make one escape: `\n`, `\t`, `\"`,
/// `\uXXXX`, `\x1b`. What an escape stands for is never part of a token,
/// so a key right after `\n` still starts one, as it does after `\\n`,
/// where JSON inside a JSON string escapes the backslash: the second
/// backslash starts the escape.
fn escape_len(after: &str) -> usize {
    let b = after.as_bytes();
    let hex = |range: std::ops::Range<usize>| {
        b.len() >= range.end && b[range].iter().all(u8::is_ascii_hexdigit)
    };
    match b.first() {
        Some(b'u') if hex(1..5) => 5,
        Some(b'x') if hex(1..3) => 3,
        Some(b'n' | b't' | b'r' | b'b' | b'f' | b'a' | b'v' | b'0' | b'"' | b'\'' | b'/') => 1,
        _ => 0,
    }
}

/// How many bytes the percent-encoded byte starting `rest` takes: `%2F`,
/// or `%252F` when it was encoded twice, and so on; 0 when none starts it.
fn percent_len(rest: &str) -> usize {
    let b = rest.as_bytes();
    let hex = |at: usize| b.len() >= at + 2 && b[at..at + 2].iter().all(u8::is_ascii_hexdigit);
    if b.first() != Some(&b'%') {
        return 0;
    }
    let mut len = 1;
    while b[len..].starts_with(b"25") && hex(len + 2) {
        len += 2;
    }
    if hex(len) { len + 2 } else { 0 }
}

std::thread_local! {
    /// How many steps this thread's scans have taken, for the tests that
    /// check a scan stays linear.
    #[cfg(test)]
    static STEPS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Count `n` steps of a scan (see [`STEPS`]); nothing outside tests.
#[inline]
fn step(n: usize) {
    #[cfg(test)]
    STEPS.with(|steps| steps.set(steps.get() + n as u64));
    #[cfg(not(test))]
    let _ = n;
}

/// ESC as atomic's terminal escaping and Rust's `{:?}` write it, so text
/// escaped before it is redacted hides no token either.
const BRACED_ESC: &[&str] = &["\\u{1b}", "\\u{001b}", "\\u{1B}", "\\u{001B}"];

/// How long the terminal escape sequence starting `rest` is, if one does: a
/// control sequence (`ESC[1;33m`, `ESC[38:5:196m`, `ESC[1 q`), the
/// introducer of a title, link or clipboard write (`ESC]`), or a character
/// set (`ESC(B`). ESC is the byte, or written out as `\u001b`, `\x1b`, `\e`
/// or `\033`. A sequence whose final letter starts a key ends before it:
/// in `ESC[ghp_…` the `g` is the key's.
fn escape_sequence_len(rest: &str) -> Option<usize> {
    let introducer = [
        "\x1b", "\\u001b", "\\u001B", "\\x1b", "\\x1B", "\\e", "\\033",
    ]
    .iter()
    .chain(BRACED_ESC)
    .find(|i| rest.starts_with(**i))?;
    let body = &rest[introducer.len()..];
    let bytes = body.as_bytes();
    match bytes.first()? {
        b'[' => {
            // Parameters, then intermediates, then one final byte.
            let params = bytes[1..]
                .iter()
                .take(256)
                .take_while(|b| matches!(b, b'0'..=b'9' | b';' | b':' | b'?' | b'<' | b'=' | b'>'))
                .count();
            let inter = bytes[1 + params..]
                .iter()
                .take(4)
                .take_while(|b| (0x20..=0x2f).contains(*b))
                .count();
            let fin = *bytes.get(1 + params + inter)?;
            // A backslash starts an escape, `\n` say, not the sequence's
            // end: the sequence stops before it, so what follows the escape
            // starts a token.
            if fin == b'\\' {
                return Some(introducer.len() + 1 + params + inter);
            }
            (0x40..=0x7e)
                .contains(&fin)
                .then_some(introducer.len() + 2 + params + inter)
        }
        // A title, a link or the clipboard: only the introducer is passed
        // over. The body is scanned like any text, so a key in it is found,
        // and its terminator, BEL or ST, is a boundary.
        b']' => Some(introducer.len() + 1),
        b'(' | b')' | b'*' | b'+' | b'-' | b'.' | b'/' => {
            let set = *bytes.get(1)?;
            // A backslash starts an escape, as after `ESC[`.
            if set == b'\\' {
                return Some(introducer.len() + 1);
            }
            (0x30..=0x7e).contains(&set).then_some(introducer.len() + 2)
        }
        _ => None,
    }
}

/// Text after the closing delimiter. An ASCII-armored PGP block can have
/// comment headers containing arbitrary text, including delimiter spellings.
fn after_private_key<'a>(body: &'a str, label: &str) -> Option<&'a str> {
    let end = format!("-----END {label}-----");
    if label != "PGP PRIVATE KEY BLOCK" {
        return body.split_once(&end).map(|(_, after)| after);
    }
    let mut offset = 0;
    for line in body.split_inclusive('\n') {
        if line.trim_end_matches(['\r', '\n', ' ', '\t']) == end {
            return Some(&body[offset + end.len()..]);
        }
        offset += line.len();
    }
    None
}

/// Replace each private key block, and each token of a known format, with
/// [`REDACTED`]; `None` when there is none. A key block with no end runs to
/// the end of the text. A token starts after anything that cannot be part
/// of one, but `/` and `+` (of a path or base64 text) unless `wide`, and,
/// only when `wide`, after a percent-encoded byte and at the letter of an
/// escape (see [`text`], which reads both ways). Each character is looked
/// at a bounded number of times.
fn shapes(input: &str, wide: bool) -> Option<String> {
    let mut out = String::new();
    let mut copied = 0;
    let mut at = 0;
    // Whether a token may start at `at`: not inside a longer word.
    let mut boundary = true;
    while at < input.len() {
        step(1);
        let rest = &input[at..];
        // Checked only where a block starts, so the scan stays linear.
        if let Some(found) = rest
            .starts_with("-----BEGIN ")
            .then(|| PRIVATE_KEY.captures(rest))
            .flatten()
        {
            let len = rest.len() - after_private_key(rest, &found[1]).map_or(0, str::len);
            step(len);
            out.push_str(&input[copied..at]);
            out.push_str(REDACTED);
            at += len;
            copied = at;
            boundary = true;
            continue;
        }
        // A terminal escape sequence, kept as it is: a boundary.
        if let Some(mut len) = escape_sequence_len(rest) {
            if rest[len - 1..].starts_with(|c: char| c.is_ascii_alphanumeric())
                && known_shape(&rest[len - 1..]).is_some()
            {
                len -= 1;
            }
            at += len;
            boundary = true;
            continue;
        }
        let c = rest.chars().next().unwrap_or_default();
        if c == '\\' {
            let escape = escape_len(&rest[1..]);
            // A key can start at the letter an escape would take, as in the
            // path `C:\Users\me\npm_…`: it is hidden, and the letter is
            // kept, so escaped text stays escaped. A key's first letter is
            // its format's, never its secret.
            if wide
                && escape > 0
                && let Some(len) = known_shape(&rest[1..])
            {
                out.push_str(&input[copied..at + 2]);
                out.push_str(REDACTED);
                at += 1 + len;
                copied = at;
                boundary = false;
                continue;
            }
            at += 1 + escape;
            boundary = true;
            continue;
        }
        // A percent-encoded byte, `%2F` in a URL's path say, is passed over
        // as an escape is, so a key right after it starts a token. No key's
        // format starts with two hex digits (a test checks), so no key
        // starts at the first digit passed over, where a token would start
        // without this.
        let encoded = if wide { percent_len(rest) } else { 0 };
        if encoded > 0 {
            at += encoded;
            boundary = true;
            continue;
        }
        if boundary && is_token_char(c) {
            if let Some(len) = known_shape(rest) {
                out.push_str(&input[copied..at]);
                out.push_str(REDACTED);
                at += len;
                copied = at;
            } else {
                // Not a secret: move past the whole token.
                at += token_len(rest).max(c.len_utf8());
            }
            boundary = false;
            continue;
        }
        // The `/` of a path and the `+` of a query or of base64 text join
        // what is either side, unless `wide`: then a key after either, in a
        // URL's path say, starts a token.
        let joining = if wide { "" } else { "/+" };
        boundary = !is_token_char(c) && !joining.contains(c);
        at += c.len_utf8();
    }
    if copied == 0 {
        return None;
    }
    out.push_str(&input[copied..]);
    Some(out)
}

/// A value next to a secret name that is plainly not the secret: a reference
/// to one, a placeholder, a type, or a word.
fn is_not_a_secret(value: &str) -> bool {
    value.is_empty()
        || value == REDACTED
        || value.contains(REDACTED) && value.len() <= REDACTED.len() + 2
        || REFERENCE.is_match(value)
        || STOPWORDS
            .iter()
            .any(|word| value.eq_ignore_ascii_case(word))
}

/// Text that is code rather than a value, which is common beside a word like
/// `token`: a call, a path, a generic type or a reference.
fn looks_like_code(value: &str) -> bool {
    value.ends_with("()")
        || value.ends_with("();")
        || value.contains("::")
        || value.contains("->")
        || value.starts_with('&')
        || value.starts_with("self.")
        || value.starts_with(['=', '>', ':'])
        || (value.contains('<') && value.ends_with('>'))
}

/// Whether `segment` reads as words or a small number rather than random
/// characters: `operator`, `InvalidToken`, `deps`, `v1`, `2024`.
fn is_wordlike(segment: &str) -> bool {
    let b = segment.as_bytes();
    if b.len() <= 3 || (b.len() <= 4 && b.iter().all(u8::is_ascii_digit)) {
        return true;
    }
    // Lower-case words, each but the first may start with a capital.
    let mut previous_upper = false;
    for (i, c) in b.iter().enumerate() {
        match c {
            b'a'..=b'z' => previous_upper = false,
            b'A'..=b'Z' if i == 0 || !previous_upper => previous_upper = true,
            _ => return false,
        }
    }
    !previous_upper
}

/// Whether a value looks like a credential rather than words or a number:
/// a known format, or eight or more characters, no spaces, of at least two
/// kinds (lower case, upper case, digits, symbols), that are not just words
/// and small numbers joined by `-`, `_`, `.`, `/` or `:` (`operator-1`,
/// `InvalidToken`, `v1-deps`).
fn looks_like_credential(value: &str) -> bool {
    if known_shape(value).is_some() {
        return true;
    }
    if value.chars().count() < 8 || value.contains(char::is_whitespace) {
        return false;
    }
    if value.split(['-', '_', '.', '/', ':']).all(is_wordlike) {
        return false;
    }
    let mut kinds = [false; 4];
    for c in value.chars() {
        let kind = if c.is_ascii_lowercase() {
            0
        } else if c.is_ascii_uppercase() {
            1
        } else if c.is_ascii_digit() {
            2
        } else {
            3
        };
        kinds[kind] = true;
    }
    kinds.iter().filter(|k| **k).count() >= 2
}

/// Whether a value beside a name of this strength is the secret.
fn is_secret_value(strength: Strength, value: &str) -> bool {
    match strength {
        Strength::None => false,
        _ if is_not_a_secret(value) => false,
        Strength::Strong => true,
        Strength::Weak => looks_like_credential(value),
    }
}

/// Basic credentials: base64 of `user:password`.
fn is_basic_credential(value: &str) -> bool {
    let value = value.trim_end_matches('=');
    let mut bits = 0u32;
    let mut count = 0;
    let mut decoded = Vec::new();
    for c in value.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return false,
        };
        bits = (bits << 6) | u32::from(v);
        count += 6;
        if count >= 8 {
            count -= 8;
            decoded.push((bits >> count) as u8);
        }
    }
    decoded.contains(&b':') && decoded.iter().all(|b| b.is_ascii_graphic() || *b == b' ')
}

/// The schemes of an `Authorization` header's value.
const SCHEMES: &[&str] = &[
    "bearer",
    "basic",
    "token",
    "digest",
    "negotiate",
    "ntlm",
    "apikey",
    "sharedkey",
    "signature",
    "aws4-hmac-sha256",
];

/// Whether a header's value is a credential: a scheme and what follows it,
/// a cookie's `name=value`, or a value that looks like a key. Not
/// `authorization: denied for user bob`.
fn is_header_secret(header: &str, value: &str) -> bool {
    let value = value.trim();
    let first = value.split_whitespace().next().unwrap_or_default();
    let header = header.to_ascii_lowercase();
    if header.ends_with("cookie") {
        return value.contains('=');
    }
    // A key header holds nothing but its key.
    if header.starts_with("x-") {
        return is_secret_value(Strength::Strong, first);
    }
    let scheme = SCHEMES.iter().any(|s| first.eq_ignore_ascii_case(s));
    // An extension scheme can carry token68 or a list of auth parameters.
    let credential = value[first.len()..].trim_start();
    let token = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
    };
    let extension = token(first)
        && !credential.is_empty()
        && (credential
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~+/=".contains(&b))
            || credential
                .split_once('=')
                .is_some_and(|(name, _)| token(name.trim())));
    (scheme && !credential.is_empty()) || extension || looks_like_credential(first)
}

/// A bracket in `value` closed but never opened in it, at its end.
fn trim_unopened(value: &str) -> &str {
    let mut depth = [0i64; 3];
    for c in value.chars() {
        match c {
            '(' => depth[0] += 1,
            ')' => depth[0] -= 1,
            '[' => depth[1] += 1,
            ']' => depth[1] -= 1,
            '{' => depth[2] += 1,
            '}' => depth[2] -= 1,
            _ => {}
        }
    }
    let mut value = value;
    loop {
        let slot = match value.chars().next_back() {
            Some(')') => 0,
            Some(']') => 1,
            Some('}') => 2,
            _ => return value,
        };
        if depth[slot] >= 0 {
            return value;
        }
        depth[slot] += 1;
        value = &value[..value.len() - 1];
    }
}

/// Whether `rest` starts another assignment, as `page=2` does after `&`.
/// Looks at most a name's length ahead.
fn starts_assignment(rest: &str) -> bool {
    let name = rest
        .bytes()
        .take(128)
        .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
        .count();
    name > 0
        && rest.as_bytes()[0].is_ascii_alphabetic()
        && matches!(rest.as_bytes().get(name), Some(b'=' | b':'))
}

/// The end of a bare value starting `rest`: at white space, a quote, a
/// backtick or an escaped quote; at a `,`, `;` or `&` that ends the text or
/// starts the next assignment (so a query's next parameter is kept); and
/// before closing brackets it did not open.
fn bare_value_len(rest: &str) -> usize {
    let bytes = rest.as_bytes();
    let mut end = rest.len();
    let mut i = 0;
    while i < bytes.len() {
        step(1);
        match bytes[i] {
            b' ' | b'\t' | b'\n' | b'\r' | b'"' | b'\'' | b'`' => {
                end = i;
                break;
            }
            b'\\' if matches!(bytes.get(i + 1), Some(b'"' | b'n' | b'r' | b't')) => {
                end = i;
                break;
            }
            b',' | b';' | b'&' if i + 1 == bytes.len() || starts_assignment(&rest[i + 1..]) => {
                end = i;
                break;
            }
            b',' | b';' if matches!(bytes.get(i + 1), Some(b' ' | b'\t' | b'\n')) => {
                end = i;
                break;
            }
            _ => {}
        }
        i += 1;
    }
    trim_unopened(&rest[..end]).len()
}

/// The end of a quoted value whose opening quote, `quote`, follows `level`
/// backslashes (JSON inside a string escapes its quotes): the first such
/// quote after it at the same level, so `\"` inside `"…"` does not end it.
fn quoted_len(rest: &str, quote: u8, level: usize) -> Option<usize> {
    let bytes = rest.as_bytes();
    let mut backslashes = 0;
    for (i, b) in bytes.iter().enumerate() {
        step(1);
        match *b {
            b'\n' => return None,
            b'\\' => backslashes += 1,
            q if q == quote => {
                let closes = if level == 0 {
                    backslashes % 2 == 0
                } else {
                    backslashes == level
                };
                if closes {
                    return Some(i - backslashes);
                }
                backslashes = 0;
            }
            _ => backslashes = 0,
        }
    }
    None
}

/// Where the value after a separator at `at` starts, past white space and
/// Rust's Debug wrappers (`Some(`, `Secret(`), whose pretty form, `{:#?}`,
/// puts the value on the next line.
fn value_start(input: &str, mut at: usize) -> usize {
    let skip_blanks = |at: usize, newlines: bool| {
        at + input[at..]
            .bytes()
            .take_while(|b| matches!(b, b' ' | b'\t') || newlines && matches!(b, b'\n' | b'\r'))
            .count()
    };
    at = skip_blanks(at, false);
    for _ in 0..3 {
        let rest = &input[at..];
        let ident = rest
            .bytes()
            .take(64)
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
            .count();
        if ident > 0
            && rest.as_bytes()[0].is_ascii_uppercase()
            && rest.as_bytes().get(ident) == Some(&b'(')
        {
            at = skip_blanks(at + ident + 1, true);
        } else {
            break;
        }
    }
    at
}

/// The name before a separator ending at `sep`: back past blanks and a
/// closing quote (escaped or not), then name characters, at most 128.
fn name_before(input: &str, sep: usize) -> Option<(usize, usize)> {
    let bytes = input.as_bytes();
    let mut end = sep;
    while end > 0 && matches!(bytes[end - 1], b' ' | b'\t') {
        end -= 1;
    }
    if end > 0 && matches!(bytes[end - 1], b'"' | b'\'') {
        end -= 1;
        while end > 0 && bytes[end - 1] == b'\\' {
            end -= 1;
        }
    }
    let mut start = end;
    while start > 0
        && end - start < 128
        && (bytes[start - 1].is_ascii_alphanumeric()
            || matches!(bytes[start - 1], b'_' | b'.' | b'-'))
    {
        start -= 1;
    }
    // Not the letter of an escape, as the `n` of `\npassword`.
    if start > 0 && bytes[start - 1] == b'\\' && start < end {
        start += 1;
    }
    (start < end).then_some((start, end))
}

/// The value after a separator: its span and whether it was quoted.
fn value_after(input: &str, at: usize) -> Option<(usize, usize)> {
    let rest = &input[at..];
    let bytes = rest.as_bytes();
    let level = bytes.iter().take_while(|b| **b == b'\\').count();
    match bytes.get(level) {
        // Quotes escaped at most eight deep: each depth's quotes are scanned
        // once, so the scan stays linear.
        Some(q @ (b'"' | b'\'')) if level <= 8 => {
            let start = at + level + 1;
            let len = quoted_len(&input[start..], *q, level)?;
            Some((start, start + len))
        }
        None => None,
        // A placeholder, `<your key>`, or a template, `{{ x }}`, may hold
        // spaces.
        Some(b'<') => {
            let len = rest
                .bytes()
                .take(66)
                .position(|b| b == b'>' || b == b'\n')?;
            (bytes[len] == b'>').then_some((at, at + len + 1))
        }
        // Looked for within a bounded window, so the scan stays linear.
        Some(_) if rest.starts_with("{{") || rest.starts_with("${{") => {
            let window = &rest.as_bytes()[..rest.len().min(256)];
            let close = window.windows(2).position(|w| w == b"}}");
            match close {
                Some(end) if !window[..end].contains(&b'\n') => Some((at, at + end + 2)),
                _ => {
                    let len = bare_value_len(rest);
                    (len > 0).then_some((at, at + len))
                }
            }
        }
        Some(_) => {
            let len = bare_value_len(rest);
            (len > 0).then_some((at, at + len))
        }
    }
}

/// The span of a value at `at` that opens a quote, escaped at most eight
/// deep as [`value_after`] reads one, which nothing closes: up to the end
/// of the line, or, for an escaped quote, the first quote escaped less,
/// which ends the string the value is in; `None` if it is empty or `at`
/// opens no quote.
fn unclosed_value(input: &str, at: usize) -> Option<(usize, usize)> {
    let rest = &input[at..];
    let level = rest.bytes().take_while(|b| *b == b'\\').count();
    if level > 8 || !matches!(rest.as_bytes().get(level), Some(b'"' | b'\'')) {
        return None;
    }
    let start = at + level + 1;
    let mut backslashes = 0;
    let mut end = input.len();
    for (i, b) in input[start..].bytes().enumerate() {
        match b {
            b'\n' => {
                end = start + i;
                break;
            }
            b'\\' => backslashes += 1,
            b'"' | b'\'' if backslashes < level => {
                end = start + i - backslashes;
                break;
            }
            _ => backslashes = 0,
        }
    }
    (start < end).then_some((start, end))
}
/// How many values left as written, one inside another, [`assigned`] reads
/// on inside: past them, a value is passed over whole, so each character
/// is read at most this many times and once more.
const VALUES_WITHIN: usize = 8;

/// Redact the values assigned to secret names in `input`: `name=value`,
/// `name: value`, `name := value`, `'name' => 'value'`. A value left as
/// written is read on inside (see [`assigned_spans`]). What that finds is
/// hidden together with what a reading that passes such a value over whole
/// hides, so reading on never shows what passing over would hide: a value
/// found inside can run on past the one it was found in and take a name
/// that reading would see for part of its own.
fn assigned(input: &str) -> Option<String> {
    let (mut spans, read_on) = assigned_spans(input, VALUES_WITHIN);
    if read_on {
        spans.extend(assigned_spans(input, 0).0);
        spans.sort_unstable();
    }
    let mut out = String::new();
    let mut copied = 0;
    for (from, to) in spans {
        if to <= copied {
            continue;
        }
        if from >= copied {
            out.push_str(&input[copied..from]);
            out.push_str(REDACTED);
        }
        copied = to;
    }
    if copied == 0 {
        return None;
    }
    out.push_str(&input[copied..]);
    Some(out)
}

/// The values [`assigned`] hides in `input`, in order and apart, and
/// whether any was found inside a value left as written. One pass: each
/// separator is looked at once, a name at most 128 characters back, and a
/// value once; a hidden value is passed over, and one left as written is
/// read on inside, `depth` deep, a value that starts there ending within
/// it. Past `depth`, a value left as written is passed over whole, so each
/// character is read at most `depth` times and once more.
fn assigned_spans(input: &str, depth: usize) -> (Vec<(usize, usize)>, bool) {
    let bytes = input.as_bytes();
    let mut spans = Vec::new();
    let mut read_on = false;
    let mut at = 0;
    // Where each value left as written that holds `at` ends, the innermost
    // last.
    let mut within: Vec<usize> = Vec::new();
    while let Some(found) = input[at..].find(['=', ':']) {
        let sep = at + found;
        let next = bytes.get(sep + 1).copied();
        let sep_len = match (bytes[sep], next) {
            // A path, a comparison, a URL: no assignment.
            (b':', Some(b':')) | (b'=', Some(b'=')) | (b'=', Some(b'~')) => {
                at = sep + 2;
                continue;
            }
            (b':', Some(b'/')) => {
                at = sep + 1;
                continue;
            }
            (b':', Some(b'=')) | (b'=', Some(b'>')) => 2,
            _ => 1,
        };
        at = sep + sep_len;
        while within.last().is_some_and(|&end| end <= sep) {
            within.pop();
        }
        let Some((name_start, name_end)) = name_before(input, sep) else {
            continue;
        };
        let mut strength = strength(&input[name_start..name_end]);
        // `api key: …`, `Your API key: …`: qualified by the word before.
        if input[name_start..name_end].eq_ignore_ascii_case("key")
            && name_start > 0
            && bytes[name_start - 1] == b' '
        {
            let from = floor_boundary(input, name_start.saturating_sub(16));
            let before = &input[from..name_start - 1];
            let word = before
                .rsplit(|c: char| !c.is_ascii_alphanumeric())
                .next()
                .unwrap_or_default()
                .to_ascii_lowercase();
            if KEY_QUALIFIERS.contains(&word.as_str()) {
                strength = Strength::Strong;
            }
        }
        if strength == Strength::None {
            continue;
        }
        // A value that starts inside one left as written ends within it,
        // so it never takes that value's closing quote, or what follows,
        // for its own: `auth: "x password='abc" api_key: '…'`. One that
        // starts past its end, as after `token: password:`, ends within the
        // next one out.
        let first = value_start(input, at);
        let limit = within
            .iter()
            .rev()
            .find(|end| **end > first)
            .map_or(input.len(), |end| (*end).max(at));
        let scope = &input[..limit];
        let start = value_start(scope, sep + sep_len);
        let Some((value_from, mut value_to)) = value_after(scope, start) else {
            // A secret value whose quote never closes is bounded by the
            // same enclosing value as the ordinary read above. Keep looking
            // for inner assignments when it holds another separator.
            if limit == input.len()
                && let Some((value_from, value_to)) = unclosed_value(scope, start)
                && !scope[value_from..value_to].contains(['=', ':'])
                && is_secret_value(strength, &scope[value_from..value_to])
            {
                spans.push((value_from, value_to));
                at = value_to;
            }
            continue;
        };
        // What the operating system said of the path before it, as Rust
        // writes it, `Permission denied (os error 13)`: no secret, whatever
        // the path's last name is. Only a bare value set off by a blank, as
        // `path: Permission denied` is: a quoted one runs to its closing
        // quote, and whatever follows the error in it is the value's; and
        // one written hard against its name, `passwd:Permission denied …`,
        // or inside `Some(`, is no error message's shape. The byte after the
        // separator is tested itself, since `value_start` skips `Some(` too.
        // Never under a name a header's name ends, as the header rule finds
        // one, such as `proxy-authorization` or `X-Authorization`: what a
        // header holds is a credential, however it reads, and a later pass
        // over the same text, such as a JSON string's own, takes what this
        // one hid as the header's credential and hides the rest with it.
        let set_off = bytes.get(sep + sep_len).is_some_and(is_blank);
        let header = ends_in_header(&input[name_start..name_end]);
        let bare = set_off && !header;
        let error_len = if value_from == start {
            os_error_len(&scope[value_from..])
        } else {
            None
        };
        let found = spans.len();
        if !(bare && error_len.is_some()) {
            // `authorization=Bearer abc`: the scheme and its credential.
            let value = &input[value_from..value_to];
            if SCHEMES.iter().any(|s| value.eq_ignore_ascii_case(s))
                && scope[value_to..].starts_with(' ')
                && let Some((credential_from, credential_to)) = value_after(scope, value_to + 1)
                && !is_not_a_secret(&input[credential_from..credential_to])
            {
                value_to = credential_to;
                strength = Strength::Strong;
            }
            let value = &input[value_from..value_to];
            let quoted = value_from > start;
            if (quoted || !looks_like_code(value)) && is_secret_value(strength, value) {
                spans.push((value_from, value_to));
            }
        }
        // What follows an operating system's error under a secret's name,
        // `password: Permission denied (os error 13) <secret>`, is no part of
        // the error, and the error took the place where the name's value is
        // looked for: each word after it that looks like a credential is
        // hidden, to the end of the line or the quote around it. Words such
        // as `; try again`, paths, times, URLs, addresses and upper-case
        // identifiers are kept. The words stop at the first one that starts
        // an assignment, `DB_PASSWORD= …`, `api_key => …`, `secret: …`: that
        // is read from there by its own name, as without an error before it.
        if let Some(len) = error_len {
            let after = value_from + len;
            let end = scope[after..]
                .find(['\n', '"', '\'', '\\'])
                .map_or(scope.len(), |i| after + i);
            let mut hidden_to = 0;
            for (from, to) in words(scope, after, end) {
                if word_starts_assignment(scope, from, to) {
                    break;
                }
                let word = &input[from..to];
                if !is_not_a_secret(word)
                    && !reads_as_no_credential(word)
                    && looks_like_credential(word)
                {
                    spans.push((from, to));
                    hidden_to = to;
                }
            }
            // Read on from past the error and what was hidden.
            value_to = value_to.max(after).max(hidden_to);
        }
        if spans.len() > found || error_len.is_some() {
            read_on |= spans.len() > found && !within.is_empty();
            at = at.max(value_to);
        } else if within.len() < depth {
            // A value left as written is read on, from just past its
            // name's separator: what it holds may be an assignment of its
            // own, as in `token: password: hunter2` or
            // `auth: "password=hunter2 foo"`.
            within.push(value_to);
        } else {
            at = at.max(value_to);
        }
    }
    (spans, read_on)
}

/// What the operating system says of a failed file or socket operation, as
/// Rust's `io::Error` writes it: one of these words, then ` (os error N)`.
/// Only these exact words, so nothing else that ends in such a suffix is
/// taken for one.
const OS_ERRORS: &[&str] = &[
    "Permission denied",
    "Operation not permitted",
    "No such file or directory",
    "Not a directory",
    "Is a directory",
    "File exists",
    "Directory not empty",
    "Read-only file system",
    "Too many levels of symbolic links",
    "No space left on device",
    "Device or resource busy",
    "Resource busy",
    "Text file busy",
    "Input/output error",
    "Bad file descriptor",
    "Invalid argument",
    "No such device or address",
    "File name too long",
    "Resource temporarily unavailable",
    "Connection refused",
];

/// Whether `byte` is a space or a tab.
fn is_blank(byte: &u8) -> bool {
    matches!(byte, b' ' | b'\t')
}

/// How long the one of [`OS_ERRORS`] and its ` (os error N)` that `text`
/// starts with is, if it starts with one.
fn os_error_len(text: &str) -> Option<usize> {
    OS_ERRORS.iter().find_map(|words| {
        let rest = text.strip_prefix(words)?.strip_prefix(" (os error ")?;
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        (digits > 0 && rest.as_bytes().get(digits) == Some(&b')'))
            .then(|| text.len() - rest.len() + digits + 1)
    })
}

/// The words of `input` between `from` and `to`, as byte ranges: what lies
/// between blanks and the punctuation that sets a word off, `;,()[]{}<>`,
/// without a `:` at either end. A credential's own `.`, `/`, `+`, `=`, `-`
/// and `_` stay in its word, and so do a time's `:`.
fn words(input: &str, from: usize, to: usize) -> Vec<(usize, usize)> {
    let apart = |c: char| c.is_whitespace() || ";,()[]{}<>".contains(c);
    let mut found = Vec::new();
    let mut push = |s: usize, e: usize| {
        let word = &input[s..e];
        let trimmed = word.trim_start_matches(':');
        let s = s + (word.len() - trimmed.len());
        let e = s + trimmed.trim_end_matches(':').len();
        if s < e {
            found.push((s, e));
        }
    };
    let mut start = None;
    for (i, c) in input[from..to].char_indices() {
        match (apart(c), start) {
            (true, Some(s)) => {
                push(from + s, from + i);
                start = None;
            }
            (false, None) => start = Some(i),
            _ => {}
        }
    }
    if let Some(s) = start {
        push(from + s, to);
    }
    found
}

/// Whether the word of `input` from `from` to `to` starts an assignment: a
/// name, letters, digits, `_`, `-` and `.`, then `=` or `:`, in the word or
/// after blanks past it, as in `DB_PASSWORD=`, `api_key => x`,
/// `client_secret := x`, `token: x`, even with nothing after it.
fn word_starts_assignment(input: &str, from: usize, to: usize) -> bool {
    let name = input[from..to]
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        .count();
    let next = if from + name < to {
        input[from + name..].bytes().next()
    } else {
        input[to..].bytes().find(|b| !is_blank(b))
    };
    name > 0 && matches!(next, Some(b'=' | b':'))
}

/// Whether `word`, after an operating system's error, is plainly something
/// else than a credential: an absolute or relative path, `/var/lib/x`,
/// `./x`, `~/x`; a time, digits and `-:.+TZ` with eight digits or more; a
/// URL, `https://…`; an address, `ops@example.com`; or an upper-case
/// identifier, `ERR_CONN_RESET`.
fn reads_as_no_credential(word: &str) -> bool {
    let path = ["/", "./", "../", "~/"].iter().any(|p| word.starts_with(p));
    let time = word.bytes().filter(u8::is_ascii_digit).count() >= 8
        && word
            .bytes()
            .all(|b| b.is_ascii_digit() || b"-:.+TZ".contains(&b));
    let url = word.contains("://");
    let address = word.split_once('@').is_some_and(|(local, domain)| {
        !local.is_empty()
            && local
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
            && domain.contains('.')
            && domain
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b))
    });
    let identifier = word.contains('_')
        && word.as_bytes().first().is_some_and(u8::is_ascii_uppercase)
        && word.split('_').all(|part| {
            part.bytes().all(|b| b.is_ascii_uppercase()) || part.bytes().all(|b| b.is_ascii_digit())
        });
    path || time || url || address || identifier
}

/// [`FLAG`]'s replacement for a match in `text`.
fn redact_flag(text: &str, captures: &Captures<'_>) -> String {
    redact_flag_within(text, captures, 0)
}

/// How many quotes deep [`redact_flag`] reads the flags of a quoted value
/// that is not a secret itself, `sh -c "login --password x"`.
const FLAG_DEPTH: usize = 4;

/// [`redact_flag`] for a flag `depth` quoted values deep.
fn redact_flag_within(text: &str, captures: &Captures<'_>, depth: usize) -> String {
    let whole = captures.get(0).map_or(0, |m| m.start());
    let value_at = captures.get(3).map_or(0, |m| m.start());
    let prefix = &captures[0][..value_at - whole];
    let raw = &captures[3];
    let strength = strength(&captures[2]);
    // A value in quotes, plain or escaped alike at both ends, is judged by
    // what it holds.
    if let Some((open, inner, close)) = quoted(raw) {
        // Escaped quotes around what reads as more than a value, a name
        // assigned, a flag or a quote, can close on the opening of a value
        // inside it,
        // which hiding them whole would leave bare: read as a bare value
        // instead, by its backslashes, and the rest read on.
        if open.len() > 1 && is_secret_value(strength, inner) && holds_more(inner) {
            let (escapes, rest) = raw.split_at(open.len() - 1);
            let escapes = if is_secret_value(strength, escapes) {
                REDACTED
            } else {
                escapes
            };
            let inside = if depth < FLAG_DEPTH {
                FLAG.replace_all(rest, |c: &Captures<'_>| {
                    redact_flag_within(rest, c, depth + 1)
                })
            } else {
                Cow::Borrowed(rest)
            };
            return format!("{prefix}{escapes}{inside}");
        }
        if is_secret_value(strength, inner) {
            // Escaped quotes are kept, so they still pair, and a flag right
            // after the closing one is still read as one.
            return if open.len() > 1 {
                format!("{prefix}{open}{REDACTED}{close}")
            } else {
                format!("{prefix}{REDACTED}")
            };
        }
        // Not a secret itself, it can hold a command whose flags are, and
        // they were read as part of it: read them again inside the quotes.
        if depth < FLAG_DEPTH && FLAG.is_match(inner) {
            let inside = FLAG.replace_all(inner, |c: &Captures<'_>| {
                redact_flag_within(inner, c, depth + 1)
            });
            return format!("{prefix}{open}{inside}{close}");
        }
        return captures[0].to_string();
    }
    // A separator of an assignment, `--password = x`, is no value: the
    // pair is left to the reading of assignments. Unless a secret's name is
    // assigned right after it, `--password : api_key="x"`: that reading
    // would take the name for the value and leave the name's own value
    // bare, so the separator is judged as the value, and the name after it
    // is read by its own.
    let separator = [":", "=", "=>", ":="].contains(&raw);
    let after = captures.get(0).map_or("", |m| &text[m.end()..]);
    let assigns_next = separator && assigns_secret_next(after);
    if (separator && !assigns_next) || !is_secret_value(strength, raw.trim_matches(['"', '\''])) {
        return captures[0].to_string();
    }
    // A run of backslashes a bare value ends in escapes the quote after it.
    // In an escaped argument list, `[\"--password\", \"x\"]`, that quote
    // closes the one escaped alike before the value: the run is kept, so the
    // quotes still pair. Any other run escapes a quote no reading paired,
    // and is hidden with the value: JSON that this breaks is then hidden
    // whole.
    let value = raw.trim_end_matches('\\');
    let run = &raw[value.len()..];
    let closes_opening = [format!("{run}\""), format!("{run}'")]
        .iter()
        .any(|quote| prefix.ends_with(quote.as_str()));
    let escape = if value.is_empty() {
        ""
    } else if closes_opening {
        run
    } else {
        ""
    };
    format!("{prefix}{REDACTED}{escape}")
}

/// Whether `input` nests quotes at one escaping depth so that no reading
/// can pair them: a flag's quoted value holds a secret-named flag whose own
/// value the quote closing the outer one cuts off, or opens a quote
/// nothing in it closes; or a quoted value closes on a quote that runs
/// straight on into a flag (any flag after a secret's value, a
/// secret-named one after another's). Such text is hidden whole, as
/// reading it as written would.
fn quotes_nest_ambiguously(input: &str) -> bool {
    let quotes = std::cell::OnceCell::new();
    let readings = std::cell::OnceCell::new();
    FLAG_HEAD.captures_iter(input).any(|head| {
        let Some(whole) = head.get(0) else {
            return false;
        };
        if !input[whole.end()..]
            .trim_start_matches('\\')
            .starts_with(['"', '\''])
        {
            return false;
        }
        let quotes = quotes.get_or_init(|| QuotePrefixes::new(input));
        let Some((inner, all, inner_at)) = quotes.prefix(whole.end(), input.len()) else {
            return false;
        };
        // A quoted value closed by a quote that runs straight on into a
        // flag, `"login ["--pw", "x"]"`: the closing quote opens a value
        // inside it. A secret's value so closed is ambiguous whatever flag
        // follows; another's, when a secret-named one does.
        let after = &input[whole.end() + all.len()..];
        let attached = if strength(&head[1]) == Strength::None {
            secret_flag_at(after)
        } else {
            starts_flag(after.as_bytes())
        };
        if attached {
            return true;
        }
        readings
            .get_or_init(|| FlagReadings::new(input, quotes))
            .ambiguous(inner_at, inner_at + inner.len())
    })
}

/// Whether `text` starts with a secret-named flag, `--password` say.
fn secret_flag_at(text: &str) -> bool {
    let name = text.trim_start_matches('-');
    let dashes = text.len() - name.len();
    let end = name
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
        .unwrap_or(name.len());
    (1..=2).contains(&dashes)
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && strength(&name[..end]) != Strength::None
}

/// `input` with each line whose quotes nest ambiguously (see
/// [`quotes_nest_ambiguously`]) hidden whole, its line end kept; `None` if
/// there is none.
fn hide_ambiguous_lines(input: &str) -> Option<String> {
    if !quotes_nest_ambiguously(input) {
        return None;
    }
    let mut hidden = false;
    let lines: String = input
        .split_inclusive('\n')
        .map(|line| {
            let body = line.trim_end_matches(['\n', '\r']);
            if quotes_nest_ambiguously(body) {
                hidden = true;
                format!("{REDACTED}{}", &line[body.len()..])
            } else {
                line.to_owned()
            }
        })
        .collect();
    // Ambiguous only across lines, a flag on one and its value on the
    // next: no line alone can be hidden for it, so all of it is.
    Some(if hidden { lines } else { REDACTED.to_owned() })
}

/// One possible head, including its leading delimiter and complete separator.
/// Adjacent heads can share the last delimiter consumed by their predecessor;
/// a nested reading's start anchor can also begin at the flag itself.
struct FlagHead {
    start: usize,
    token: usize,
    end: usize,
}

#[derive(Clone, Copy)]
struct FlagJump {
    next: usize,
    end: usize,
    reaches: usize,
}

/// Shared summaries of the exact nonoverlapping head-reading chains. Each
/// head is classified once, then doubling summaries bound each nested query
/// to at most usize::BITS lookups instead of visiting overlapping bodies.
/// Construction is O(h log h), storage O(h log h), query O(log h), for h heads.
struct FlagReadings {
    heads: Vec<FlagHead>,
    jumps: Vec<Vec<FlagJump>>,
}

impl FlagReadings {
    fn new(input: &str, quotes: &QuotePrefixes<'_>) -> Self {
        let mut heads = Vec::new();
        let mut reaches = Vec::new();
        let mut from = 0;
        while let Some(captures) = FLAG_HEAD.captures_at(input, from) {
            step(1);
            let whole = captures.get(0).expect("a whole flag head");
            let name = captures.get(1).expect("a flag name");
            let start = whole.start();
            let end = whole.end();
            let token = if input.as_bytes()[start] == b'-' {
                start
            } else {
                start
                    + input[start..]
                        .chars()
                        .next()
                        .expect("a delimiter")
                        .len_utf8()
            };
            let reach = if strength(name.as_str()) == Strength::None {
                0
            } else if input[end..]
                .trim_start_matches('\\')
                .starts_with(['"', '\''])
            {
                quotes
                    .prefix(end, input.len())
                    .map_or(usize::MAX, |(_, all, _)| end + all.len() - 1)
            } else {
                // A bare value is ambiguous only when the enclosing body
                // ends right here, leaving the secret-named head empty.
                end
            };
            heads.push(FlagHead { start, token, end });
            reaches.push(reach);
            // Retain an overlapping head whose delimiter was the final
            // whitespace/quote of this separator. No name occurs inside a
            // separator, so this enumerates every possible next head once.
            from = input[..end]
                .char_indices()
                .next_back()
                .expect("a separator")
                .0;
        }
        let mut jumps = vec![
            heads
                .iter()
                .zip(reaches)
                .map(|(head, reaches)| {
                    step(1);
                    FlagJump {
                        next: heads.partition_point(|next| next.start < head.end),
                        end: head.end,
                        reaches,
                    }
                })
                .collect::<Vec<_>>(),
        ];
        let mut covered = 1usize;
        while covered < heads.len() {
            let previous = jumps.last().expect("the first summary");
            let level = previous
                .iter()
                .map(|first| {
                    step(1);
                    match previous.get(first.next) {
                        Some(second) => FlagJump {
                            next: second.next,
                            end: second.end,
                            reaches: first.reaches.max(second.reaches),
                        },
                        None => *first,
                    }
                })
                .collect();
            jumps.push(level);
            covered = covered.saturating_mul(2);
        }
        Self { heads, jumps }
    }

    fn ambiguous(&self, start: usize, end: usize) -> bool {
        let mut at = self.heads.partition_point(|head| head.start < start);
        if at > 0 && self.heads[at - 1].token == start {
            at -= 1;
        }
        for level in self.jumps.iter().rev() {
            step(1);
            if let Some(jump) = level.get(at)
                && jump.end <= end
            {
                if jump.reaches >= end {
                    return true;
                }
                at = jump.next;
            }
        }
        false
    }
}

/// The next equally escaped quote on the same line, indexed once for all
/// flag readings. Reverse scanning also bounds absent/mismatched lookups:
/// repeated openers never search overlapping suffixes of the input.
struct QuotePrefixes<'a> {
    input: &'a str,
    next: std::collections::HashMap<usize, usize>,
}

impl<'a> QuotePrefixes<'a> {
    fn new(input: &'a str) -> Self {
        let bytes = input.as_bytes();
        let mut latest = std::collections::HashMap::new();
        let mut next = std::collections::HashMap::new();
        let mut at = bytes.len();
        // Generations avoid repeatedly clearing a map whose retained
        // capacity came from one long line before many short ones.
        let mut line = 0usize;
        while at > 0 {
            at -= 1;
            step(1);
            match bytes[at] {
                b'\n' => line += 1,
                quote @ (b'"' | b'\'') => {
                    let mut start = at;
                    while start > 0 && bytes[start - 1] == b'\\' {
                        start -= 1;
                        step(1);
                    }
                    let level = at - start;
                    if let Some((seen, close)) = latest.insert((quote, level), (line, at))
                        && seen == line
                    {
                        next.insert(at, close);
                    }
                    at = start;
                }
                _ => {}
            }
        }
        Self { input, next }
    }

    /// A prefix within `at..limit`, returning its body, whole spelling and
    /// absolute body offset. A nested reading cannot use an outer closer.
    fn prefix(&self, at: usize, limit: usize) -> Option<(&'a str, &'a str, usize)> {
        let rest = &self.input[at..limit];
        let escapes = rest.len() - rest.trim_start_matches('\\').len();
        step(escapes + 1);
        let open = at + escapes;
        if !matches!(self.input.as_bytes().get(open), Some(b'"' | b'\'')) || open >= limit {
            return None;
        }
        let close = *self.next.get(&open)?;
        if close >= limit {
            return None;
        }
        let inner_at = open + 1;
        Some((
            &self.input[inner_at..close - escapes],
            &self.input[at..close + 1],
            inner_at,
        ))
    }
}

/// Read once more each secret-named flag's value, and hide what follows
/// the flag where the flag readings left no clean value: one that starts with a bracket or a comma, opens a quote
/// that no quote escaped alike closes, or runs on into more than a value.
/// What no reading can tell apart is hidden from the flag up to the next
/// flag, the end of the line or the end of the string the flag is in, so
/// JSON around it still parses.
fn unclean_flag_values(input: &str) -> Option<String> {
    let mut out = String::new();
    let mut last = 0;
    // How the last quote read so far is escaped, read on as the flags are.
    let mut quotes = LastQuote::default();
    for head in FLAG_HEAD.captures_iter(input) {
        let (Some(whole), Some(flag)) = (head.get(0), head.get(1)) else {
            continue;
        };
        // Up to the flag, the quote or space before it included.
        quotes.read_to(input, flag.start());
        if whole.start() < last || strength(&head[1]) == Strength::None {
            continue;
        }
        let at = whole.end();
        let rest = &input[at..];
        // A secret-named flag that takes no value here, `psql --password
        // --token=x`: the next flag is left to the readings of its own.
        if starts_flag(rest.as_bytes()) {
            continue;
        }
        if clean_value(rest) {
            // One the readings before may not have reached, inside a value
            // they read whole: read it here.
            let from = &input[whole.start()..];
            if let Some(flag) = FLAG_AT_START.captures(from)
                && let Some(read) = flag.get(0)
            {
                let redacted = redact_flag(from, &flag);
                if redacted != read.as_str() {
                    out.push_str(&input[last..whole.start()]);
                    out.push_str(&redacted);
                    last = whole.start() + read.end();
                }
            }
            continue;
        }
        let end = at + unclean_len(quotes.escapes, rest);
        if end == at {
            continue;
        }
        out.push_str(&input[last..at]);
        out.push_str(REDACTED);
        last = end;
    }
    (last > 0).then(|| {
        out.push_str(&input[last..]);
        out
    })
}

/// Whether `rest`, after a flag, starts with one clean value: hidden
/// already, a bare word, or a quote closed by the first quote after it,
/// escaped alike; then nothing but closing quotes, brackets and commas
/// before a space or the end.
fn clean_value(rest: &str) -> bool {
    let after = if let Some(after) = rest.strip_prefix(REDACTED) {
        after
    } else {
        let escapes = rest.len() - rest.trim_start_matches('\\').len();
        match rest[escapes..].chars().next() {
            Some(quote @ ('"' | '\'')) => {
                let inner = &rest[escapes + 1..];
                // Looked for no further than the value can run.
                let inner = &inner[..value_reach(inner)];
                let Some(close) = inner.find(quote) else {
                    return false;
                };
                let run = inner[..close].len() - inner[..close].trim_end_matches('\\').len();
                if run != escapes {
                    return false;
                }
                &inner[close + 1..]
            }
            Some(c) if escapes == 0 && !matches!(c, '[' | '{' | ',' | ']' | '}') => {
                let word = rest
                    .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '\\'))
                    .unwrap_or(rest.len());
                &rest[word..]
            }
            _ => return false,
        }
    };
    after
        .chars()
        .take_while(|c| !c.is_whitespace())
        .all(|c| matches!(c, '"' | '\'' | '\\' | ']' | '}' | ',' | ')'))
}

/// How far a flag's value can run in `rest`: to the end of the line or
/// the next flag after a space.
fn value_reach(rest: &str) -> usize {
    let bytes = rest.as_bytes();
    (0..bytes.len())
        .find(|&i| {
            bytes[i] == b'\n' || (matches!(bytes[i], b' ' | b'\t') && starts_flag(&bytes[i + 1..]))
        })
        .unwrap_or(bytes.len())
}

/// Whether `bytes` starts with a flag: `-x` or `--x`.
fn starts_flag(bytes: &[u8]) -> bool {
    match bytes {
        [b'-', b'-', c, ..] | [b'-', c, ..] => c.is_ascii_alphanumeric(),
        _ => false,
    }
}

/// The last quote read in a text, by how many backslashes escape it.
#[derive(Default)]
struct LastQuote {
    escapes: Option<usize>,
    read: usize,
    run: usize,
}

impl LastQuote {
    /// Read `text` on up to `to`, once over.
    fn read_to(&mut self, text: &str, to: usize) {
        for &b in &text.as_bytes()[self.read.min(to)..to] {
            match b {
                b'\\' => {
                    self.run += 1;
                    continue;
                }
                b'"' | b'\'' => self.escapes = Some(self.run),
                _ => {}
            }
            self.run = 0;
        }
        self.read = self.read.max(to);
    }
}

/// How much of `rest` an unclean flag value takes: up to the next flag
/// after a space, the end of the line, or the quote that ends the string
/// the flag is in, escaped as the nearest quote before the flag
/// (`enclosing`) is or less, and not its backslashes; to the end if there
/// is none. Never past the start of an assignment, or just past a `=`,
/// `:`, `:=` or `=>`, which would leave the name it assigns hidden and its
/// value bare.
fn unclean_len(enclosing: Option<usize>, rest: &str) -> usize {
    let bytes = rest.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        // A word that starts an assignment, `api_key= x`, `token => x`, is
        // left to the reading of assignments, which hides its value.
        let starts_word = i > 0 && matches!(bytes[i - 1], b' ' | b'\t' | b',' | b'[' | b'{');
        if starts_word && assignment_at(rest, i) {
            return i;
        }
        match bytes[i] {
            // Stopped just past a separator, the span ends before the name
            // it assigns instead, wherever that name starts: after a quote,
            // `'x'token:= --x`, or what a reading hid, `[REDACTED]token:=`.
            b'\n' => return before_assigned_name(rest, i),
            b' ' | b'\t' if starts_flag(&bytes[i + 1..]) => return before_assigned_name(rest, i),
            b'"' | b'\'' => {
                let run = rest[..i].len() - rest[..i].trim_end_matches('\\').len();
                let at = i - run;
                let closes = enclosing.is_some_and(|level| run <= level);
                let assigns = separator_before(&rest[..at]).is_some();
                if closes && !assigns {
                    return at;
                }
            }
            _ => {}
        }
        i += 1;
    }
    bytes.len()
}

/// Whether the word of `text` at `at` starts an assignment, as
/// [`word_starts_assignment`] reads one.
fn assignment_at(text: &str, at: usize) -> bool {
    assigned_name_at(text, at).is_some()
}

/// The name assigned at `at` in `text`: letters, digits, `_`, `-` and
/// `.`, then `=` or `:`, at once or after blanks. Only the name and the
/// blanks after it are read, so reading from each word start of a text
/// stays linear: no two names overlap.
fn assigned_name_at(text: &str, at: usize) -> Option<&str> {
    let bytes = text.as_bytes();
    let name = name_len(&bytes[at..]);
    if name == 0 {
        return None;
    }
    let next = bytes[at + name..].iter().find(|b| {
        step(1);
        !is_blank(b)
    });
    matches!(next, Some(b'=' | b':')).then(|| &text[at..at + name])
}

/// How many bytes `bytes` starts with that a name holds: letters, digits,
/// `_`, `-` and `.`.
fn name_len(bytes: &[u8]) -> usize {
    bytes
        .iter()
        .take_while(|b| {
            step(1);
            b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')
        })
        .count()
}

/// Whether the word `text` starts with, past blanks, assigns a secret's
/// name, `api_key="x"`.
fn assigns_secret_next(text: &str) -> bool {
    let next = text.len() - text.trim_start_matches([' ', '\t']).len();
    assigned_name_at(text, next).is_some_and(|name| strength(name) != Strength::None)
}

/// Where the separator of an assignment that `text` ends in starts, past
/// blanks: `=`, `:`, `:=` or `=>`.
fn separator_before(text: &str) -> Option<usize> {
    let text = text.trim_end_matches([' ', '\t']);
    let separator = [":=", "=>", "=", ":"]
        .iter()
        .find(|separator| text.ends_with(*separator))?;
    Some(text.len() - separator.len())
}

/// `stop`, or, when `rest` ends there in an assignment's separator, where
/// the name it assigns starts (as [`assigned`] finds the name).
fn before_assigned_name(rest: &str, stop: usize) -> usize {
    let name = separator_before(&rest[..stop]).and_then(|separator| name_before(rest, separator));
    match name {
        Some((name_start, _)) => name_start,
        None => stop,
    }
}

/// Whether a quoted value reads as more than one: it assigns a name,
/// holds a flag or a quote, so the quote closing it may open a value
/// inside it.
fn holds_more(inner: &str) -> bool {
    inner.contains(['=', ':', '"', '\'']) || FLAG_START.is_match(inner)
}

/// Where a flag starts, as [`FLAG`] reads one.
static FLAG_START: LazyLock<Regex> = LazyLock::new(|| regex(r#"(?:^|[\s"'\[,])--?[A-Za-z0-9]"#));

/// `raw` as a quoted value, plain or escaped alike at both ends (`"x"`,
/// `\"x\"`, `'x'`): its opening quote, what it holds, and its closing quote.
fn quoted(raw: &str) -> Option<(&str, &str, &str)> {
    let escapes = raw.len() - raw.trim_start_matches('\\').len();
    let quote = raw[escapes..]
        .chars()
        .next()
        .filter(|c| matches!(c, '"' | '\''))?;
    let open = escapes + 1;
    // Closed as it opened: as many backslashes, then the same quote.
    let ends = raw.len().checked_sub(open).filter(|&at| at >= open)?;
    let closing = &raw[ends..];
    (closing.ends_with(quote) && closing.trim_start_matches('\\').len() == 1)
        .then(|| (&raw[..open], &raw[open..ends], closing))
}

/// "bearer authentication" is prose: a bearer token has a digit or is long,
/// and Basic credentials are base64 of `user:password`.
fn redact_scheme(captures: &Captures<'_>) -> String {
    let value = &captures[3];
    let tokenish = if captures[1].eq_ignore_ascii_case("basic") {
        is_basic_credential(value)
    } else {
        value.bytes().any(|byte| byte.is_ascii_digit()) || value.len() >= 20
    };
    if !tokenish || is_not_a_secret(value) {
        return captures[0].to_string();
    }
    format!("{}{}{REDACTED}", &captures[1], &captures[2])
}

/// A URL's user that is a token rather than a name: long, with letters and
/// digits.
fn redact_userinfo(captures: &Captures<'_>) -> String {
    let user = &captures[2];
    let tokenish = user.len() >= 12
        && user.bytes().any(|b| b.is_ascii_digit())
        && user.bytes().any(|b| b.is_ascii_alphabetic());
    if !tokenish || is_not_a_secret(user) {
        return captures[0].to_string();
    }
    format!("{}{REDACTED}{}", &captures[1], &captures[3])
}

/// How many readings [`text`] takes at most: a reading can leave what
/// another rule reads as a secret only once a first rule has redacted
/// around it, as a header after an assignment's marker. Most text settles
/// in one or two; text still changing at the last, such as a header before
/// a long run of backslashed chunks that a reading takes one at a time, is
/// hidden whole.
const TEXT_PASSES: usize = 4;

/// Replaces secrets in text, so redacting the result again changes
/// nothing. Linear in the length of `input`; callers with text of unknown
/// length bound it first (see [`excerpt`]).
///
/// It is read by every rule until a reading changes nothing ([`settled`]),
/// and then for keys of a known format that start where a token of a
/// longer one could: after `/` or `+`, a percent-encoded byte, or at the
/// letter of an escape, as a key does in a URL's path, a query, or a
/// Windows path (`C:\Users\me\npm_…`). What that hides is hidden after
/// every other rule has read the text, so no rule reads less for it: a key
/// that runs into a secret's name (`…/npm_…token=value`) does not take the
/// name from the rule that hides the value. Whatever it hides, the text is
/// read again by every rule; text still changing after [`TEXT_PASSES`]
/// rounds is hidden whole.
pub fn text(input: &str) -> Cow<'_, str> {
    let mut output = settled(input);
    for _ in 0..=TEXT_PASSES {
        let Some(wide) = shapes(&output, true) else {
            return output;
        };
        output = Cow::Owned(settled(&wide).into_owned());
    }
    Cow::Owned(REDACTED.to_owned())
}

/// `input` read by every text rule until a reading changes nothing; text
/// still changing after [`TEXT_PASSES`] readings is hidden whole, since
/// what a further reading would hide cannot be told.
fn settled(input: &str) -> Cow<'_, str> {
    let mut output = match text_once(input) {
        Cow::Owned(once) if once != input => once,
        _ => return Cow::Borrowed(input),
    };
    for _ in 1..text_passes() {
        let again = text_once(&output).into_owned();
        if again == output {
            return Cow::Owned(output);
        }
        output = again;
    }
    if text_once(&output) == output.as_str() {
        Cow::Owned(output)
    } else {
        Cow::Owned(REDACTED.to_owned())
    }
}

#[cfg(test)]
std::thread_local! {
    /// How many readings [`text`] takes at most on this thread, for tests
    /// that try a lower bound.
    static PASSES: std::cell::Cell<usize> = const { std::cell::Cell::new(TEXT_PASSES) };
}

#[cfg(test)]
fn text_passes() -> usize {
    PASSES.with(std::cell::Cell::get)
}

#[cfg(not(test))]
const fn text_passes() -> usize {
    TEXT_PASSES
}

/// How surely `name` names a secret in every reading [`text`] makes of it,
/// and as written too when `written`, the surest taken: a later reading
/// can hide what made an earlier one name a secret.
fn read_strength(name: &str, written: bool) -> Strength {
    // A credential-shaped header may absorb the part of a field name that
    // identified its value as secret. Keep that reading before replacing it.
    let mut surest = if written || HEADER.is_match(name) {
        name_strength(name)
    } else {
        Strength::None
    };
    let mut reading = name.to_owned();
    for _ in 0..=text_passes() {
        let next = text_once(&reading).into_owned();
        if next == reading {
            break;
        }
        surest = surer(surest, name_strength(&next));
        reading = next;
    }
    surest
}

/// How many depths of escaping [`pairs`] reads: the backslashes before a
/// quote that JSON held in strings that many deep writes, 0, 1, 3, 7 and so
/// on to 127.
const PAIR_LEVELS: u32 = 8;

/// Whether `backslashes` before a quote are as many as JSON held in strings
/// writes, `2^depth - 1`, at a depth under [`PAIR_LEVELS`]. A quote at any
/// other count opens no value [`pairs`] reads.
fn escaped_as_json(backslashes: usize) -> bool {
    (backslashes + 1).is_power_of_two() && backslashes < (1 << PAIR_LEVELS)
}

/// The length of a JSON string's value whose opening `quote` follows
/// `level` backslashes, up to its closing quote: the first such quote after
/// `level` and then any number of escaped backslashes, `2 × (level + 1)`
/// each, so a value that ends in a backslash, `C:\\`, closes where it does;
/// or `None` if the line ends first.
fn pair_value_len(rest: &str, level: usize, quote: u8) -> Option<usize> {
    let escaped = 2 * (level + 1);
    let mut backslashes = 0;
    for (i, b) in rest.bytes().enumerate() {
        step(1);
        match b {
            b'\n' => return None,
            b'\\' => backslashes += 1,
            b if b == quote
                && backslashes >= level
                && (backslashes - level).is_multiple_of(escaped) =>
            {
                return Some(i - level);
            }
            _ => backslashes = 0,
        }
    }
    None
}

/// The length of a pair's value of more than a string, an object or an
/// array, from its opening bracket: to the bracket that closes it, counted
/// outside quoted strings, or to the end of the line if none does.
fn pair_nested_len(rest: &str) -> usize {
    let mut depth = 0usize;
    // The quote a string inside opened with and the backslashes before it:
    // it closes as [`pair_value_len`] closes a value, so an escaped quote
    // inside it, `"x\"}"`, does not.
    let mut quoted: Option<(u8, usize)> = None;
    let mut backslashes = 0;
    for (i, b) in rest.bytes().enumerate() {
        step(1);
        match b {
            b'\n' => return i,
            b'\\' => {
                backslashes += 1;
                continue;
            }
            b'"' | b'\'' => match quoted {
                Some((quote, level))
                    if b == quote
                        && backslashes >= level
                        && (backslashes - level).is_multiple_of(2 * (level + 1)) =>
                {
                    quoted = None;
                }
                Some(_) => {}
                None => quoted = Some((b, backslashes)),
            },
            b'{' | b'[' if quoted.is_none() => depth += 1,
            b'}' | b']' if quoted.is_none() => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return i + 1;
                }
            }
            _ => {}
        }
        backslashes = 0;
    }
    rest.len()
}

/// A pair's name as text writes it, its `\u` escapes read, however
/// deeply their backslash is escaped: `X\u002dApi-Key` is `X-Api-Key`.
fn pair_name(written: &str) -> Cow<'_, str> {
    if !written.contains('\\') {
        return Cow::Borrowed(written);
    }
    let mut name = String::new();
    let mut rest = written;
    while let Some(at) = rest.find('\\') {
        name.push_str(&rest[..at]);
        let escape = rest[at..].trim_start_matches('\\');
        let run = rest.len() - at - escape.len();
        step(run);
        let code = escape
            .strip_prefix('u')
            .and_then(|hex| hex.get(..4))
            .and_then(|hex| u32::from_str_radix(hex, 16).ok())
            .and_then(char::from_u32);
        match code {
            Some(c) => {
                name.push(c);
                rest = &escape[5..];
            }
            // Not an escape that reads, as `\\ud800` alone: the run of
            // backslashes is kept as written, and read past once.
            None => {
                let past = at + run;
                name.push_str(&rest[at..past]);
                rest = &rest[past..];
            }
        }
    }
    name.push_str(rest);
    Cow::Owned(name)
}

/// Hide the secret of each name and value pair written as JSON text,
/// `{"name": "X-Api-Key", "value": "…"}` with its quotes escaped as JSON
/// held in strings escapes them (see [`escaped_as_json`]), name or value
/// first, judged as the JSON rule judges such a pair (see
/// [`hide_pair_secret`]); or written as Python writes a dict, in single quotes;
/// or as an array, `["X-Api-Key", "…"]`. The JSON rule reads only JSON
/// that parses; this reads one that is cut, follows other text or sits in
/// a string literal. A value given after its name whose closing quote is
/// not found before the line ends is cut, and judged and hidden to the end
/// of the line; one that is an object or an array is hidden to the bracket
/// that closes it, when its name is a header's or a secret's. Linear: a
/// value is scanned once, and only a later value's opening quote at the
/// same depth closes an earlier one, so a scan that finds no closing quote
/// leaves none at its depth to scan on that line; each character is read
/// at most once for each depth and once more.
fn pairs(input: &str) -> Option<String> {
    let line_end = |from: usize| input[from..].find('\n').map_or(input.len(), |i| from + i);
    let holds = |name: &str, value: &str, explicit: bool| {
        let value = value.replace('\\', "");
        pair_holds_secret(&pair_name(name), &Value::String(value), explicit)
    };
    let mut hidden: Vec<(usize, usize)> = Vec::new();
    // Name first: as an object, then as an array.
    for (rule, explicit) in [(&*PAIR_NAME_FIRST, true), (&*PAIR_LISTED, false)] {
        let mut at = 0;
        while let Some(c) = rule.captures_at(input, at) {
            let from = c.get(0).map_or(at, |m| m.end());
            at = from;
            if c.get(4).is_some() {
                // An object or an array for a value, from its bracket,
                // scanned only under a name it is hidden for, and then
                // passed over; under another, what it holds is read on.
                if pair_holds_more(&pair_name(&c[1])) {
                    let to = from - 1 + pair_nested_len(&input[from - 1..]);
                    hidden.push((from - 1, to));
                    at = to.max(from);
                }
                continue;
            }
            let level = c.get(2).map_or(0, |m| m.len());
            let quote = c.get(3).map_or(b'"', |m| m.as_str().as_bytes()[0]);
            if !escaped_as_json(level) {
                continue;
            }
            let len = pair_value_len(&input[from..], level, quote);
            let to = len.map_or_else(|| line_end(from), |len| from + len);
            // An array is a pair only when its value ends it, or is cut,
            // within the value or after it, where the text or the line
            // ends: `["X-Api-Key", "…"]`, not a list of three. One that
            // ends with the line just after its value is not a pair when
            // the value reads as a header's name: words joined by `-` or
            // `_`, each a capital and then lower-case letters, or a name in
            // [`HEADERS`]. `["X-Api-Key", "X-Request-Id"` is a list of names
            // cut short; `["X-Api-Key", "correct-horse-battery-staple"` is
            // a pair.
            let after = input[to..]
                .trim_start_matches(['\\', '"', '\''])
                .trim_start_matches([' ', '\t', '\r']);
            let value = input[from..to].trim_end_matches(['}', ']', ' ', '\t', '\r']);
            let closed = after.starts_with(']');
            let named = || {
                let value = value.trim_matches('\\');
                is_header_name(value)
                    || (value.contains(['-', '_']) && value.split(['-', '_']).all(capitalised))
            };
            let pair = explicit || len.is_none() || closed || (at_line_end(after) && !named());
            if pair && holds(&c[1], value, explicit) {
                hidden.push((from, to));
            }
            at = to.max(from);
        }
    }
    let mut at = 0;
    while let Some(c) = PAIR_VALUE_OPEN.captures_at(input, at) {
        let from = c.get(0).map_or(at, |m| m.end());
        let level = c.get(1).map_or(0, |m| m.len());
        let quote = c.get(2).map_or(b'"', |m| m.as_str().as_bytes()[0]);
        at = from;
        if !escaped_as_json(level) {
            continue;
        }
        let Some(len) = pair_value_len(&input[from..], level, quote) else {
            continue;
        };
        let rest = &input[from + len..];
        let name = PAIR_NAME_AFTER
            .captures(rest)
            .or(PAIR_NAME_CUT.captures(rest));
        if let Some(n) = name
            && holds(&n[1], &input[from..from + len], true)
        {
            hidden.push((from, from + len));
        }
        at = from + len;
    }
    if hidden.is_empty() {
        return None;
    }
    hidden.sort_unstable();
    let mut out = String::new();
    let mut copied = 0;
    for (from, to) in hidden {
        if to <= copied {
            continue;
        }
        if from >= copied {
            out.push_str(&input[copied..from]);
            out.push_str(REDACTED);
        }
        copied = to;
    }
    out.push_str(&input[copied..]);
    (out != input).then_some(out)
}

/// Whether `word` is a capital and then lower-case letters, as each word
/// of a header's name is written: `Request`, `X`, not `request` or `Zq9`.
fn capitalised(word: &str) -> bool {
    let bytes = word.as_bytes();
    bytes.first().is_some_and(u8::is_ascii_uppercase)
        && bytes[1..].iter().all(u8::is_ascii_lowercase)
}

/// Whether `after`, what follows a pair's value and its spaces, starts
/// where its line ends. Only its first character is read, and counted as a
/// step (see [`STEPS`]), so a long line is not read again for each value
/// on it.
fn at_line_end(after: &str) -> bool {
    step(1);
    after.bytes().next().unwrap_or(b'\n') == b'\n'
}

/// [`at_line_end`] read to the end of the line, a step for each character
/// it reads: what its control row switches in, so that the test of linear
/// steps sees a long line read again for each value on it. Tests only.
#[cfg(test)]
#[allow(dead_code)]
fn at_line_end_read_to_the_newline(after: &str) -> bool {
    let line = after.find('\n').map_or(after, |end| &after[..end]);
    step(line.len() + 1);
    line.is_empty()
}

/// How many headers inside one another's values [`headers`] reads.
const HEADERS_WITHIN: usize = 8;

/// `text` with each credential header's value hidden. A header whose value
/// holds no credential is read on inside its value, `levels` deep, so a
/// header written there, as in `Cookie: x-api-key: hunter2abc`, is found
/// too.
fn headers(text: &str, levels: usize) -> Cow<'_, str> {
    HEADER.replace_all(text, |c: &Captures<'_>| header_read(c, levels))
}

/// What [`headers`] makes of one header and its value.
fn header_read(c: &Captures<'_>, levels: usize) -> String {
    if is_header_secret(&c[1], &c[3]) {
        format!("{}{}{REDACTED}", &c[1], &c[2])
    } else if levels > 0 {
        format!("{}{}{}", &c[1], &c[2], headers(&c[3], levels - 1))
    } else {
        c[0].to_string()
    }
}

/// One reading of `input` by every text rule (see [`text`]).
fn text_once(input: &str) -> Cow<'_, str> {
    let mut output = match shapes(input, false) {
        Some(shaped) => Cow::Owned(shaped),
        None => Cow::Borrowed(input),
    };
    if let Some(hidden) = hide_ambiguous_lines(&output) {
        output = Cow::Owned(hidden);
    }
    let mut apply = |rule: &Regex, replace: &dyn Fn(&Captures<'_>) -> String| {
        // Most text has nothing, so this avoids building a new string for
        // each rule.
        if rule.is_match(&output) {
            let replaced = rule.replace_all(&output, replace).into_owned();
            output = Cow::Owned(replaced);
        }
    };
    apply(&URL_PASSWORD, &|c| {
        if is_not_a_secret(&c[2]) {
            c[0].to_string()
        } else {
            format!("{}{REDACTED}{}", &c[1], &c[3])
        }
    });
    apply(&URL_USERINFO, &redact_userinfo);
    apply(&WEBHOOK, &|c| {
        let host = c.get(1).or_else(|| c.get(2)).map_or("", |m| m.as_str());
        format!("{host}{REDACTED}")
    });
    // The whole value, even when part of it was redacted already: the rest
    // of a cookie is as secret as its first part.
    apply(&QUOTED_HEADER_PARAMETER, &|c| {
        // A JSON field supplies both delimiters and their escape depth. Keep
        // its closing delimiter and the fields after it for the other rules.
        let separator = &c[2];
        let rest = &c[0][c[1].len() + separator.len()..];
        let suffix = separator
            .split_once(':')
            .and_then(|(close, open)| {
                let open = open.trim_start();
                (open.ends_with('"') && close.trim_end() == open)
                    .then_some(open.len())
                    .and_then(|len| pair_value_len(rest, len - 1, b'"'))
                    .map(|end| &rest[end..])
            })
            .unwrap_or_default();
        format!("{}{separator}{REDACTED}{suffix}", &c[1])
    });
    apply(&HEADER, &|c| header_read(c, HEADERS_WITHIN));
    apply(&SCHEME, &redact_scheme);
    if FLAG.is_match(&output) {
        let replaced = FLAG
            .replace_all(&output, |c: &Captures<'_>| redact_flag(&output, c))
            .into_owned();
        output = Cow::Owned(replaced);
    }
    if let Some(hidden) = unclean_flag_values(&output) {
        output = Cow::Owned(hidden);
    }
    if let Some(replaced) = pairs(&output) {
        output = Cow::Owned(replaced);
    }
    if let Some(replaced) = assigned(&output) {
        output = Cow::Owned(replaced);
    }
    output
}

/// `input` cut to `chars` characters, ending `…` if it was longer.
fn cut(input: &str, chars: usize) -> Cow<'_, str> {
    match input.char_indices().nth(chars) {
        Some((at, _)) => Cow::Owned(format!("{}…", &input[..at])),
        None => Cow::Borrowed(input),
    }
}

/// How much of a text to redact so that `chars` of it survive: enough to
/// spare that the cut stays out of view unless redaction shrinks the window
/// a great deal, when the line at the cut is dropped (see
/// [`cut_came_into_view`]).
fn margin(chars: usize) -> usize {
    chars.saturating_mul(2).saturating_add(16 * 1024)
}

/// Whether `c` can be part of a key, so a cut there may split one: token
/// characters, and the `.`, `/`, `+` and `=` of dotted and base64 keys.
fn may_be_in_key(c: char) -> bool {
    is_token_char(c) || matches!(c, '.' | '/' | '+' | '=')
}

/// The start of `input` up to character `chars`, less the token that cut
/// splits, however long.
fn window_start_at(input: &str, chars: usize) -> &str {
    let Some((at, next)) = input.char_indices().nth(chars) else {
        return input;
    };
    let head = &input[..at];
    if !may_be_in_key(next) {
        return head;
    }
    let keep = head
        .char_indices()
        .rev()
        .find(|(_, c)| !may_be_in_key(*c))
        .map_or(0, |(i, c)| i + c.len_utf8());
    &head[..keep]
}

/// The end of `input` from its last `chars` characters, less the token that
/// cut splits, however long.
fn window_end_at(input: &str, chars: usize) -> &str {
    let count = input.chars().count();
    if count <= chars {
        return input;
    }
    let Some((at, _)) = input.char_indices().nth(count - chars) else {
        return input;
    };
    let before = input[..at].chars().next_back();
    let tail = &input[at..];
    if !before.is_some_and(may_be_in_key) {
        return tail;
    }
    let skip = tail
        .char_indices()
        .find(|(_, c)| !may_be_in_key(*c))
        .map_or(tail.len(), |(i, _)| i);
    &tail[skip..]
}

/// The start of `input` to the redaction margin for `chars`, less a token
/// the margin cuts in half.
fn window_start(input: &str, chars: usize) -> &str {
    window_start_at(input, margin(chars))
}

/// The end of `input` to the redaction margin for `chars`, less a token
/// the margin cuts in half.
fn window_end(input: &str, chars: usize) -> &str {
    window_end_at(input, margin(chars))
}

/// How far before a window's cut, in characters, a secret whose rule needs
/// what lies across the cut may start: as long as a realistic secret, or a
/// header line at a common cap.
const REACH: usize = 8 * 1024;

/// Whether redacting a window of `window` characters into `redacted`
/// brought its cut into view: the window was longer than `chars` and the
/// reach of a secret, and redaction shrank it to within them. A window
/// that was short already, as one whose cut dropped a long token, did not.
fn cut_came_into_view(window: &str, redacted: &str, chars: usize) -> bool {
    let room = chars.saturating_add(REACH);
    window.chars().count() > room && redacted.chars().count() <= room
}

/// `redacted`, a window that cut its input at its end, less its last line
/// if redaction brought the cut into view: a secret whose rule needs what
/// the cut took (the `@` after a URL's password, the quote that ends a JSON
/// value) is kept whole there.
fn less_cut_line_at_end<'a>(window: &str, redacted: &'a str, chars: usize) -> &'a str {
    if !cut_came_into_view(window, redacted, chars) {
        return redacted;
    }
    redacted.rfind('\n').map_or("", |i| &redacted[..=i])
}

/// `redacted`, a window that cut its input at its start, less its first
/// line if redaction brought the cut into view (see
/// [`less_cut_line_at_end`]): a token whose `Authorization: Bearer ` the
/// cut took, say.
fn less_cut_line_at_start<'a>(window: &str, redacted: &'a str, chars: usize) -> &'a str {
    if !cut_came_into_view(window, redacted, chars) {
        return redacted;
    }
    redacted.find('\n').map_or("", |i| &redacted[i + 1..])
}

/// `shown`, ending `…` if anything of `input` was left out, as a window's
/// cut or a dropped token, so a cut never reads as the whole.
fn marked_end(shown: Cow<'_, str>, left_out: bool) -> String {
    let mut shown = shown.into_owned();
    if left_out && !shown.ends_with('…') {
        shown.push('…');
    }
    shown
}

/// The start of `input`, at most `chars` characters, redacted. Only a
/// window with room to spare is redacted, so a huge input costs little,
/// less any token the window cuts in half, and less the line at the cut
/// when redaction shrank the window enough to show it; then the result is
/// cut, and ends `…` when anything was left out. JSON is redacted as JSON
/// (see [`value`]), so its escapes hide no secret, and then as text.
pub fn excerpt(input: &str, chars: usize) -> String {
    let window = window_start(input, chars);
    let left_out = window.len() < input.len();
    let trimmed = window.trim_start();
    let json = match serde_json::from_str::<Value>(trimmed) {
        Ok(mut doc) if trimmed.starts_with(['{', '[']) => {
            let before = doc.clone();
            value(&mut doc);
            // A document that gives a key twice is hidden whole, as JSON
            // in a string is (see [`gives_a_key_twice`]): the parse kept
            // only the last value, so what the rest says of it, as a pair
            // whose `key` was given twice, `DB_PASSWORD` and then `note`,
            // cannot be told from what was read.
            if gives_a_key_twice(trimmed) {
                Some(REDACTED.to_owned())
            } else {
                (doc != before).then(|| doc.to_string())
            }
        }
        _ => None,
    };
    let redacted = text(json.as_deref().unwrap_or(window));
    let shown = if left_out {
        less_cut_line_at_end(window, &redacted, chars)
    } else {
        &redacted
    };
    marked_end(cut(shown, chars), left_out)
}

/// The start of `input`, at most `chars` characters, redacted as text: as
/// [`excerpt`], for a log line or a span's attribute.
pub fn bounded(input: &str, chars: usize) -> String {
    let window = window_start(input, chars);
    let left_out = window.len() < input.len();
    let redacted = text(window);
    let shown = if left_out {
        less_cut_line_at_end(window, &redacted, chars)
    } else {
        &redacted
    };
    marked_end(cut(shown, chars), left_out)
}

/// The end of `input`, at most `chars` characters, redacted: as
/// [`excerpt`], for the tail of a command's stderr, starting `…` when
/// anything was left out.
pub fn tail(input: &str, chars: usize) -> String {
    let window = window_end(input, chars);
    let cut_off = window.len() < input.len();
    let redacted = text(window);
    let shown = if cut_off {
        less_cut_line_at_start(window, &redacted, chars)
    } else {
        &redacted
    };
    let count = shown.chars().count();
    let mut out: String = shown.chars().skip(count.saturating_sub(chars)).collect();
    if (cut_off || count > chars) && !out.starts_with('…') {
        out.insert(0, '…');
    }
    out
}

fn redact_string(string: &mut String, nested: usize) {
    // When text redaction changed the string: whether it read as JSON
    // before (`opened`, read without building a value, as `IgnoredAny`
    // reads it, so a lone surrogate escape or nesting past serde_json's
    // depth limit counts), and the JSON as written (`written`, where
    // serde_json builds a value of it). Read as written, a secret's name in
    // a name and value pair, such as
    // `"key": "DB_PASSWORD"`, reads as one only until text redaction hides
    // the name itself.
    let mut written: Option<Value> = None;
    let mut opened = false;
    let mut original_duplicate_keys = false;
    if string.len() > MAX_TEXT {
        *string = bounded(string, MAX_TEXT);
    } else if let Cow::Owned(redacted) = text(string)
        && redacted != *string
    {
        if nested < MAX_NESTED_JSON && string.trim_start().starts_with(['{', '[']) {
            // Read without building a value (`IgnoredAny`), JSON is
            // accepted that a value is not built from; any value is.
            let parsed = serde_json::from_str::<Value>(string);
            let read_any = serde_json::from_str::<serde::de::IgnoredAny>(string).is_ok();
            opened = read_any;
            // The unreadable-original guard handles syntax that cannot build a Value.
            original_duplicate_keys = parsed.is_ok() && gives_a_key_twice(string);
            written = parsed.ok();
        }
        *string = redacted;
    }
    // Past the depth JSON in a string is opened at, JSON cannot be read:
    // the rules that read its names and pairs, as a header's name and
    // value, never see it, and text redaction alone may leave their
    // secrets. A string there that starts as JSON does once redacted as
    // text, whether it parses or not, is hidden whole. It is read after
    // text redaction, so one that redaction makes start so, `[REDACTED] …`,
    // is hidden now rather than on a second pass.
    if nested >= MAX_NESTED_JSON && string.trim_start().starts_with(['{', '[']) {
        *string = REDACTED.to_owned();
        return;
    }
    let pairs = written
        .as_ref()
        .filter(|_| reads_pairs_as_written())
        .cloned();
    // JSON inside a string, such as a model's raw tool arguments: an escape
    // can hide where a secret starts, and a secret-named field is only clear
    // once parsed.
    if nested < MAX_NESTED_JSON
        && string.trim_start().starts_with(['{', '['])
        && let Ok(mut inner) = serde_json::from_str::<Value>(string)
    {
        // An object that gives a key twice, as written or once text
        // redaction renamed one key into another's name (`https://u:pw@h`
        // into `https://u:[REDACTED]@h`): a parse keeps only the last
        // value, so the others are read by no rule that reads names and
        // pairs, and the string as it stands shows them. Hidden whole.
        let duplicate_keys = gives_a_key_twice(string) || original_duplicate_keys;
        if duplicate_keys {
            *string = REDACTED.to_owned();
            return;
        }
        // JSON that text redaction broke deeper in, in a string it holds:
        // hidden whole for the same reason.
        // One that read as JSON as written only without building a value
        // cannot be compared place by place, and is hidden whole too.
        let unreadable = opened && written.is_none();
        let broke = match &written {
            Some(written) => broke_json_within(written, &inner, nested),
            None => false,
        };
        if unreadable || broke {
            *string = REDACTED.to_owned();
            return;
        }
        let before = inner.clone();
        redact_nested(&mut inner, nested + 1);
        // What the JSON as written hides, it hides as redacted too.
        if let Some(mut pairs) = pairs {
            redact_nested(&mut pairs, nested + 1);
            hide_where_hidden(&pairs, &mut inner);
        }
        if inner != before {
            *string = inner.to_string();
        }
    } else if opened {
        // JSON that text redaction broke: the rules that read its names
        // and pairs cannot read it, and text redaction alone may leave
        // their secrets, so it is hidden whole.
        *string = REDACTED.to_owned();
    }
}

/// Whether `json`, which reads as JSON, gives a key twice in one of its
/// objects, keys read with their escapes undone (`"h"` and `"\u0068"` are
/// one key). A parse keeps only the last value given a key. Anything that
/// stops the check, which reads JSON as the parse did, counts as a key
/// given twice.
pub(crate) fn gives_a_key_twice(json: &str) -> bool {
    use serde::de::{Deserialize, Deserializer, Error as _, MapAccess, SeqAccess, Visitor};
    /// JSON read only to find a key given twice, which fails the read.
    struct Unique;
    impl<'de> Deserialize<'de> for Unique {
        fn deserialize<D: Deserializer<'de>>(json: D) -> Result<Self, D::Error> {
            json.deserialize_any(Unique)
        }
    }
    impl<'de> Visitor<'de> for Unique {
        type Value = Unique;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("JSON")
        }
        fn visit_bool<E>(self, _: bool) -> Result<Unique, E> {
            Ok(Unique)
        }
        fn visit_i64<E>(self, _: i64) -> Result<Unique, E> {
            Ok(Unique)
        }
        fn visit_u64<E>(self, _: u64) -> Result<Unique, E> {
            Ok(Unique)
        }
        fn visit_f64<E>(self, _: f64) -> Result<Unique, E> {
            Ok(Unique)
        }
        fn visit_str<E>(self, _: &str) -> Result<Unique, E> {
            Ok(Unique)
        }
        fn visit_unit<E>(self) -> Result<Unique, E> {
            Ok(Unique)
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<Unique, A::Error> {
            while items.next_element::<Unique>()?.is_some() {}
            Ok(Unique)
        }
        fn visit_map<A: MapAccess<'de>>(self, mut fields: A) -> Result<Unique, A::Error> {
            let mut keys = std::collections::HashSet::new();
            while let Some(key) = fields.next_key::<String>()? {
                if !keys.insert(key) {
                    return Err(A::Error::custom("a key given twice"));
                }
                fields.next_value::<Unique>()?;
            }
            Ok(Unique)
        }
    }
    serde_json::from_str::<Unique>(json).is_err()
}

/// Hide each value of `into` that `hidden`, the same JSON redacted from
/// another reading, hid at the same place: by the same keys and the same
/// indices, where the two still have them, and inside JSON held in a string
/// at that place, at any depth.
fn hide_where_hidden(hidden: &Value, into: &mut Value) {
    match (hidden, into) {
        (Value::String(s), into) if s == REDACTED && into.as_str() != Some(REDACTED) => {
            *into = Value::String(REDACTED.into());
        }
        (Value::String(h), Value::String(i))
            if h != i
                && h.trim_start().starts_with(['{', '['])
                && i.trim_start().starts_with(['{', '[']) =>
        {
            if let (Ok(h), Ok(mut parsed)) = (
                serde_json::from_str::<Value>(h),
                serde_json::from_str::<Value>(i),
            ) {
                let before = parsed.clone();
                hide_where_hidden(&h, &mut parsed);
                if parsed != before {
                    *i = if i.contains('\n') {
                        serde_json::to_string_pretty(&parsed).unwrap_or_default()
                    } else {
                        parsed.to_string()
                    };
                }
            }
        }
        (Value::Array(hidden), Value::Array(into)) if hidden.len() == into.len() => {
            for (h, i) in hidden.iter().zip(into.iter_mut()) {
                hide_where_hidden(h, i);
            }
        }
        (Value::Object(hidden), Value::Object(into)) => {
            for (key, h) in hidden {
                if let Some(i) = into.get_mut(key) {
                    hide_where_hidden(h, i);
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
std::thread_local! {
    /// Whether this thread reads JSON in a string as written as well as
    /// redacted; tests switch it off to compare with redaction before it.
    static PAIRS_AS_WRITTEN: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

/// Whether JSON in a string is also read as written (see
/// `PAIRS_AS_WRITTEN`); always outside tests.
#[cfg(test)]
fn reads_pairs_as_written() -> bool {
    PAIRS_AS_WRITTEN.with(std::cell::Cell::get)
}

#[cfg(not(test))]
const fn reads_pairs_as_written() -> bool {
    true
}

/// Whether `text` reads as JSON, built into no value (`IgnoredAny`): a
/// lone surrogate escape or nesting past serde_json's depth limit read too.
pub(crate) fn reads_as_json(text: &str) -> bool {
    serde_json::from_str::<serde::de::IgnoredAny>(text).is_ok()
}

/// Whether text redaction, which made `texted` of the JSON `written`, broke
/// JSON held in a string inside it, so the rules that read names and pairs
/// there no longer can: some string that reads as JSON as written, at a
/// depth [`redact_string`] opens, is not one at the same place after (see
/// [`kept_json`]). `nested` is the depth `written` is read at.
fn broke_json_within(written: &Value, texted: &Value, nested: usize) -> bool {
    !kept_json(written, texted, nested + 1)
}

/// Whether every string in `written`, read at depth `nested`, that reads as
/// JSON is still a string that reads as JSON at the same place in `texted`,
/// the same keys and indices, and so in turn for what it holds. Where it
/// cannot be told, a key gone, a list grown or shrunk, or a value of
/// another type, a place holding JSON counts as broken; one hidden whole
/// counts as kept, as it shows nothing. JSON that reads as
/// JSON only after text redaction counts for nothing, so it cannot make up
/// for JSON broken beside it.
fn kept_json(written: &Value, texted: &Value, nested: usize) -> bool {
    match (written, texted) {
        (Value::String(string), _) => match opened_json(string, nested) {
            None => true,
            Some(written) => texted.as_str().is_some_and(|texted| {
                texted == REDACTED
                    || opened_json(texted, nested)
                        .is_some_and(|texted| kept_json(&written, &texted, nested + 1))
            }),
        },
        // Hidden whole, it shows nothing to read.
        (_, Value::String(texted)) if texted == REDACTED => true,
        (Value::Array(written), Value::Array(texted)) if written.len() == texted.len() => written
            .iter()
            .zip(texted)
            .all(|(written, texted)| kept_json(written, texted, nested)),
        (Value::Object(written), Value::Object(texted)) => written.iter().all(|(key, field)| {
            texted.get(key).map_or_else(
                || !holds_json(field, nested),
                |texted| kept_json(field, texted, nested),
            )
        }),
        (written, _) => !holds_json(written, nested),
    }
}

/// Whether `value`, read at depth `nested`, holds a string that reads as
/// JSON that [`redact_string`] opens.
fn holds_json(value: &Value, nested: usize) -> bool {
    match value {
        Value::String(string) => opened_json(string, nested).is_some(),
        Value::Array(items) => items.iter().any(|item| holds_json(item, nested)),
        Value::Object(fields) => fields.values().any(|field| holds_json(field, nested)),
        _ => false,
    }
}

/// `string` parsed, when it reads as JSON that [`redact_string`] opens at
/// depth `nested`.
fn opened_json(string: &str, nested: usize) -> Option<Value> {
    (nested < MAX_NESTED_JSON && string.trim_start().starts_with(['{', '[']))
        .then(|| serde_json::from_str(string).ok())
        .flatten()
}

/// Redact what a value held under a name of this strength holds, keeping
/// its shape: under `password`, every string and number; under `token`,
/// strings that look like credentials.
fn redact_held(strength: Strength, value: &mut Value, nested: usize) {
    // The rules any value has: a name and value pair's secret.
    hide_pair_secret(value);
    match value {
        Value::String(string) if is_secret_value(strength, string) => {
            *string = REDACTED.into();
        }
        Value::String(string) => {
            redact_held_string(strength, string, nested);
            // As a second pass reads what it became: rewritten JSON can read
            // as a credential whole where the string it came from did not,
            // as can a string text redaction rewrote.
            if is_secret_value(strength, string) {
                *string = REDACTED.into();
            }
        }
        Value::Number(_) if strength == Strength::Strong => *value = Value::String(REDACTED.into()),
        Value::Array(items) => {
            redact_flag_values(items);
            items
                .iter_mut()
                .for_each(|item| redact_held(strength, item, nested));
        }
        Value::Object(fields) => {
            // Its keys are redacted as any key is, and one that looks like a
            // credential too: under a secret's name, a key can be the
            // secret, as in `{"token": {"<key>": 1}}`.
            let renamed = rename_keys(fields, held_key);
            // A field inside is held at least as surely as its own name says.
            for (key, field) in fields.iter_mut() {
                // A header's value, such as `"Authorization": "Bearer …"`.
                let name = renamed
                    .get(key)
                    .map_or_else(|| base_name(key), |r| base_name(&r.original));
                if let Some(header) = header_named(name)
                    && field.as_str().is_some_and(|v| is_header_secret(header, v))
                {
                    *field = Value::String(REDACTED.into());
                    continue;
                }
                let own = judged(key, &renamed, true);
                let held = if own == Strength::Strong {
                    own
                } else {
                    strength
                };
                redact_held(held, field, nested);
                hide_header_secret(name, field);
            }
        }
        Value::Number(_) | Value::Null | Value::Bool(_) => {}
    }
    settle_pair(value); // held
}

/// A name and value pair read again once what it holds is redacted, as a
/// second pass would read it: a value rewritten below, JSON held in a
/// string say, can read as the pair's secret where it did not before.
fn settle_pair(value: &mut Value) {
    if reads_pairs_as_written() {
        hide_pair_secret(value);
    }
}

/// Hide `field`, under `name`, if it is a header's secret as redacted: what
/// redaction made of it, rewritten JSON say, can read as one where it did
/// not before, and a second pass would hide it.
fn hide_header_secret(name: &str, field: &mut Value) {
    if !as_main()
        && let Some(header) = header_named(name)
        && field.as_str().is_some_and(|v| is_header_secret(header, v))
    {
        *field = Value::String(REDACTED.into());
    }
}

/// A string held under a name of this strength, which does not read as its
/// secret whole: redacted as any string is, and JSON in it, under a hint,
/// opened and redacted as held (see [`open_held_json`]). What it becomes
/// is read again as its secret by [`redact_held`].
fn redact_held_string(strength: Strength, string: &mut String, nested: usize) {
    if is_secret_value(strength, string) {
        *string = REDACTED.into();
        return;
    }
    if strength == Strength::Weak {
        open_held_json(string, nested);
    }
    redact_string(string, nested);
}

/// JSON held in a string under a hint, such as `{"key": "{\"note\": …}"}`:
/// redacted as text, then opened and redacted as any JSON in a string is
/// and then as held, so a value that looks like a credential inside is
/// hidden as it would be in a real object under that name. It is written
/// back only when the opened JSON hid something, pretty if it came so, so a
/// string with nothing more to hide is left to be redacted as any string
/// is; one that text redaction grows past [`MAX_TEXT`] is hidden whole.
fn open_held_json(string: &mut String, nested: usize) {
    if as_main()
        || nested >= MAX_NESTED_JSON
        || string.len() > MAX_TEXT
        || !string.trim_start().starts_with(['{', '['])
    {
        return;
    }
    // Redacted as text first, as it is unopened: what that finds in the
    // string as written, an escaped `\/` before a token say, stays hidden
    // once the JSON is written back without the escape. Text that no
    // longer reads as JSON is left to [`redact_string`], which hides JSON
    // that text redaction broke whole.
    let texted = text(string);
    // JSON as written, when text redaction changed it (see
    // [`redact_string`]): what it held that text redaction broke, and a
    // pair's name before text redaction hides it.
    let written = (texted != *string)
        .then(|| serde_json::from_str::<Value>(string).ok())
        .flatten();
    let Ok(mut inner) = serde_json::from_str::<Value>(&texted) else {
        return;
    };
    // Check the bytes the parse read before rewriting its value: parsing
    // keeps only the last duplicate field, which can erase the name that
    // classified another field as private. Text redaction can also make
    // previously different names equal.
    // Equivalent escaped names can also become different raw-text names:
    // retain the original JSON's duplicate decision when text changed it.
    // The unreadable-original guard below handles syntax that cannot build a Value.
    let originally_duplicated = written.is_some() && gives_a_key_twice(string);
    let held_duplicate_keys = gives_a_key_twice(&texted) || originally_duplicated;
    if held_duplicate_keys {
        *string = REDACTED.to_owned();
        return;
    }
    // JSON in a string it holds that text redaction broke: hidden whole,
    // as [`redact_string`] hides it.
    if let Some(as_written) = &written
        && broke_json_within(as_written, &inner, nested)
    {
        *string = REDACTED.to_owned();
        return;
    }
    // Read as JSON as written only without building a value, a lone
    // surrogate say: it cannot be compared place by place, so it is hidden
    // whole.
    if texted != *string && written.is_none() && reads_as_json(string) {
        *string = REDACTED.to_owned();
        return;
    }
    let written = reads_pairs_as_written().then_some(written).flatten();
    // Grown past the bound, a second pass would cut it: hidden whole now.
    if texted.len() > MAX_TEXT {
        *string = REDACTED.to_owned();
        return;
    }
    let before = inner.clone();
    // As any JSON in a string is, which reads names and pairs as they are
    // written, and then as held, so it is never read less closely than it
    // would be unopened.
    redact_nested(&mut inner, nested + 1);
    redact_held(Strength::Weak, &mut inner, nested + 1);
    if let Some(mut written) = written {
        redact_nested(&mut written, nested + 1);
        redact_held(Strength::Weak, &mut written, nested + 1);
        hide_where_hidden(&written, &mut inner);
    }
    if inner == before {
        return;
    }
    // Written as it came, pretty or compact. What would read as a
    // credential whole, as compact JSON can, [`redact_held`] hides now, and
    // [`redact_string`] cuts what grew past the bound as it cuts any string.
    *string = if string.contains('\n') {
        serde_json::to_string_pretty(&inner).unwrap_or_default()
    } else {
        inner.to_string()
    };
}

#[cfg(test)]
std::thread_local! {
    /// Whether this thread redacts as atomic did before held JSON was
    /// opened and dotted header names read, for tests that compare the two.
    static AS_MAIN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether this thread redacts as before (see `AS_MAIN`); never outside
/// tests.
#[cfg(test)]
fn as_main() -> bool {
    AS_MAIN.with(std::cell::Cell::get)
}

#[cfg(not(test))]
const fn as_main() -> bool {
    false
}

/// The header `name` names, if any: the name itself, or its last dotted
/// segment, as in `http.request.header.authorization`.
fn header_named(name: &str) -> Option<&str> {
    let last = if as_main() {
        name
    } else {
        name.rsplit('.').next().unwrap_or(name)
    };
    [name, last].into_iter().find(|n| is_header_name(n))
}

/// A key [`rename_keys`] renamed: what it was, and its new name before any
/// number.
struct Renamed {
    original: String,
    name: String,
}

/// Rename each key of `fields` that `redact` changes, in the keys' own order
/// so the same object comes out the same however it was built. Two that
/// come out alike, as two that start private key blocks do, each keep
/// their entry, the later ones numbered: each name keeps its next number,
/// so numbering stays linear. Returns each renamed key, by its new key.
fn rename_keys(
    fields: &mut serde_json::Map<String, Value>,
    redact: impl Fn(&str) -> Option<String>,
) -> std::collections::HashMap<String, Renamed> {
    let mut renamed: Vec<(String, String)> = fields
        .keys()
        .filter_map(|key| redact(key).map(|new_key| (key.clone(), new_key)))
        .collect();
    renamed.sort();
    let mut done = std::collections::HashMap::new();
    let mut next: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for (old_key, new_key) in renamed {
        if let Some(field) = fields.remove(&old_key) {
            let mut key = new_key.clone();
            if fields.contains_key(&key) {
                let n = next.entry(new_key.clone()).or_insert(2);
                loop {
                    step(1);
                    key = format!("{new_key} ({n})");
                    *n += 1;
                    if !fields.contains_key(&key) {
                        break;
                    }
                }
            }
            done.insert(
                key.clone(),
                Renamed {
                    original: old_key,
                    name: new_key,
                },
            );
            fields.insert(key, field);
        }
    }
    done
}

/// `key` without the ` (n)` [`rename_keys`] numbers it with.
fn base_name(key: &str) -> &str {
    key.strip_suffix(')')
        .and_then(|k| k.rsplit_once(" ("))
        .filter(|(_, n)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        .map_or(key, |(base, _)| base)
}

/// How surely the field at `key` holds a secret: what its name says (see
/// [`name_strength`]), number and all, so a second pass reads it as this
/// one does; for a key renamed, the surest of that, of what its new name
/// said before it was numbered, and of every reading text redaction makes
/// of its original key (see [`read_strength`]), so a later reading cannot
/// weaken what an earlier one said; and, under a secret's name (`held`),
/// of the original key as written too, so a secret's name redacted, or
/// hidden whole, is still one there.
fn judged(key: &str, renamed: &std::collections::HashMap<String, Renamed>, held: bool) -> Strength {
    let whole = name_strength(key);
    match renamed.get(key) {
        Some(r) => surer(
            surer(whole, read_strength(&r.original, held)),
            name_strength(&r.name),
        ),
        None => whole,
    }
}

/// How surely a key, which may carry a number, names a secret: read both
/// whole and without what looks like a number, and the surer reading
/// taken, so `token (2)` is never weaker than its whole name or its name
/// alone says. A key that redaction numbered can read surer than its name
/// did, and so hide a count: a value hidden is better than a secret shown.
fn name_strength(key: &str) -> Strength {
    surer(strength(key), strength(base_name(key)))
}

/// The surer of two strengths.
fn surer(a: Strength, b: Strength) -> Strength {
    let rank = |s: Strength| match s {
        Strength::None => 0,
        Strength::Weak => 1,
        Strength::Strong => 2,
    };
    if rank(a) >= rank(b) { a } else { b }
}

/// What a key under a secret's name becomes, if anything: wholly
/// [`REDACTED`] when it looks like a credential itself, as in
/// `{"token": {"<key>": 1}}`, whatever word it spells, or when what is
/// left of it once it redacts as text does; else as it redacts as text.
/// A key redacted in part is judged by what is left of it, as a second pass
/// would judge it. Keys that collide once redacted are numbered after this,
/// and a second pass can then hide one of them whole, when what precedes
/// its number is itself a long number; that only ever hides more.
fn held_key(key: &str) -> Option<String> {
    if held_credential(key) {
        return Some(REDACTED.to_owned());
    }
    match text(key) {
        Cow::Owned(new_key) if held_credential(&new_key) => Some(REDACTED.to_owned()),
        Cow::Owned(new_key) => Some(new_key),
        Cow::Borrowed(_) => None,
    }
}

/// Whether `key`, under a secret's name, looks like a credential: before
/// its number, read without any marker it holds, both as it is and with
/// the white space and separators around it trimmed, and taken for one if
/// either reading is. So of `password= [REDACTED]` both `password= ` and
/// `password` are read, and a padded credential such as ` <credential>`
/// is one.
fn held_credential(key: &str) -> bool {
    let base = base_name(key);
    if base == REDACTED {
        return false;
    }
    let whole = base.replace(REDACTED, "");
    let trimmed =
        whole.trim_matches(|c: char| c.is_whitespace() || matches!(c, '=' | ':' | ';' | ','));
    [whole.as_str(), trimmed]
        .iter()
        .any(|k| !k.trim().is_empty() && key_looks_like_credential(k))
}

/// Whether a key looks like a credential rather than a name: not a
/// reference, a placeholder, an email, or words and numbers joined by `-`,
/// `_`, `.`, `/` or `:`, where a word may be all capitals, as an
/// environment variable's (`DATABASE_URL`), and either kind may end in a
/// digit or two (`OAUTH2`, `S3`, `oauth2ClientSecret`), and a number may be
/// as long as a date (`claude-3-5-sonnet-20241022`). When it is not plain
/// which a key is, it is taken for a credential: a key hidden is better
/// than a secret shown.
fn key_looks_like_credential(key: &str) -> bool {
    // Letters, then at most two digits, as in `OAUTH2` or `S3`.
    let caps_word = |s: &str| {
        let letters = s.bytes().take_while(u8::is_ascii_uppercase).count();
        let digits = s.len() - letters;
        letters > 0 && digits <= 2 && s.bytes().skip(letters).all(|b| b.is_ascii_digit())
    };
    // A word, a short number or a date, with a word's digit or two dropped
    // after a letter: `oauth2ClientSecret` reads as `oauthClientSecret`.
    let word = |s: &str| {
        if !s.is_empty() && s.len() <= 8 && s.bytes().all(|b| b.is_ascii_digit()) {
            return true;
        }
        let mut plain = String::with_capacity(s.len());
        let mut chars = s.chars().peekable();
        let mut after_letter = false;
        while let Some(c) = chars.next() {
            if c.is_ascii_digit() && after_letter {
                let mut run = String::from(c);
                while let Some(d) = chars.next_if(char::is_ascii_digit) {
                    run.push(d);
                }
                // Dropped only at the word's end, or before the capital of
                // the next: within a word, digits are not a word's.
                let ends = chars.peek().is_none_or(char::is_ascii_uppercase);
                if run.len() <= 2 && ends {
                    after_letter = false;
                    continue;
                }
                plain.push_str(&run);
                after_letter = false;
                continue;
            }
            after_letter = c.is_ascii_alphabetic();
            plain.push(c);
        }
        is_wordlike(&plain) || caps_word(s)
    };
    let email = key
        .split_once('@')
        .is_some_and(|(user, host)| !user.is_empty() && host.contains('.'));
    !(is_not_a_secret(key) || email || key.split(['-', '_', '.', '/', ':']).all(word))
        && looks_like_credential(key)
}

/// Whether `name` is one of [`HEADERS`], in any case.
fn is_header_name(name: &str) -> bool {
    HEADERS.iter().any(|h| name.eq_ignore_ascii_case(h))
}

/// Whether `name` ends, in any case, with one of [`HEADERS`] that starts at
/// a word boundary, as the header rule finds a header's name inside a longer
/// one: `X-Authorization`, `http.proxy-authorization`, not `Xauthorization`.
fn ends_in_header(name: &str) -> bool {
    HEADERS.iter().any(|h| {
        let Some(at) = name.len().checked_sub(h.len()) else {
            return false;
        };
        let word_before = name.as_bytes()[..at]
            .last()
            .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_');
        name.is_char_boundary(at) && name[at..].eq_ignore_ascii_case(h) && !word_before
    })
}

/// Header names whose values are credentials.
const HEADERS: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "cookie",
    "set-cookie",
    "x-api-key",
    "x-auth-token",
];

/// Whether `secret` is the credential of a name and value pair named `name`:
/// a header's credential, or a credential under a secret's name. A pair
/// that says it is one, `{"name": …, "value": …}`, needs only a secret's
/// name; a bare pair, `[…, …]`, needs a value that looks like a
/// credential too, so `["password", "email"]` is a list.
fn pair_holds_secret(name: &str, secret: &Value, explicit: bool) -> bool {
    let Some(secret) = secret.as_str() else {
        return false;
    };
    if let Some(header) = header_named(name) {
        if is_header_secret(header, secret) {
            return true;
        }
        // A header by its own name is judged as a header alone; one only
        // by its last dotted segment is read by its name too.
        if header.len() == name.len() {
            return false;
        }
    }
    match strength(name) {
        Strength::Strong if explicit => is_secret_value(Strength::Strong, secret),
        Strength::None => false,
        _ => looks_like_credential(secret),
    }
}

/// Whether a pair named `name` holds a secret in a value of more than a
/// string, such as an object, an array or a number: when it is a header's
/// name, or a secret's, as `password` is.
fn pair_holds_more(name: &str) -> bool {
    header_named(name).is_some() || strength(name) == Strength::Strong
}

/// The fields of a pair's object that name it, `name`, `key`, `header` or
/// `headerName`, and that hold its value, `value` or `headerValue`, in any
/// case, as AWS writes `Name` and `Value`.
const PAIR_NAME_FIELDS: &[&str] = &["name", "key", "header", "headerName"];
const PAIR_VALUE_FIELDS: &[&str] = &["value", "headerValue"];

/// Whether `key` is one of `fields`, in any case.
fn is_pair_field(key: &str, fields: &[&str]) -> bool {
    for field in fields {
        if key.eq_ignore_ascii_case(field) {
            return true;
        }
    }
    false
}

/// Whether a pair's value, `secret`, is hidden under its name: a string as
/// [`pair_holds_secret`] judges it, or a value of more than a string as
/// [`pair_holds_more`] does.
fn pair_value_hidden(name: &str, secret: &Value) -> bool {
    // A value of more than a string: an object, an array or a number.
    let more = !secret.is_string() && !secret.is_null() && !secret.is_boolean();
    if more {
        return pair_holds_more(name);
    }
    pair_holds_secret(name, secret, true)
}

/// Hide a header's or a secret's value given as a pair: as an array,
/// `["Authorization", "..."]`, or as an object, `{"name": "Authorization",
/// "value": "..."}`, its fields in any case (see [`PAIR_NAME_FIELDS`]). An
/// object's value of more than a string is hidden whole under a name
/// [`pair_holds_more`] reads so.
fn hide_pair_secret(value: &mut Value) {
    match value {
        Value::Array(items)
            if items.len() == 2
                && items[0]
                    .as_str()
                    .is_some_and(|name| pair_holds_secret(name, &items[1], false)) =>
        {
            items[1] = Value::String(REDACTED.into());
        }
        Value::Object(fields) => {
            let names: Vec<String> = fields
                .iter()
                .filter(|(key, _)| is_pair_field(key, PAIR_NAME_FIELDS))
                .filter_map(|(_, name)| name.as_str().map(str::to_owned))
                .collect();
            for (key, secret) in fields.iter_mut() {
                if is_pair_field(key, PAIR_VALUE_FIELDS)
                    && names.iter().any(|name| pair_value_hidden(name, secret))
                {
                    *secret = Value::String(REDACTED.into());
                }
            }
        }
        _ => {}
    }
}

/// In an argument list, the value after a secret-named flag.
fn redact_flag_values(items: &mut [Value]) {
    for i in 1..items.len() {
        let flag = items[i - 1]
            .as_str()
            .and_then(|f| f.strip_prefix("--").or_else(|| f.strip_prefix('-')))
            .filter(|f| !f.contains('='))
            .map(strength)
            .unwrap_or(Strength::None);
        if flag != Strength::None && items[i].as_str().is_some_and(|v| is_secret_value(flag, v)) {
            items[i] = Value::String(REDACTED.into());
        }
    }
}

fn redact_nested(value: &mut Value, nested: usize) {
    hide_pair_secret(value);
    match value {
        Value::String(string) => redact_string(string, nested),
        Value::Array(items) => {
            redact_flag_values(items);
            items
                .iter_mut()
                .for_each(|item| redact_nested(item, nested));
        }
        Value::Object(fields) => {
            let renamed = rename_keys(fields, |key| match text(key) {
                Cow::Owned(new_key) => Some(new_key),
                Cow::Borrowed(_) => None,
            });
            for (key, field) in fields.iter_mut() {
                let name = renamed
                    .get(key)
                    .map_or_else(|| base_name(key), |r| r.original.as_str());
                // A header's value, such as `"Authorization": "Bearer …"`.
                if let Some(header) = header_named(name)
                    && field.as_str().is_some_and(|v| is_header_secret(header, v))
                {
                    *field = Value::String(REDACTED.into());
                    continue;
                }
                match judged(key, &renamed, false) {
                    Strength::None => redact_nested(field, nested),
                    held => redact_held(held, field, nested),
                }
                hide_header_secret(name, field);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
    settle_pair(value); // unheld
}

/// Replaces secrets in every key and string of a JSON value.
pub fn value(value: &mut Value) {
    redact_nested(value, 0);
}

/// Tell the person where to sign in: Codex's authorize address for
/// `atomic model login`, written as it is. It holds no secret (a client id,
/// where to come back to, and a random state and PKCE challenge, which are
/// public), but a random value can look like a token, and redacting one
/// would break the login. Anything but such an address, on loopback or over
/// HTTPS with no user or password in it, is redacted as any line is. Either
/// is then made safe for a terminal, as every log line is.
pub fn log_sign_in_address(address: &str) {
    eprintln!("{}", sign_in_line(address));
}

/// What [`log_sign_in_address`] writes for `address`.
pub(crate) fn sign_in_line(address: &str) -> String {
    let authorize = url::Url::parse(address).is_ok_and(|u| {
        let local = matches!(u.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
        (u.scheme() == "https" || (u.scheme() == "http" && local))
            && u.username().is_empty()
            && u.password().is_none()
            && u.path() == "/oauth/authorize"
    });
    let line = format!("Sign in in your browser. If it did not open, go to:\n\n  {address}\n");
    let line = if authorize && line.chars().count() <= MAX_TEXT {
        line
    } else {
        bounded(&line, MAX_TEXT)
    };
    crate::terminal::block(&line)
}

/// Tell the person the link that opens atomic's local console once,
/// `{url}open/{token}`, written as it is. The token is a secret, but this
/// line is how it reaches the person, so redacting it would leave no way in;
/// atomic prints it only to its own terminal. It is written whole only when
/// `url` is atomic's console address (`http://` on loopback, with a port, no
/// user, password, query or fragment, and the path `/`) and `token` is 64
/// lowercase hex digits; anything else is redacted as any line is. Either is
/// then made safe for a terminal, as every log line is.
pub fn log_console_link(who: &str, url: &str, token: &str) {
    eprintln!("{}", console_link_line(who, url, token));
}

/// What [`log_console_link`] writes.
pub(crate) fn console_link_line(who: &str, url: &str, token: &str) -> String {
    let console = url::Url::parse(url).is_ok_and(|u| {
        u.scheme() == "http"
            && matches!(u.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
            && u.port().is_some()
            && u.username().is_empty()
            && u.password().is_none()
            && u.path() == "/"
            && u.query().is_none()
            && u.fragment().is_none()
    }) && url.ends_with('/');
    let token_ok = token.len() == 64
        && token
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    let line = format!(
        "{who}: open the console with {url}open/{token} (it opens once, in one browser, within \
         10 minutes)"
    );
    if console && token_ok && line.chars().count() <= MAX_TEXT {
        crate::terminal::block(line.as_str())
    } else {
        logged(&line)
    }
}

/// Write one log line to stderr, redacted and bounded to [`MAX_TEXT`]
/// characters, and then made safe for a terminal, which can lengthen it. atomic's own log lines go
/// through this, never straight to `eprintln!`: what they name, a run's id
/// or a principal, and what they quote can come from a caller or a model.
pub fn log(line: impl AsRef<str>) {
    eprintln!("{}", logged(line.as_ref()));
}

/// What [`log`] writes for `line`: redacted first, since redaction reads a
/// terminal escape sequence around a token as it is written, then escaped.
fn logged(line: &str) -> String {
    crate::terminal::block(&bounded(line, MAX_TEXT))
}

/// One log line put together from atomic's own words, names and text made
/// safe already, written as they are: none of it is redacted again, so
/// atomic's words and the names in them are never mistaken for a secret,
/// and nothing one part holds, such as the start of a private key, reaches
/// the others. Each line is written by itself, so nothing one line holds
/// changes what later lines show.
#[derive(Debug, Default)]
pub struct Line {
    text: String,
}

impl Line {
    /// An empty line.
    pub fn new() -> Self {
        Self::default()
    }

    /// atomic's own words. Only text written into atomic itself is
    /// `'static`, so no value read at run time comes in here.
    pub fn plain(mut self, words: &'static str) -> Self {
        self.text.push_str(words);
        self
    }

    /// Text that is safe to show as it is: a name a person or a workflow
    /// chose, such as a run's id, or a value redacted already, such as by
    /// [`value`] or [`bounded`]. It needs no escaping first: the whole line
    /// is made safe for a terminal when it is written.
    pub fn shown(mut self, text: &str) -> Self {
        self.text.push_str(text);
        self
    }

    /// Text that may hold a secret, such as an error or what a model or a
    /// command said: redacted on its own, so nothing in it changes how the
    /// names beside it are shown.
    pub fn redacted(mut self, value: &str) -> Self {
        self.text.push_str(&text(value));
        self
    }

    /// What it writes: its text, bounded to [`MAX_TEXT`] characters, then
    /// made safe for a terminal, whatever a part of it missed, which can
    /// lengthen it.
    fn written(&self) -> String {
        crate::terminal::block(&cut(&self.text, MAX_TEXT))
    }

    /// Write it to stderr, as [`Line::written`] gives it.
    pub fn log(self) {
        eprintln!("{}", self.written());
    }

    /// Write it to stderr with no line end, flushed, as a prompt for a
    /// person to type after.
    pub fn prompt(self) {
        use std::io::Write;
        let mut e = std::io::stderr().lock();
        let _ = write!(e, "{}", self.written());
        let _ = e.flush();
    }
}

/// A writer that redacts each line before it reaches stderr, for code that
/// writes its log lines to a `Write` it is given. A line is written once
/// it ends, or when the writer is flushed or dropped. The lines inside a
/// private key block that one line opens are not written at all.
pub struct Lines {
    pending: Vec<u8>,
    key_label: Option<String>,
    out: Box<dyn std::io::Write + Send>,
}

/// Whether this process's stderr is a terminal, for code that writes to it
/// through [`stderr_lines`] or [`log`] and must know whether a person sees
/// it.
pub fn stderr_is_terminal() -> bool {
    std::io::IsTerminal::is_terminal(&std::io::stderr())
}

/// A [`Lines`] writer to this process's stderr.
pub fn stderr_lines() -> Lines {
    lines_to(Box::new(std::io::stderr()))
}

/// A [`Lines`] writer to `out`.
pub fn lines_to(out: Box<dyn std::io::Write + Send>) -> Lines {
    Lines {
        pending: Vec::new(),
        key_label: None,
        out,
    }
}

impl Lines {
    fn emit(&mut self, upto: usize) -> std::io::Result<()> {
        let line: Vec<u8> = self.pending.drain(..upto).collect();
        let line = String::from_utf8_lossy(&line);
        let line = line.strip_suffix('\n').unwrap_or(&line);
        let line = if let Some(label) = &self.key_label {
            let Some(after) = after_private_key(line, label) else {
                return Ok(());
            };
            self.key_label = None;
            if after.trim().is_empty() {
                return Ok(());
            }
            after
        } else {
            line
        };
        let mut rest = line;
        while let Some((at, found)) = rest
            .match_indices("-----BEGIN ")
            .find_map(|(at, _)| PRIVATE_KEY.captures(&rest[at..]).map(|found| (at, found)))
        {
            let Some(after) = after_private_key(&rest[at..], &found[1]) else {
                self.key_label = Some(found[1].to_owned());
                break;
            };
            rest = after;
        }
        writeln!(self.out, "{}", logged(line))
    }
}

impl std::io::Write for Lines {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.pending.extend_from_slice(bytes);
        while let Some(end) = self.pending.iter().position(|b| *b == b'\n') {
            self.emit(end + 1)?;
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if !self.pending.is_empty() {
            self.emit(self.pending.len())?;
        }
        self.out.flush()
    }
}

impl Drop for Lines {
    fn drop(&mut self) {
        let _ = std::io::Write::flush(self);
    }
}

/// Format and write one redacted log line to stderr, as `eprintln!` would.
#[macro_export]
macro_rules! log_line {
    ($($arg:tt)*) => {
        $crate::redact::log(format!($($arg)*))
    };
}

/// What a panic writes, before it is redacted: its thread, where it
/// happened, its message and, when `RUST_BACKTRACE` asks for one, its
/// backtrace.
fn panic_text(info: &std::panic::PanicHookInfo<'_>) -> String {
    let thread = std::thread::current();
    let name = thread.name().unwrap_or("<unnamed>");
    let mut message = format!("thread '{name}' {info}");
    let backtrace = std::backtrace::Backtrace::capture();
    if backtrace.status() == std::backtrace::BacktraceStatus::Captured {
        message.push_str(&format!("\nstack backtrace:\n{backtrace}"));
    }
    message
}

/// What a panic writes, redacted (see [`panic_text`]).
pub fn panic_message(info: &std::panic::PanicHookInfo<'_>) -> String {
    bounded(&panic_text(info), MAX_TEXT)
}

/// What a panic writes when its message could not be redacted.
pub const UNREDACTED_PANIC: &str =
    "atomic panicked, and its message could not be redacted, so it is not shown";

std::thread_local! {
    /// Whether this thread redacts a panic's message, whose own panic must
    /// not be redacted again.
    static REDACTING_A_PANIC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Where this thread's last panic happened, as the hook saw it.
    static PANICKED_AT: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// How long a panic's hook waits for its message to be redacted. Redacting
/// a bounded message takes far less; a redaction that waits on what the
/// panicking thread holds, such as a rule it was building when it panicked,
/// never ends.
const PANIC_REDACTION_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// `text` redacted by `redact` on a thread of its own, so a panic in
/// redaction is that thread's and not one inside this panic's hook; if it
/// panics, or has not finished within [`PANIC_REDACTION_WAIT`],
/// [`UNREDACTED_PANIC`].
fn redact_panic(text: String, redact: fn(&str) -> String) -> String {
    redact_panic_within(text, redact, PANIC_REDACTION_WAIT)
}

/// [`redact_panic`], waiting at most `wait`.
fn redact_panic_within(
    text: String,
    redact: fn(&str) -> String,
    wait: std::time::Duration,
) -> String {
    let (done, redacted) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("atomic-panic-redaction".into())
        .spawn(move || {
            REDACTING_A_PANIC.with(|r| r.set(true));
            let _ = done.send(redact(&text));
        });
    match spawned {
        // A thread that panics drops its sender, so this ends at once.
        Ok(_) => redacted
            .recv_timeout(wait)
            .unwrap_or_else(|_| UNREDACTED_PANIC.to_owned()),
        Err(_) => UNREDACTED_PANIC.to_owned(),
    }
}

/// What the hook writes for a panic: nothing for one in redaction itself,
/// whose hook writes the fixed message for it, and `message` otherwise.
fn hook_line(redacting: bool, message: impl FnOnce() -> String) -> Option<String> {
    (!redacting).then(message)
}

/// Where the hook [`install_panic_hook`] installed last is, as an address:
/// the process's panic hook is atomic's only when it is that very hook, and
/// it still lives ([`HOOK_ALIVE`]), so that its address is no other hook's
/// that came to be where it was freed.
static HOOK_AT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Held by the hook [`install_panic_hook`] installed last, for as long as
/// that hook lives, and here.
static HOOK_ALIVE: std::sync::Mutex<Option<std::sync::Arc<()>>> = std::sync::Mutex::new(None);

/// The panic hook type.
type Hook = Box<dyn Fn(&std::panic::PanicHookInfo<'_>) + Sync + Send + 'static>;

/// Where `hook` is.
fn hook_address(hook: &Hook) -> usize {
    std::ptr::from_ref(&**hook).cast::<()>() as usize
}

/// Put atomic's redacting panic hook back as the process's unless it is so
/// already, and say whether it had to: it had to when code that is not
/// atomic's set a hook of its own, as Codex's terminal client does
/// (`color_eyre::install`), also one that wraps atomic's and so could write
/// or trace a panic's message before calling it, and before any was
/// installed. While it looks, the standard hook is the process's for an
/// instant: a panic then is written by it, unredacted.
pub fn keep_panic_hook() -> bool {
    let current = std::panic::take_hook();
    let ours = HOOK_AT.load(std::sync::atomic::Ordering::SeqCst);
    let alive = HOOK_ALIVE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .is_some_and(|alive| std::sync::Arc::strong_count(alive) > 1);
    // `scripts/controls/panic-hook-identity.row` switches this off.
    if alive && hook_address(&current) == ours {
        std::panic::set_hook(current);
        return false;
    }
    install_panic_hook();
    drop(current);
    true
}

std::thread_local! {
    /// Whether this thread's panics are written nowhere, for a thread whose
    /// standard error leads back to itself.
    static PANICS_UNWRITTEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Write nothing for a panic on this thread: for a thread that reads what
/// this process writes to its standard error, which would wait on itself to
/// write it.
pub fn write_no_panics_on_this_thread() {
    PANICS_UNWRITTEN.with(|p| p.set(true));
}

/// Where this thread's last panic happened (`file:line:column`), once, if
/// the hook [`install_panic_hook`] installs saw it: for code that catches
/// the panic and reports it.
pub fn take_panic_location() -> Option<String> {
    PANICKED_AT
        .try_with(|at| at.borrow_mut().take())
        .ok()
        .flatten()
}

/// Make a panic write its message redacted, in place of the standard
/// hook's unredacted text. Redaction runs on a thread of its own: if it
/// panics, or does not finish, a fixed message is written once instead,
/// and that panic is not redacted again. It also notes where the panic
/// happened, for [`take_panic_location`]. Call it first thing in `main`,
/// and again whenever something else replaced it (see [`keep_panic_hook`]).
pub fn install_panic_hook() {
    // Never zero-sized, so that each hook installed has an address of its
    // own while it lives (see [`keep_panic_hook`]).
    let alive = std::sync::Arc::new(());
    *HOOK_ALIVE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(std::sync::Arc::clone(&alive));
    let hook: Hook = Box::new(move |info| {
        let _alive = &alive;
        if let Some(at) = info.location() {
            let _ = PANICKED_AT.try_with(|p| *p.borrow_mut() = Some(at.to_string()));
        }
        if PANICS_UNWRITTEN
            .try_with(std::cell::Cell::get)
            .unwrap_or(false)
        {
            return;
        }
        if let Some(line) = hook_line(REDACTING_A_PANIC.with(std::cell::Cell::get), || {
            redact_panic(panic_text(info), logged)
        }) {
            eprintln!("{line}");
        }
    });
    HOOK_AT.store(hook_address(&hook), std::sync::atomic::Ordering::SeqCst);
    std::panic::set_hook(hook);
}
