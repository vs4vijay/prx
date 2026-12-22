//! Why a review failed: the failure's kind and the one sanitiser every
//! failure text passes through before it is logged, stored, or shown.
//!
//! Pure: no I/O and no clock. The stored record is
//! [`crate::state::ReviewFailure`]; this module owns what goes into it.

use serde::{Deserialize, Serialize};

use crate::agent::AgentError;
use crate::health::truncate_chars;

/// The longest failure message prx stores or shows, in characters.
pub const FAILURE_MAX_CHARS: usize = 300;

/// The longest failure message a desktop banner carries, in characters.
pub const BANNER_MAX_CHARS: usize = 120;

/// What stands in for a secret-looking string.
const REDACTED: &str = "[redacted]";

/// Input beyond this many characters is dropped before redaction: the
/// result is capped far below it, so the rest could never be shown.
const SCAN_MAX_CHARS: usize = 4000;

/// What kind of failure ended a review. Serialized in `snake_case`; a value
/// this build does not know decodes as [`FailureKind::Unknown`], so a newer
/// peer can add kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    /// The engine's binary is not installed or not on `PATH`.
    EngineNotFound,
    /// The engine ran past `agent_timeout_seconds`.
    EngineTimeout,
    /// The engine's process exited with an error.
    EngineFailed,
    /// The engine wrote no manifest, or one that does not validate.
    InvalidManifest,
    /// The engine is misconfigured or no longer configured.
    EngineConfig,
    /// The environment variable holding an LLM API key is not set.
    ApiKeyMissing,
    /// The LLM API refused, failed, or answered with something unusable.
    LlmApi,
    /// A GitHub read (PR detail or diff) failed before the engine ran.
    GithubRead,
    /// The review ran but posting it to GitHub failed.
    GithubPost,
    /// Something inside prx failed (I/O, state).
    Internal,
    /// A kind this build does not know.
    #[serde(other)]
    Unknown,
}

impl FailureKind {
    /// The kind of failure an engine error is. Usage attached to the error
    /// does not change its kind.
    pub fn from_agent_error(error: &AgentError) -> FailureKind {
        match error.cause() {
            AgentError::BinaryNotFound(_) => FailureKind::EngineNotFound,
            AgentError::Timeout { .. } => FailureKind::EngineTimeout,
            AgentError::CommandFailed { .. } => FailureKind::EngineFailed,
            AgentError::ManifestMissing { .. } | AgentError::Manifest(_) => {
                FailureKind::InvalidManifest
            }
            AgentError::Config(_) => FailureKind::EngineConfig,
            AgentError::ApiKeyMissing(_) => FailureKind::ApiKeyMissing,
            AgentError::LlmHttp { .. }
            | AgentError::LlmTransport(_)
            | AgentError::LlmResponse(_) => FailureKind::LlmApi,
            AgentError::Io(_) => FailureKind::Internal,
            // `cause()` never returns the wrapper; kept for exhaustiveness.
            AgentError::WithUsage { .. } => FailureKind::Unknown,
        }
    }

    /// The wire name (`engine_timeout`).
    pub fn as_str(self) -> &'static str {
        match self {
            FailureKind::EngineNotFound => "engine_not_found",
            FailureKind::EngineTimeout => "engine_timeout",
            FailureKind::EngineFailed => "engine_failed",
            FailureKind::InvalidManifest => "invalid_manifest",
            FailureKind::EngineConfig => "engine_config",
            FailureKind::ApiKeyMissing => "api_key_missing",
            FailureKind::LlmApi => "llm_api",
            FailureKind::GithubRead => "github_read",
            FailureKind::GithubPost => "github_post",
            FailureKind::Internal => "internal",
            FailureKind::Unknown => "unknown",
        }
    }

    /// A few plain words for a status line (`engine timed out`).
    pub fn label(self) -> &'static str {
        match self {
            FailureKind::EngineNotFound => "engine not found",
            FailureKind::EngineTimeout => "engine timed out",
            FailureKind::EngineFailed => "engine failed",
            FailureKind::InvalidManifest => "invalid review manifest",
            FailureKind::EngineConfig => "engine misconfigured",
            FailureKind::ApiKeyMissing => "API key missing",
            FailureKind::LlmApi => "LLM API error",
            FailureKind::GithubRead => "could not read the PR from GitHub",
            FailureKind::GithubPost => "could not post the review to GitHub",
            FailureKind::Internal => "internal error",
            FailureKind::Unknown => "error",
        }
    }
}

