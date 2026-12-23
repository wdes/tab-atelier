// SPDX-License-Identifier: MPL-2.0

//! Redact known credential/token formats from captured text and logs.
//!
//! Prefix table follows `TruffleHog`'s GitHub/GitLab/OpenAI detectors, Gitleaks'
//! GitHub/GitLab/OpenAI rules, Composer's GitHub token prefix shape, and the
//! project's own `kalpin_`/`mounch_` tokens. A literal-prefix scan keeps this
//! dependency-free and fast enough to run on every captured request/reply.

use crate::inspect::Capture;

pub const MARKER: &str = "<redacted-credential>";

type BytePred = fn(u8) -> bool;

const fn is_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

const fn is_token(byte: u8) -> bool {
    is_word(byte) || byte == b'-'
}

const fn is_glpat(byte: u8) -> bool {
    is_token(byte) || byte == b'=' || byte == b'.'
}

fn run(s: &str, start: usize, pred: impl Fn(u8) -> bool) -> usize {
    let bytes = s.as_bytes();
    let mut end = start;
    while end < bytes.len() && pred(bytes[end]) {
        end += 1;
    }
    end
}

fn trim_trailing_dots(s: &str, start: usize, mut end: usize) -> usize {
    let bytes = s.as_bytes();
    while end > start && bytes[end - 1] == b'.' {
        end -= 1;
    }
    end
}

fn ends_at_boundary(s: &str, end: usize) -> bool {
    s.as_bytes().get(end).is_none_or(|byte| !is_word(*byte))
}

fn fixed_token(s: &str, prefix: &str, min: usize, max: usize, pred: impl Fn(u8) -> bool) -> Option<usize> {
    let rest = s.strip_prefix(prefix)?;
    let end = run(s, prefix.len(), pred);
    let len = end - prefix.len();
    if len < min || len > max || !ends_at_boundary(s, end) || rest.is_empty() {
        return None;
    }
    Some(end)
}

fn github_pat(s: &str) -> Option<usize> {
    let start = "github_pat_".len();
    s.strip_prefix("github_pat_")?;
    let end = run(s, start, is_word);
    let len = end - start;
    ((36..=255).contains(&len) && ends_at_boundary(s, end)).then_some(end)
}

/// Composer's `gh[a-z]_[A-Za-z0-9_.-]+`, with a minimum suffix length so
/// short identifiers like `gh_a_foo` are not redacted. Also covers the
/// GitHub `ghp_`/`gho_`/`ghu_`/`ghr_`/`ghs_` families and stateless `ghs_`
/// JWT segments.
fn github_generic(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    if bytes.len() < 6 || bytes[0] != b'g' || bytes[1] != b'h' || !bytes[2].is_ascii_lowercase() || bytes[3] != b'_' {
        return None;
    }
    let start = 4;
    let end = trim_trailing_dots(s, start, run(s, start, |b| is_word(b) || b == b'.' || b == b'-'));
    let len = end - start;
    (len >= 20 && ends_at_boundary(s, end)).then_some(end)
}

fn openai_prefixed(s: &str) -> Option<usize> {
    for prefix in ["sk-proj-", "sk-svcacct-", "sk-service-", "sk-admin-"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            let start = prefix.len();
            let end = run(s, start, is_token);
            if end - start >= 20 && ends_at_boundary(s, end) && !rest.is_empty() {
                return Some(end);
            }
        }
    }
    None
}

fn openai_legacy(s: &str) -> Option<usize> {
    s.strip_prefix("sk-")?;
    let start = 3;
    let end = run(s, start, |b| b.is_ascii_alphanumeric());
    let token = &s[start..end];
    let marker = "T3BlbkFJ";
    let pos = token.find(marker)?;
    let before = &token[..pos];
    let after = &token[pos + marker.len()..];
    (before.len() >= 20 && after.len() >= 20 && ends_at_boundary(s, end)).then_some(end)
}

fn gitlab_pat(s: &str) -> Option<usize> {
    s.strip_prefix("glpat-")?;
    let start = "glpat-".len();
    let end = trim_trailing_dots(s, start, run(s, start, is_glpat));
    let token = &s[start..end];
    if !ends_at_boundary(s, end) || token.is_empty() {
        return None;
    }
    if !token.contains('.') {
        return ((20..=22).contains(&token.len()) && token.bytes().all(|b| is_token(b) || b == b'=')).then_some(end);
    }
    let (head, tail) = token.split_once('.')?;
    let head_ok = (27..=300).contains(&head.len()) && head.bytes().all(|b| is_token(b) || b == b'=');
    let tail_ok = !tail.is_empty()
        && tail
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.')
        && tail.split('.').all(|part| !part.is_empty())
        && tail.bytes().filter(|b| *b != b'.').count() >= 9;
    (head_ok && tail_ok).then_some(end)
}

