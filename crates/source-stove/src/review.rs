// SPDX-License-Identifier: MPL-2.0

//! Built-in review prompts and the structured Catbus PR review method.

use std::fmt::Write as _;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::data::{PromptBudget, ReviewPrompt};

/// Maximum diff bytes sent to one Catbus review call.
pub const DIFF_CHUNK_BYTES: usize = 250_000;

const REVIEW_CONTRACT: &str = "\
## Response format

Write findings first, one per line:

```
- important | path/to/file:42 | what is wrong and what to do instead.
- pre_existing | path/to/file:17 | a defect that predates this diff.
- nit | path/to/file:9 | a minor but actionable point.
```

Continuation lines below a finding belong to that finding. Cite a line inside the diff
when possible; otherwise cite the exact file and line you verified.

After the findings, before the verdict, write the coverage manifest:

```
COVERAGE
- path/to/changed/file | clean
- path/to/another/file | findings
```

List every file in the request's \"Expected COVERAGE entries\" exactly once, in any order.
`clean` means every changed hunk was read and no defect was found; `findings` means at
least one finding is reported for it. Do not list a file that is not expected.

The final non-empty line is the verdict:

- `VERDICT: approve` when there is no blocking finding (`important` or `pre_existing`);
- `VERDICT: request changes` when at least one finding must be fixed before merge.

Do not tell a story. State findings with their evidence, not how you found them. Lead
with the finding, not a preamble or restating the request.
";

/// One structured review finding parsed from a Catbus answer.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct ReviewFinding {
    pub severity: String,
    pub location: String,
    pub text: String,
}

fn default_budgets() -> Vec<PromptBudget> {
    vec![
        PromptBudget {
            currency: "EUR".to_owned(),
            max_micros: 5_000_000,
        },
        PromptBudget {
            currency: "USD".to_owned(),
            max_micros: 5_000_000,
        },
    ]
}

/// One review prompt configured by a user.
#[must_use]
pub fn default_prompts() -> Vec<ReviewPrompt> {
    vec![
        ReviewPrompt {
            id: "mocking-bird".to_owned(),
            name: "Mocking bird (structured review)".to_owned(),
            description: "Full correctness, security, regression and test review.".to_owned(),
            prompt: concat!(
                "You are an exacting senior engineer reviewing a pull request before merge.\n\n",
                "Focus on behaviour-changing defects: wrong logic, broken edge cases, data loss, ",
                "security issues, secrets or customer data in fixtures, regressions, missing error ",
                "handling, and tests that would not catch the bug.\n\n",
                "Ignore formatting and style preferences. Flag duplicated behaviour that must stay ",
                "in sync and name the existing helper or module that should be reused. A finding ",
                "must include evidence from the diff and a concrete fix.\n\n",
                "Use `important` for bugs that must be fixed before merge, `pre_existing` for a ",
                "defect that predates this diff, and `nit` only for a minor actionable point."
            )
            .to_owned(),
            budgets: default_budgets(),
            allowed_tools: Vec::new(),
        },
        ReviewPrompt {
            id: "correctness".to_owned(),
            name: "Correctness and regressions".to_owned(),
            description: "Logic, edge cases, error paths, and behaviour regressions.".to_owned(),
            prompt: concat!(
                "Review this pull request for correctness. Trace the changed control flow, check ",
                "edge cases and error paths, and look for behaviour regressions on existing callers. ",
                "Report only concrete defects with file and line evidence and a suggested fix."
            )
            .to_owned(),
            budgets: default_budgets(),
            allowed_tools: Vec::new(),
        },
        ReviewPrompt {
            id: "security".to_owned(),
            name: "Security and data handling".to_owned(),
            description: "Auth, injection, secrets, permissions, and private data leaks.".to_owned(),
            prompt: concat!(
                "Review this pull request for security issues: authorization and authentication ",
                "checks, injection and escaping, secret handling, unsafe defaults, data exposure, ",
                "and personal or customer data leaking into fixtures, examples, tests or logs. ",
                "Report concrete findings with file and line evidence and a fix."
            )
            .to_owned(),
            budgets: default_budgets(),
            allowed_tools: Vec::new(),
        },
        ReviewPrompt {
            id: "tests".to_owned(),
            name: "Test coverage".to_owned(),
            description: "Missing regression tests and weak assertions.".to_owned(),
            prompt: concat!(
                "Review this pull request for test coverage. Identify behaviour that changed or was ",
                "added without a test or with an assertion that would not catch the bug. Report ",
                "missing tests and weak assertions with file and line evidence."
            )
            .to_owned(),
            budgets: default_budgets(),
            allowed_tools: Vec::new(),
        },
    ]
}