impl std::fmt::Display for FailureKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A failure text made safe to log, store, and show: ANSI escape sequences
/// and control characters removed, whitespace collapsed to single spaces,
/// secret-looking strings replaced with `[redacted]`, and the result cut to
/// [`FAILURE_MAX_CHARS`] characters (ending in `…` when cut).
///
/// Redacted: GitHub tokens (`ghp_…`, `gho_…`, `ghu_…`, `ghs_…`, `ghr_…`,
/// `github_pat_…`), `sk-…` API keys, the credential after `Bearer` /
/// `Basic`, and long values of `…key=`, `…token=`, `…secret=`,
/// `…password=` (with `=` or `:`). Engine output is untrusted and may echo
/// its environment; this is the one choke point for it.
pub fn sanitize_failure(text: &str) -> String {
    sanitize_to(text, FAILURE_MAX_CHARS)
}

/// [`sanitize_failure`] with another cap (at least one character).
pub fn sanitize_to(text: &str, max: usize) -> String {
    let stripped = strip_escapes(text);
    let flat = stripped.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars: Vec<char> = flat.chars().take(SCAN_MAX_CHARS).collect();
    truncate_chars(&redact(&chars), max.max(1))
}

/// Drop ANSI escape sequences (CSI, OSC, and two-character escapes) and
/// turn every other control character into a space.
fn strip_escapes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(if c.is_control() { ' ' } else { c });
            continue;
        }
        match chars.peek().copied() {
            // CSI: parameters and intermediates, then one final byte.
            Some('[') => {
                chars.next();
                for c in chars.by_ref() {
                    if ('\u{40}'..='\u{7e}').contains(&c) {
                        break;
                    }
                }
            }
            // OSC: up to BEL or the string terminator `ESC \`.
            Some(']') => {
                chars.next();
                while let Some(c) = chars.next() {
                    if c == '\u{7}' {
                        break;
                    }
                    if c == '\u{1b}' {
                        if chars.peek() == Some(&'\\') {
                            chars.next();
                        }
                        break;
                    }
                }
            }
            // Any other escape is ESC plus one character.
            Some(_) => {
                chars.next();
            }
            None => {}
        }
    }
    out
}

/// Characters of a name or an opaque token.
fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

/// Characters of a credential value (tokens, base64, JWTs).
fn is_value_char(c: char) -> bool {
    is_token_char(c) || matches!(c, '.' | '=' | '+' | '/' | '~')
}

fn starts_with_at(chars: &[char], at: usize, prefix: &str) -> bool {
    let mut rest = chars.get(at..).unwrap_or(&[]).iter();
    prefix.chars().all(|p| rest.next() == Some(&p))
}

/// How many characters from `at` satisfy `pred`.
fn run_len(chars: &[char], at: usize, pred: fn(char) -> bool) -> usize {
    chars
        .get(at..)
        .unwrap_or(&[])
        .iter()
        .take_while(|c| pred(**c))
        .count()
}

/// Prefixes that mark a token by themselves.
const TOKEN_PREFIXES: &[&str] = &["github_pat_", "ghp_", "gho_", "ghu_", "ghs_", "ghr_", "sk-"];

/// The shortest tail after a token prefix that counts as a token.
const TOKEN_MIN_TAIL: usize = 8;

/// Name endings whose value is a credential (`api_key=…`, `token: …`).
const SECRET_NAME_ENDINGS: &[&str] = &["key", "token", "secret", "password", "passwd"];

/// The shortest labelled value that is redacted.
const LABELLED_MIN_CHARS: usize = 16;

/// The shortest credential after `Bearer` / `Basic` that is redacted.
const SCHEME_MIN_CHARS: usize = 12;

/// A prefixed token starting at `at`: the index just past it.
fn token_at(chars: &[char], at: usize) -> Option<usize> {
    TOKEN_PREFIXES.iter().find_map(|prefix| {
        if !starts_with_at(chars, at, prefix) {
            return None;
        }
        let tail_at = at + prefix.chars().count();
        let tail = run_len(chars, tail_at, is_token_char);
        (tail >= TOKEN_MIN_TAIL).then_some(tail_at + tail)
    })
}