fn gitlab_runner(s: &str) -> Option<usize> {
    s.strip_prefix("glrt-")?;
    let start = "glrt-".len();
    let end = trim_trailing_dots(s, start, run(s, start, is_glpat));
    let token = &s[start..end];
    if token.is_empty() || !ends_at_boundary(s, end) {
        return None;
    }
    if !token.contains('.') {
        return (token.len() == 20 && token.bytes().all(is_token)).then_some(end);
    }
    let (head, tail) = token.split_once('.')?;
    let bytes = head.as_bytes();
    let head_ok = bytes.len() >= 30
        && bytes.len() <= 303
        && bytes[0] == b't'
        && bytes[1].is_ascii_digit()
        && bytes[2] == b'_'
        && head.bytes().all(is_token);
    let tail_ok = !tail.is_empty()
        && tail
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.')
        && tail.split('.').all(|part| !part.is_empty())
        && tail.bytes().filter(|b| *b != b'.').count() >= 9;
    (head_ok && tail_ok).then_some(end)
}

fn gitlab_job(s: &str) -> Option<usize> {
    let rest = s.strip_prefix("glcbt-")?;
    let start = "glcbt-".len();
    let end = run(s, start, is_token);
    if !ends_at_boundary(s, end) || rest.is_empty() {
        return None;
    }
    let token = &s[start..end];
    let (head, tail) = token.split_once('_')?;
    ((1..=5).contains(&head.len())
        && head.bytes().all(|b| b.is_ascii_alphanumeric())
        && tail.len() == 20
        && tail.bytes().all(is_token))
    .then_some(end)
}