/// One contiguous slice of a unified diff sent to Catbus.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffChunk {
    pub files: Vec<String>,
    pub diff: String,
}

/// Parse a single `diff --git` section's changed path.
fn section_path(section: &str) -> Option<String> {
    let plus = section
        .lines()
        .find_map(|line| line.strip_prefix("+++ b/").map(str::trim));
    if let Some(path) = plus.filter(|path| !path.is_empty()) {
        return Some(path.to_owned());
    }
    let minus = section
        .lines()
        .find_map(|line| line.strip_prefix("--- a/").map(str::trim));
    if let Some(path) = minus.filter(|path| !path.is_empty()) {
        return Some(path.to_owned());
    }
    let header = section.lines().next()?;
    header
        .strip_prefix("diff --git a/")?
        .rsplit_once(" b/")
        .map(|(_, path)| path.trim().to_owned())
        .filter(|path| !path.is_empty())
}

/// Split a unified diff into chunks of at most `max_bytes`, keeping each file
/// section intact when possible.
#[must_use]
pub fn split_diff_chunks(diff: &str, max_bytes: usize) -> Vec<DiffChunk> {
    let mut sections: Vec<&str> = Vec::new();
    let mut start = None;
    let mut offset = 0_usize;
    for line in diff.split_inclusive('\n') {
        if line.starts_with("diff --git ") {
            if let Some(section_start) = start {
                sections.push(&diff[section_start..offset]);
            }
            start = Some(offset);
        }
        offset += line.len();
    }
    if let Some(section_start) = start {
        sections.push(&diff[section_start..]);
    }
    if sections.is_empty() {
        if diff.trim().is_empty() {
            return Vec::new();
        }
        return vec![DiffChunk {
            files: Vec::new(),
            diff: diff.to_owned(),
        }];
    }
    let mut chunks = Vec::new();
    let mut current_files = Vec::new();
    let mut current_diff = String::new();
    for section in sections {
        let section_len = section.len();
        if !current_diff.is_empty() && current_diff.len() + section_len > max_bytes {
            chunks.push(DiffChunk {
                files: std::mem::take(&mut current_files),
                diff: std::mem::take(&mut current_diff),
            });
        }
        if let Some(path) = section_path(section)
            && !current_files.contains(&path)
        {
            current_files.push(path);
        }
        current_diff.push_str(section);
    }
    if !current_diff.is_empty() {
        chunks.push(DiffChunk {
            files: current_files,
            diff: current_diff,
        });
    }
    chunks
}

/// Build the prompt for one chunk, including PR context and required coverage
/// and verdict contract.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn build_chunk_prompt(
    review_prompt: &str,
    title: &str,
    description: &str,
    chunk: &DiffChunk,
    missing_coverage: &[String],
    chunk_index: usize,
    chunk_total: usize,
    repository_root: &str,
) -> String {
    let mut prompt = review_prompt.trim().to_owned();
    prompt.push_str("\n\n");
    if chunk_total > 1 {
        let _ = writeln!(prompt, "Diff chunk {chunk_index} of {chunk_total}.");
    }
    if !repository_root.trim().is_empty() {
        prompt.push_str("Repository root: ");
        prompt.push_str(repository_root.trim());
        prompt.push('\n');
        prompt.push_str(
            "The pull request is checked out in that directory. Use relative paths or that path for \
             FileTree, Read, Grep and other repository tools. Never use / as the repository root.\n",
        );
    }
    if !title.trim().is_empty() {
        prompt.push_str("Title: ");
        prompt.push_str(title.trim());
        prompt.push('\n');
    }
    if !description.trim().is_empty() {
        prompt.push_str("Description:\n");
        prompt.push_str(description.trim());
        prompt.push('\n');
    }
    prompt.push_str("\nExpected COVERAGE entries:\n");
    if chunk.files.is_empty() {
        prompt.push_str("- changed files in the diff below\n");
    } else {
        for file in &chunk.files {
            prompt.push_str("- ");
            prompt.push_str(file);
            prompt.push('\n');
        }
    }
    if !missing_coverage.is_empty() {
        prompt.push_str("\nPrevious answer omitted these expected COVERAGE entries: ");
        prompt.push_str(&missing_coverage.join(", "));
        prompt.push_str(". Include every entry this time.\n");
    }
    prompt.push('\n');
    prompt.push_str(REVIEW_CONTRACT);
    prompt.push_str("\n## Diff\n```diff\n");
    prompt.push_str(chunk.diff.trim_end());
    prompt.push_str("\n```\n");
    prompt
}