/// A credential introduced by the word starting at `at` (`Bearer <value>`,
/// `api_key=<value>`, `"token": "<value>"`): where the value starts and the
/// index just past it.
fn labelled_secret_at(chars: &[char], at: usize) -> Option<(usize, usize)> {
    let name_len = run_len(chars, at, is_token_char);
    if name_len == 0 {
        return None;
    }
    let name: String = chars[at..at + name_len]
        .iter()
        .collect::<String>()
        .to_ascii_lowercase();
    let mut i = at + name_len;

    if name == "bearer" || name == "basic" {
        if chars.get(i) != Some(&' ') {
            return None;
        }
        let start = i + 1;
        let len = run_len(chars, start, is_value_char);
        let value = &chars[start..start + len];
        // Plain words after the scheme name (`Bearer authentication
        // failed`) are not credentials.
        let opaque = value.iter().any(|c| !c.is_ascii_lowercase());
        return (len >= SCHEME_MIN_CHARS && opaque).then_some((start, start + len));
    }

    if !SECRET_NAME_ENDINGS.iter().any(|end| name.ends_with(end)) {
        return None;
    }
    let is_quote = |c: char| c == '"' || c == '\'';
    i += run_len(chars, i, is_quote);
    if !matches!(chars.get(i).copied(), Some('=' | ':')) {
        return None;
    }
    i += 1;
    i += run_len(chars, i, |c| c == ' ');
    i += run_len(chars, i, is_quote);
    let len = run_len(chars, i, is_value_char);
    // A path is not a credential (`token: /home/me/.config/...`).
    let path = matches!(chars.get(i).copied(), Some('/' | '.' | '~'));
    (len >= LABELLED_MIN_CHARS && !path).then_some((i, i + len))
}