fn token_len(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    if bytes.first() == Some(&b's') {
        if let Some(end) = fixed_token(s, "sk-ant-", 1, usize::MAX, is_token) {
            return Some(end);
        }
        if let Some(end) = openai_prefixed(s) {
            return Some(end);
        }
        return openai_legacy(s);
    }
    if bytes.first() == Some(&b'g') && !bytes.starts_with(b"gl") {
        if let Some(end) = github_pat(s) {
            return Some(end);
        }
        return github_generic(s);
    }
    if bytes.first() == Some(&b't') {
        return fixed_token(s, "tap_", 1, usize::MAX, is_token);
    }
    if bytes.starts_with(b"mounch_") || bytes.starts_with(b"kalpin_") {
        let prefix = if bytes.starts_with(b"mounch_") {
            "mounch_"
        } else {
            "kalpin_"
        };
        return fixed_token(s, prefix, 16, usize::MAX, is_token);
    }
    if bytes.starts_with(b"glpat-") {
        return gitlab_pat(s);
    }
    if bytes.starts_with(b"glrt-") {
        return gitlab_runner(s);
    }
    if bytes.starts_with(b"glcbt-") {
        return gitlab_job(s);
    }
    let gitlab_fixed: [(&str, usize, BytePred); 8] = [
        ("gloas-", 64, is_token),
        ("gldt-", 20, is_token),
        ("glffct-", 20, is_token),
        ("glft-", 20, is_token),
        ("glimt-", 25, is_token),
        ("glagent-", 50, is_token),
        ("glptt-", 40, |b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        ("glsoat-", 20, is_token),
    ];
    for (prefix, len, pred) in gitlab_fixed {
        if bytes.starts_with(prefix.as_bytes()) {
            return fixed_token(s, prefix, len, len, pred);
        }
    }
    if bytes.starts_with(b"GR1348941") {
        return fixed_token(s, "GR1348941", 20, 20, is_token);
    }
    if bytes.starts_with(b"_gitlab_session=") {
        return fixed_token(s, "_gitlab_session=", 32, 32, |b| {
            b.is_ascii_lowercase() || b.is_ascii_digit()
        });
    }
    None
}

/// Replace every recognised token in `text` with [`MARKER`].
#[must_use]
pub fn scrub(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    let mut index = 0;
    while index < bytes.len() {
        if index >= last
            && (index == 0 || !is_word(bytes[index - 1]))
            && let Some(len) = token_len(&text[index..])
        {
            out.push_str(&text[last..index]);
            out.push_str(MARKER);
            index += len;
            last = index;
            continue;
        }
        index += text[index..].chars().next().map_or(1, char::len_utf8);
    }
    out.push_str(&text[last..]);
    out
}

fn scrub_field(field: &mut String) -> bool {
    let cleaned = scrub(field);
    if cleaned == *field {
        false
    } else {
        *field = cleaned;
        true
    }
}

/// Scrub every stored text field of a capture. Returns true when anything
/// changed, so loaded history can be rewritten once.
pub fn scrub_capture(capture: &mut Capture) -> bool {
    let mut changed = false;
    changed |= scrub_field(&mut capture.path);
    for (_, value) in &mut capture.request_headers {
        changed |= scrub_field(value);
    }
    changed |= scrub_field(&mut capture.request_body);
    if let Some(excerpt) = &mut capture.response_excerpt {
        changed |= scrub_field(excerpt);
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tok(prefix: &str, len: usize) -> String {
        format!("{prefix}{}", "a".repeat(len))
    }

    fn assert_redacted(input: &str, token: &str) {
        let out = scrub(input);
        assert!(!out.contains(token), "token leaked: {out}");
        assert!(out.contains(MARKER), "marker missing: {out}");
    }

    #[test]
    fn github_tokens_are_redacted() {
        for prefix in ["ghp_", "gho_", "ghu_", "ghr_", "ghs_"] {
            let token = tok(prefix, 36);
            assert_redacted(&format!("key=\"{token}\""), &token);
        }
        let fine = tok("github_pat_", 60);
        assert_redacted(&fine, &fine);
        let jwt = format!("{}.{}.{}", tok("ghs_", 16), "b".repeat(16), "c".repeat(16));
        assert_redacted(&jwt, &jwt);
        let generic = tok("ghz_", 26);
        assert_redacted(&generic, &generic);
    }

    #[test]
    fn gitlab_tokens_are_redacted() {
        let pat = tok("glpat-", 20);
        assert_redacted(&pat, &pat);
        let routable = format!("{}.01.abcdefghi", tok("glpat-", 27));
        assert_redacted(&routable, &routable);
        let oauth = tok("gloas-", 64);
        assert_redacted(&oauth, &oauth);
        let deploy = tok("gldt-", 20);
        assert_redacted(&deploy, &deploy);
        let job = format!("glcbt-1_{}", "a".repeat(20));
        assert_redacted(&job, &job);
        let trigger = format!("glptt-{}", "a".repeat(40));
        assert_redacted(&trigger, &trigger);
        let runner = tok("glrt-", 20);
        assert_redacted(&runner, &runner);
        let runner_routable = format!("glrt-t0_{}.01.abcdefghi", "a".repeat(27));
        assert_redacted(&runner_routable, &runner_routable);
        let registration = format!("GR1348941{}", "a".repeat(20));
        assert_redacted(&registration, &registration);
        let session = format!("_gitlab_session={}", "a".repeat(32));
        assert_redacted(&session, &session);
    }

    #[test]
    fn openai_and_custom_tokens_are_redacted() {
        let marker = "T3BlbkFJ";
        let legacy = format!("{}{}{}", tok("sk-", 20), marker, "b".repeat(20));
        assert_redacted(&legacy, &legacy);
        for prefix in ["sk-proj-", "sk-svcacct-", "sk-service-", "sk-admin-"] {
            let token = format!("{}{}{}", tok(prefix, 58), marker, "b".repeat(58));
            assert_redacted(&token, &token);
        }
        let kalpin = tok("kalpin_", 16);
        assert_redacted(&kalpin, &kalpin);
        let mounch = tok("mounch_", 64);
        assert_redacted(&mounch, &mounch);
        let anthropic = tok("sk-ant-oat01-", 12);
        assert_redacted(&anthropic, &anthropic);
        let tap = tok("tap_", 16);
        assert_redacted(&tap, &tap);
    }

    #[test]
    fn negative_domains_and_normal_text_survive() {
        let text = "commit 0123456789abcdef0123456789abcdef01234567 and a plain word";
        assert_eq!(scrub(text), text);
        assert_eq!(scrub("gh_a_short is not a token"), "gh_a_short is not a token");
        assert_eq!(scrub("glpat-short"), "glpat-short");
        assert_eq!(scrub("sk-abc"), "sk-abc");
        assert_eq!(
            scrub("TAB_ATELIER_API_URL=http://127.0.0.1:7900"),
            "TAB_ATELIER_API_URL=http://127.0.0.1:7900"
        );
        assert_eq!(scrub("my-variable and path/to/file"), "my-variable and path/to/file");
    }

    #[test]
    fn json_and_multiple_tokens_keep_their_surroundings() {
        let gh = tok("ghp_", 36);
        let mounch = tok("mounch_", 64);
        let input = format!(r#"{{"a":"{gh}","b":"{mounch}","c":1}}"#);
        let out = scrub(&input);
        assert!(!out.contains(&gh));
        assert!(!out.contains(&mounch));
        assert_eq!(out.matches(MARKER).count(), 2);
        assert!(out.contains(r#""a":"<redacted-credential>""#));
        assert!(out.ends_with(r#""c":1}"#));
    }
}