/// Parse structured findings from a Catbus review answer.
#[must_use]
pub fn parse_findings(answer: &str) -> Vec<ReviewFinding> {
    let mut findings: Vec<ReviewFinding> = Vec::new();
    for line in answer.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("- ") else {
            if let Some(last) = findings.last_mut()
                && !trimmed.is_empty()
                && !trimmed.starts_with("COVERAGE")
                && !trimmed.to_ascii_uppercase().starts_with("VERDICT:")
            {
                if !last.text.is_empty() {
                    last.text.push(' ');
                }
                last.text.push_str(trimmed);
            }
            continue;
        };
        let parts = rest.splitn(3, '|').map(str::trim).collect::<Vec<_>>();
        if parts.len() < 3 {
            continue;
        }
        let severity = parts[0].split_whitespace().next().unwrap_or("").to_ascii_lowercase();
        if !matches!(severity.as_str(), "important" | "pre_existing" | "nit") {
            continue;
        }
        findings.push(ReviewFinding {
            severity,
            location: parts[1].to_owned(),
            text: parts[2].to_owned(),
        });
    }
    findings
}

/// Parse `COVERAGE` manifest lines into `(path, state)` pairs.
#[must_use]
pub fn parse_coverage(answer: &str) -> Vec<(String, String)> {
    let mut entries = Vec::new();
    let mut in_coverage = false;
    for line in answer.lines() {
        let trimmed = line.trim();
        if trimmed.eq_ignore_ascii_case("COVERAGE") {
            in_coverage = true;
            continue;
        }
        if in_coverage && trimmed.to_ascii_uppercase().starts_with("VERDICT:") {
            break;
        }
        if !in_coverage {
            continue;
        }
        let Some(rest) = trimmed.strip_prefix("- ") else {
            if !trimmed.is_empty() {
                in_coverage = false;
            }
            continue;
        };
        let Some((path, state)) = rest.split_once('|') else {
            continue;
        };
        let path = path.trim();
        if !path.is_empty() {
            entries.push((path.to_owned(), state.trim().to_ascii_lowercase()));
        }
    }
    entries
}

/// Return files expected in coverage but absent from the answer.
#[must_use]
pub fn missing_coverage(answer: &str, expected: &[String]) -> Vec<String> {
    let covered = parse_coverage(answer)
        .into_iter()
        .map(|(path, _)| path)
        .collect::<Vec<_>>();
    expected
        .iter()
        .filter(|file| !covered.iter().any(|path| path == *file))
        .cloned()
        .collect()
}

/// Parse the final verdict line from a Catbus answer.
#[must_use]
pub fn parse_verdict(answer: &str) -> &'static str {
    let mut verdict = "unknown";
    for line in answer.lines() {
        let trimmed = line.trim();
        let upper = trimmed.to_ascii_uppercase();
        if !upper.starts_with("VERDICT:") {
            continue;
        }
        let value = trimmed[8..].trim().to_ascii_lowercase();
        if value.contains("request changes") || value.contains("request_changes") {
            verdict = "request changes";
        } else if value.contains("approve") {
            verdict = "approve";
        }
    }
    verdict
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_diff_and_parses_findings_coverage_and_verdict() {
        let diff = "diff --git a/a.php b/a.php\n--- a/a.php\n+++ b/a.php\n@@ -1 +1 @@\n-old\n+new\n";
        let chunks = split_diff_chunks(diff, DIFF_CHUNK_BYTES);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].files, vec!["a.php"]);
        let answer =
            "- important | a.php:1 | fix it\ncontinuation\n\nCOVERAGE\n- a.php | findings\n\nVERDICT: request changes";
        let findings = parse_findings(answer);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].severity, "important");
        assert_eq!(findings[0].location, "a.php:1");
        assert!(findings[0].text.contains("continuation"));
        assert_eq!(
            parse_coverage(answer),
            vec![("a.php".to_owned(), "findings".to_owned())]
        );
        assert_eq!(parse_verdict(answer), "request changes");
        assert!(missing_coverage(answer, &["a.php".to_owned()]).is_empty());
    }
}