fn redact(chars: &[char]) -> String {
    let mut out = String::with_capacity(chars.len());
    let mut i = 0;
    while i < chars.len() {
        let boundary = i == 0 || !is_token_char(chars[i - 1]);
        if boundary {
            if let Some(end) = token_at(chars, i) {
                out.push_str(REDACTED);
                i = end;
                continue;
            }
            if let Some((start, end)) = labelled_secret_at(chars, i) {
                out.extend(&chars[i..start]);
                out.push_str(REDACTED);
                i = end;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_use_snake_case_and_unknown_values_decode_as_unknown() {
        for kind in [
            FailureKind::EngineNotFound,
            FailureKind::EngineTimeout,
            FailureKind::EngineFailed,
            FailureKind::InvalidManifest,
            FailureKind::EngineConfig,
            FailureKind::ApiKeyMissing,
            FailureKind::LlmApi,
            FailureKind::GithubRead,
            FailureKind::GithubPost,
            FailureKind::Internal,
            FailureKind::Unknown,
        ] {
            let json = serde_json::to_string(&kind).unwrap();
            assert_eq!(json, format!("\"{}\"", kind.as_str()));
            assert_eq!(serde_json::from_str::<FailureKind>(&json).unwrap(), kind);
            assert_eq!(kind.to_string(), kind.as_str());
            assert!(!kind.label().is_empty());
        }
        assert_eq!(
            serde_json::from_str::<FailureKind>("\"from_the_future\"").unwrap(),
            FailureKind::Unknown
        );
    }

    #[test]
    fn agent_errors_map_to_kinds_with_or_without_usage() {
        let cases = [
            (
                AgentError::BinaryNotFound("pi".into()),
                FailureKind::EngineNotFound,
            ),
            (
                AgentError::Timeout {
                    timeout: 9,
                    command: "pi".into(),
                },
                FailureKind::EngineTimeout,
            ),
            (
                AgentError::CommandFailed {
                    command: "pi".into(),
                    stderr: "boom".into(),
                },
                FailureKind::EngineFailed,
            ),
            (
                AgentError::ManifestMissing {
                    path: "/tmp/m.json".into(),
                },
                FailureKind::InvalidManifest,
            ),
            (
                AgentError::Manifest("bad".into()),
                FailureKind::InvalidManifest,
            ),
            (AgentError::Config("bad".into()), FailureKind::EngineConfig),
            (
                AgentError::ApiKeyMissing("SOME_VAR".into()),
                FailureKind::ApiKeyMissing,
            ),
            (
                AgentError::LlmHttp {
                    status: 500,
                    detail: "oops".into(),
                },
                FailureKind::LlmApi,
            ),
            (
                AgentError::LlmTransport("refused".into()),
                FailureKind::LlmApi,
            ),
            (AgentError::LlmResponse("empty".into()), FailureKind::LlmApi),
            (
                AgentError::Io(std::io::Error::other("disk")),
                FailureKind::Internal,
            ),
        ];
        for (error, kind) in cases {
            assert_eq!(FailureKind::from_agent_error(&error), kind, "{error}");
        }
        let with_usage = AgentError::Manifest("bad".into())
            .with_usage(Some(crate::usage::TokenUsage::default()));
        assert_eq!(
            FailureKind::from_agent_error(&with_usage),
            FailureKind::InvalidManifest
        );
    }

    #[test]
    fn escapes_and_control_characters_are_removed_and_whitespace_collapsed() {
        let raw =
            "\u{1b}[1;31merror\u{1b}[0m:\tnot   logged in\r\n\n  run `gh auth login`\u{0}\u{7}";
        assert_eq!(
            sanitize_failure(raw),
            "error: not logged in run `gh auth login`"
        );
        // OSC (window title) ended by BEL and by ESC \, and a bare escape.
        assert_eq!(
            sanitize_failure("a\u{1b}]0;title\u{7}b\u{1b}]8;;http://x\u{1b}\\c\u{1b}Md\u{1b}"),
            "abcd"
        );
        assert_eq!(sanitize_failure(""), "");
        assert_eq!(sanitize_failure(" \n\t "), "");
    }

    #[test]
    fn token_looking_strings_are_redacted() {
        let cases = [
            (
                "remote: bad credentials for ghp_abcdefghijklmnopqrstuvwxyz0123456789",
                "remote: bad credentials for [redacted]",
            ),
            (
                "https://x-access-token:ghs_ABCDEFGHIJKLMNOP1234@github.com/o/r failed",
                "https://x-access-token:[redacted]@github.com/o/r failed",
            ),
            (
                "token github_pat_11ABCDEFG0abcdefghij_klmnopqrstuvwxyz rejected",
                "token [redacted] rejected",
            ),
            (
                "invalid x-api-key: sk-ant-api03-abcdefghijklmnop",
                "invalid x-api-key: [redacted]",
            ),
            (
                "Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.abc-DEF_123 was refused",
                "Authorization: Bearer [redacted] was refused",
            ),
            (
                "env OPENAI_API_KEY=abcdefghijklmnopqrstuvwxyz012345 was echoed",
                "env OPENAI_API_KEY=[redacted] was echoed",
            ),
            (
                r#"{"access_token": "0123456789abcdef0123456789abcdef"}"#,
                r#"{"access_token": "[redacted]"}"#,
            ),
            (
                "password:'correct-horse-battery-staple'",
                "password:'[redacted]'",
            ),
        ];
        for (raw, want) in cases {
            assert_eq!(sanitize_failure(raw), want);
        }
    }

    #[test]
    fn ordinary_text_is_not_redacted() {
        for text in [
            "LLM API key missing: environment variable ANTHROPIC_API_KEY is not set",
            "Bearer authentication failed",
            "task-runner exited: disk-full on /dev/disk1s1",
            "invalid review manifest: missing key: verdict",
            "token: /Users/someone/.local/share/prx/ipc-token is unreadable",
            "agent timed out after 600s: claude -p --output-format json",
            "unknown flag: --ask-for-approval",
        ] {
            assert_eq!(sanitize_failure(text), text);
        }
    }

    #[test]
    fn long_text_is_cut_on_a_character_boundary_with_an_ellipsis() {
        let exact = "é".repeat(FAILURE_MAX_CHARS);
        assert_eq!(sanitize_failure(&exact), exact);

        let long = "é".repeat(FAILURE_MAX_CHARS + 50);
        let cut = sanitize_failure(&long);
        assert_eq!(cut.chars().count(), FAILURE_MAX_CHARS);
        assert!(cut.ends_with('\u{2026}'), "{cut}");
        assert!(cut.starts_with("éé"));

        // Mixed widths around the cap: 4-byte and 3-byte characters.
        let mixed = format!("{}{}", "a".repeat(FAILURE_MAX_CHARS - 2), "🦀日本語");
        let cut = sanitize_failure(&mixed);
        assert_eq!(cut.chars().count(), FAILURE_MAX_CHARS);
        assert!(cut.ends_with("🦀\u{2026}"), "{cut}");

        assert_eq!(sanitize_to("abcdef", 4), "abc\u{2026}");
    }

    #[test]
    fn a_secret_cut_by_the_cap_is_still_redacted_first() {
        let raw = format!(
            "{} ghp_abcdefghijklmnopqrstuvwxyz0123456789",
            "x".repeat(FAILURE_MAX_CHARS - 6)
        );
        let cut = sanitize_failure(&raw);
        assert!(!cut.contains("ghp_"), "{cut}");
        assert_eq!(cut.chars().count(), FAILURE_MAX_CHARS);
    }

    #[test]
    fn huge_input_is_bounded() {
        let raw = "line of engine output\n".repeat(200_000);
        assert_eq!(sanitize_failure(&raw).chars().count(), FAILURE_MAX_CHARS);
    }
}
