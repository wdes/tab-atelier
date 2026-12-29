// SPDX-License-Identifier: MPL-2.0

//! System-defined workflows: declarations, PHP execution harness, and
//! workflow-to-workflow composition helpers.
//!
//! A workflow declares inputs, outputs and (optionally) steps that call other
//! workflows. Script-backed steps are embedded PHP files executed by `phpr`
//! from php-rust first, then `php`, or the binary named by
//! `SOURCE_STOVE_PHP_BIN`. Scripts write their structured outputs as JSON to
//! `argv[2]` / `SOURCE_STOVE_OUTPUT_FILE`.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::data::{AiConnector, WorkflowStepResult, WorkflowTargetStatus};
use crate::review;
use crate::util::{now_unix, random_hex, write_private_atomic};

/// Description of one workflow input rendered by the UI.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, JsonSchema)]
pub struct WorkflowInputDescriptor {
    pub name: &'static str,
    pub label: &'static str,
    /// `text` or `textarea`.
    pub kind: &'static str,
    pub required: bool,
    pub placeholder: &'static str,
    pub help: &'static str,
}

/// Description of one structured workflow output.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, JsonSchema)]
pub struct WorkflowOutputDescriptor {
    pub name: &'static str,
    pub label: &'static str,
    /// `text`, `boolean`, `number` or `json`.
    pub kind: &'static str,
    pub description: &'static str,
}

/// One workflow-to-workflow call inside a composite workflow.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, JsonSchema)]
pub struct WorkflowStepDefinition {
    pub id: &'static str,
    pub workflow_id: &'static str,
    pub inputs: &'static [WorkflowInputBinding],
}

/// Maps a child workflow input to a template resolved against the caller's
/// context (`{{ inputs.title }}`, `{{ steps.update.outputs.diff }}`).
#[derive(Debug, Clone, Serialize, PartialEq, Eq, JsonSchema)]
pub struct WorkflowInputBinding {
    pub name: &'static str,
    pub template: &'static str,
}

/// Maps a composite workflow output to a template resolved after all steps ran.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, JsonSchema)]
pub struct WorkflowOutputBinding {
    pub name: &'static str,
    pub template: &'static str,
}

/// Public workflow metadata exposed by `GET /api/workflows`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, JsonSchema)]
pub struct WorkflowDescriptor {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub language: &'static str,
    /// `script` PHP script, `workflow` composite, `approval` user gate, or
    /// `ai` AI connector action.
    pub kind: &'static str,
    pub script_name: Option<&'static str>,
    pub providers: &'static [&'static str],
    /// Whether this workflow writes a branch/commit/PR to the remote provider
    /// and therefore needs token write scopes checked before running.
    pub writes_repository: bool,
    pub inputs: &'static [WorkflowInputDescriptor],
    pub outputs: &'static [WorkflowOutputDescriptor],
    pub steps: &'static [WorkflowStepDefinition],
    pub output_bindings: &'static [WorkflowOutputBinding],
}

/// How a workflow is implemented.
pub enum WorkflowKind {
    Script {
        script_name: &'static str,
        script: &'static str,
    },
    Composite {
        steps: &'static [WorkflowStepDefinition],
        outputs: &'static [WorkflowOutputBinding],
    },
    Approval,
    CatbusReview,
    InternalPrReview,
}

/// A built-in workflow definition.
pub struct SystemWorkflow {
    pub descriptor: WorkflowDescriptor,
    pub kind: WorkflowKind,
}

const NO_INPUTS: &[WorkflowInputDescriptor] = &[];
const NO_STEPS: &[WorkflowStepDefinition] = &[];
const NO_BINDINGS: &[WorkflowOutputBinding] = &[];

const UPDATE_OUTPUTS: &[WorkflowOutputDescriptor] = &[
    WorkflowOutputDescriptor {
        name: "diff",
        label: "Unified diff",
        kind: "text",
        description: "Unified diff of all workflow files that need updating; empty when nothing changed.",
    },
    WorkflowOutputDescriptor {
        name: "files",
        label: "Changed files",
        kind: "json",
        description: "Array of repository-relative workflow file paths touched by the diff.",
    },
    WorkflowOutputDescriptor {
        name: "changes",
        label: "Action changes",
        kind: "json",
        description: "Array of `file: owner/action@old -> new` change descriptions.",
    },
    WorkflowOutputDescriptor {
        name: "has_changes",
        label: "Has changes",
        kind: "boolean",
        description: "True when the diff is non-empty.",
    },
];

const PROVIDERS_ALL: &[&str] = &["github", "gitlab", "gitea"];

const APPROVAL_INPUTS: &[WorkflowInputDescriptor] = &[
    WorkflowInputDescriptor {
        name: "title",
        label: "Approval title",
        kind: "text",
        required: true,
        placeholder: "Review diff before opening a pull request",
        help: "Short heading shown in the approvals inbox.",
    },
    WorkflowInputDescriptor {
        name: "description",
        label: "Approval description",
        kind: "textarea",
        required: false,
        placeholder: "Extra context for the approver",
        help: "Optional details shown under the approval title.",
    },
    WorkflowInputDescriptor {
        name: "diff",
        label: "Diff to review",
        kind: "textarea",
        required: false,
        placeholder: "Unified diff",
        help: "Unified diff rendered for the approver. Composites skip approval when this is empty.",
    },
    WorkflowInputDescriptor {
        name: "review",
        label: "AI review",
        kind: "textarea",
        required: false,
        placeholder: "Review text from the AI connector",
        help: "Optional review text shown beside the diff.",
    },
    WorkflowInputDescriptor {
        name: "verdict",
        label: "AI review verdict",
        kind: "text",
        required: false,
        placeholder: "clean, with findings or unavailable",
        help: "Optional short verdict badge shown in the approvals inbox.",
    },
    WorkflowInputDescriptor {
        name: "note",
        label: "Review note",
        kind: "text",
        required: false,
        placeholder: "Configuration or review note",
        help: "Optional note explaining skipped or unavailable AI review.",
    },
];

const APPROVAL_OUTPUTS: &[WorkflowOutputDescriptor] = &[
    WorkflowOutputDescriptor {
        name: "approved",
        label: "Approved",
        kind: "boolean",
        description: "True after the user approves the pending request.",
    },
    WorkflowOutputDescriptor {
        name: "decision",
        label: "Decision",
        kind: "text",
        description: "approved, skipped or refused.",
    },
];

const CATBUS_REVIEW_INPUTS: &[WorkflowInputDescriptor] = &[
    WorkflowInputDescriptor {
        name: "review_prompt",
        label: "Review prompt",
        kind: "textarea",
        required: false,
        placeholder: "Leave blank for the built-in diff review checklist",
        help: "Task instructions for this review action. Leave blank to use the built-in diff review checklist.",
    },
    WorkflowInputDescriptor {
        name: "diff",
        label: "Diff to review",
        kind: "textarea",
        required: false,
        placeholder: "Unified diff",
        help: "Unified diff passed to the Catbus reviewer. Empty diffs are skipped.",
    },
    WorkflowInputDescriptor {
        name: "title",
        label: "Context title",
        kind: "text",
        required: false,
        placeholder: "Update GitHub Actions and open PR",
        help: "Optional title included in the review prompt.",
    },
    WorkflowInputDescriptor {
        name: "description",
        label: "Context description",
        kind: "textarea",
        required: false,
        placeholder: "What this change does",
        help: "Optional context included in the review prompt.",
    },
];

const CATBUS_REVIEW_OUTPUTS: &[WorkflowOutputDescriptor] = &[
    WorkflowOutputDescriptor {
        name: "review",
        label: "AI review",
        kind: "text",
        description: "Full review text produced by the Catbus agent.",
    },
    WorkflowOutputDescriptor {
        name: "verdict",
        label: "Verdict",
        kind: "text",
        description: "clean, with findings, unavailable or unknown.",
    },
    WorkflowOutputDescriptor {
        name: "clean",
        label: "Clean",
        kind: "boolean",
        description: "True only when the review ends with VERDICT: clean.",
    },
    WorkflowOutputDescriptor {
        name: "note",
        label: "Note",
        kind: "text",
        description: "Configuration or skip note when no review was produced.",
    },
];

const INTERNAL_REVIEW_INPUTS: &[WorkflowInputDescriptor] = &[
    WorkflowInputDescriptor {
        name: "review_prompt",
        label: "Review prompt",
        kind: "textarea",
        required: false,
        placeholder: "Prompt selected for an internal PR review",
        help: "Prompt instructions selected on the pull request page.",
    },
    WorkflowInputDescriptor {
        name: "prompt_id",
        label: "Prompt id",
        kind: "text",
        required: false,
        placeholder: "mocking-bird",
        help: "Identifier of the selected saved review prompt.",
    },
    WorkflowInputDescriptor {
        name: "prompt_name",
        label: "Prompt name",
        kind: "text",
        required: false,
        placeholder: "Mocking bird (structured review)",
        help: "Display name of the selected review prompt.",
    },
    WorkflowInputDescriptor {
        name: "pull_request_number",
        label: "Pull request number",
        kind: "text",
        required: true,
        placeholder: "1523",
        help: "Pull request this internal review belongs to.",
    },
    WorkflowInputDescriptor {
        name: "title",
        label: "Pull request title",
        kind: "text",
        required: false,
        placeholder: "Fix widget",
        help: "Title included in the review context.",
    },
    WorkflowInputDescriptor {
        name: "description",
        label: "Pull request description",
        kind: "textarea",
        required: false,
        placeholder: "What this change does",
        help: "Description included in the review context.",
    },
    WorkflowInputDescriptor {
        name: "diff",
        label: "Pull request diff",
        kind: "textarea",
        required: false,
        placeholder: "Unified diff",
        help: "Combined unified diff of changed pull request files.",
    },
    WorkflowInputDescriptor {
        name: "max_budgets",
        label: "Maximum budgets",
        kind: "text",
        required: false,
        placeholder: "{\"EUR\":5.0}",
        help: "JSON map of currency to maximum spend for the selected prompt.",
    },
    WorkflowInputDescriptor {
        name: "allowed_tools",
        label: "Allowed tools",
        kind: "text",
        required: false,
        placeholder: "[\"Read\"]",
        help: "JSON array of Catbus tools for the selected prompt; overrides connector tools.",
    },
    WorkflowInputDescriptor {
        name: "head_sha",
        label: "Head commit",
        kind: "text",
        required: false,
        placeholder: "abc123",
        help: "Pull request head commit SHA used when preparing the local checkout.",
    },
];

const INTERNAL_REVIEW_OUTPUTS: &[WorkflowOutputDescriptor] = &[
    WorkflowOutputDescriptor {
        name: "review",
        label: "Internal review",
        kind: "text",
        description: "Internal review text produced by the Catbus agent.",
    },
    WorkflowOutputDescriptor {
        name: "verdict",
        label: "Verdict",
        kind: "text",
        description: "approve, request changes, unavailable or unknown.",
    },
    WorkflowOutputDescriptor {
        name: "clean",
        label: "Clean",
        kind: "boolean",
        description: "True when every chunk approved with no blocking finding.",
    },
    WorkflowOutputDescriptor {
        name: "findings",
        label: "Findings",
        kind: "json",
        description: "Structured findings parsed from the review.",
    },
    WorkflowOutputDescriptor {
        name: "input_tokens",
        label: "Input tokens",
        kind: "number",
        description: "Input tokens consumed by the run.",
    },
    WorkflowOutputDescriptor {
        name: "output_tokens",
        label: "Output tokens",
        kind: "number",
        description: "Output tokens produced by the run.",
    },
    WorkflowOutputDescriptor {
        name: "note",
        label: "Note",
        kind: "text",
        description: "Configuration or skip note when no review was produced.",
    },
];

const COMPOSITE_STEPS: &[WorkflowStepDefinition] = &[
    WorkflowStepDefinition {
        id: "update",
        workflow_id: "update-gh-actions",
        inputs: &[],
    },
    WorkflowStepDefinition {
        id: "review",
        workflow_id: "catbus-review",
        inputs: &[
            WorkflowInputBinding {
                name: "diff",
                template: "{{ steps.update.outputs.diff }}",
            },
            WorkflowInputBinding {
                name: "title",
                template: "{{ inputs.title }}",
            },
            WorkflowInputBinding {
                name: "description",
                template: "{{ inputs.description }}",
            },
        ],
    },
    WorkflowStepDefinition {
        id: "approval",
        workflow_id: "request-approval",
        inputs: &[
            WorkflowInputBinding {
                name: "title",
                template: "{{ inputs.title }}",
            },
            WorkflowInputBinding {
                name: "description",
                template: "{{ inputs.description }}",
            },
            WorkflowInputBinding {
                name: "diff",
                template: "{{ steps.update.outputs.diff }}",
            },
            WorkflowInputBinding {
                name: "review",
                template: "{{ steps.review.outputs.review }}",
            },
            WorkflowInputBinding {
                name: "verdict",
                template: "{{ steps.review.outputs.verdict }}",
            },
            WorkflowInputBinding {
                name: "note",
                template: "{{ steps.review.outputs.note }}",
            },
        ],
    },
    WorkflowStepDefinition {
        id: "open_pr",
        workflow_id: "open-pr",
        inputs: &[
            WorkflowInputBinding {
                name: "diff",
                template: "{{ steps.update.outputs.diff }}",
            },
            WorkflowInputBinding {
                name: "title",
                template: "{{ inputs.title }}",
            },
            WorkflowInputBinding {
                name: "description",
                template: "{{ inputs.description }}",
            },
        ],
    },
];

const COMPOSITE_OUTPUTS: &[WorkflowOutputBinding] = &[
    WorkflowOutputBinding {
        name: "url",
        template: "{{ steps.open_pr.outputs.url }}",
    },
    WorkflowOutputBinding {
        name: "number",
        template: "{{ steps.open_pr.outputs.number }}",
    },
    WorkflowOutputBinding {
        name: "branch",
        template: "{{ steps.open_pr.outputs.branch }}",
    },
    WorkflowOutputBinding {
        name: "skipped",
        template: "{{ steps.open_pr.outputs.skipped }}",
    },
    WorkflowOutputBinding {
        name: "diff",
        template: "{{ steps.update.outputs.diff }}",
    },
    WorkflowOutputBinding {
        name: "review",
        template: "{{ steps.review.outputs.review }}",
    },
    WorkflowOutputBinding {
        name: "review_verdict",
        template: "{{ steps.review.outputs.verdict }}",
    },
    WorkflowOutputBinding {
        name: "review_note",
        template: "{{ steps.review.outputs.note }}",
    },
];

static SYSTEM_WORKFLOWS: &[SystemWorkflow] = &[
    SystemWorkflow {
        descriptor: WorkflowDescriptor {
            id: "update-gh-actions-pr",
            name: "Update GitHub Actions and open PR",
            description: "Run the GitHub Actions updater to generate a diff, optionally review it with the configured Catbus AI connector, wait for user approval, then call the open-pr workflow to open a pull request with that diff.",
            language: "php",
            kind: "workflow",
            script_name: None,
            providers: &["github"],
            writes_repository: true,
            inputs: &[
                WorkflowInputDescriptor {
                    name: "title",
                    label: "Pull request title",
                    kind: "text",
                    required: true,
                    placeholder: "chore(actions): update GitHub Actions",
                    help: "Title used for the pull request opened with the generated diff.",
                },
                WorkflowInputDescriptor {
                    name: "description",
                    label: "Pull request description",
                    kind: "textarea",
                    required: true,
                    placeholder: "Updates GitHub Actions references to their latest releases.",
                    help: "Body used for the pull request opened with the generated diff.",
                },
            ],
            outputs: &[
                WorkflowOutputDescriptor {
                    name: "url",
                    label: "Pull request URL",
                    kind: "text",
                    description: "Web URL of the opened pull request, or null when the diff was empty.",
                },
                WorkflowOutputDescriptor {
                    name: "number",
                    label: "Pull request number",
                    kind: "number",
                    description: "Pull request number, or null when the diff was empty.",
                },
                WorkflowOutputDescriptor {
                    name: "branch",
                    label: "Branch",
                    kind: "text",
                    description: "Branch created for the pull request, or null when the diff was empty.",
                },
                WorkflowOutputDescriptor {
                    name: "skipped",
                    label: "Skipped",
                    kind: "boolean",
                    description: "True when there were no workflow changes to open a pull request for.",
                },
                WorkflowOutputDescriptor {
                    name: "diff",
                    label: "Unified diff",
                    kind: "text",
                    description: "The diff generated by the update workflow.",
                },
                WorkflowOutputDescriptor {
                    name: "review",
                    label: "AI review",
                    kind: "text",
                    description: "Review text from the Catbus agent, or empty when skipped.",
                },
                WorkflowOutputDescriptor {
                    name: "review_verdict",
                    label: "AI review verdict",
                    kind: "text",
                    description: "clean, with findings, unavailable or unknown.",
                },
                WorkflowOutputDescriptor {
                    name: "review_note",
                    label: "AI review note",
                    kind: "text",
                    description: "Note shown when the AI review was skipped.",
                },
            ],
            steps: COMPOSITE_STEPS,
            output_bindings: COMPOSITE_OUTPUTS,
        },
        kind: WorkflowKind::Composite {
            steps: COMPOSITE_STEPS,
            outputs: COMPOSITE_OUTPUTS,
        },
    },
    SystemWorkflow {
        descriptor: WorkflowDescriptor {
            id: "update-gh-actions",
            name: "Update GitHub Actions to latest",
            description: "Inspect .github/workflows YAML files and produce a unified diff updating each uses: owner/action@ref to the action repository's latest release tag. Does not commit anything.",
            language: "php",
            kind: "script",
            script_name: Some("update-github-actions.php"),
            providers: &["github"],
            writes_repository: false,
            inputs: NO_INPUTS,
            outputs: UPDATE_OUTPUTS,
            steps: NO_STEPS,
            output_bindings: NO_BINDINGS,
        },
        kind: WorkflowKind::Script {
            script_name: "update-github-actions.php",
            script: concat!(
                include_str!("../scripts/actions/update-github-actions.php"),
                include_str!("../scripts/actions/provider_errors.inc"),
            ),
        },
    },
    SystemWorkflow {
        descriptor: WorkflowDescriptor {
            id: "open-pr",
            name: "Open PR/MR from diff",
            description: "Apply a unified diff on a new branch and open a pull request (GitHub/Gitea) or merge request (GitLab) with the supplied title and description.",
            language: "php",
            kind: "script",
            script_name: Some("open-pr.php"),
            providers: &["github", "gitlab", "gitea"],
            writes_repository: true,
            inputs: &[
                WorkflowInputDescriptor {
                    name: "diff",
                    label: "Unified diff",
                    kind: "textarea",
                    required: true,
                    placeholder: "diff --git a/.github/workflows/ci.yml b/.github/workflows/ci.yml",
                    help: "Unified diff to apply. Usually produced by the update-gh-actions workflow.",
                },
                WorkflowInputDescriptor {
                    name: "title",
                    label: "Pull request title",
                    kind: "text",
                    required: true,
                    placeholder: "chore(actions): update GitHub Actions",
                    help: "Title of the pull request or merge request.",
                },
                WorkflowInputDescriptor {
                    name: "description",
                    label: "Pull request description",
                    kind: "textarea",
                    required: true,
                    placeholder: "Updates GitHub Actions references to their latest releases.",
                    help: "Body of the pull request or merge request.",
                },
                WorkflowInputDescriptor {
                    name: "branch",
                    label: "Branch name (optional)",
                    kind: "text",
                    required: false,
                    placeholder: "source-stove/update-actions",
                    help: "Optional new branch name; auto-generated from the diff when empty.",
                },
            ],
            outputs: &[
                WorkflowOutputDescriptor {
                    name: "url",
                    label: "Pull request URL",
                    kind: "text",
                    description: "Web URL of the opened pull request or merge request.",
                },
                WorkflowOutputDescriptor {
                    name: "number",
                    label: "Pull request number",
                    kind: "number",
                    description: "Pull request number or merge request IID.",
                },
                WorkflowOutputDescriptor {
                    name: "branch",
                    label: "Branch",
                    kind: "text",
                    description: "Branch created for the changes.",
                },
                WorkflowOutputDescriptor {
                    name: "files",
                    label: "Changed files",
                    kind: "json",
                    description: "Array of repository-relative file paths changed by the diff.",
                },
                WorkflowOutputDescriptor {
                    name: "skipped",
                    label: "Skipped",
                    kind: "boolean",
                    description: "True when the diff was empty and no pull request was opened.",
                },
            ],
            steps: NO_STEPS,
            output_bindings: NO_BINDINGS,
        },
        kind: WorkflowKind::Script {
            script_name: "open-pr.php",
            script: concat!(
                include_str!("../scripts/actions/open-pr.php"),
                include_str!("../scripts/actions/provider_errors.inc"),
            ),
        },
    },
    SystemWorkflow {
        descriptor: WorkflowDescriptor {
            id: "validate-yaml",
            name: "Validate YAML file or text",
            description: "Validate a repository YAML file (file_path input) or pasted YAML text (yaml_text input). Exactly one of the two inputs must be provided.",
            language: "php",
            kind: "script",
            script_name: Some("validate-yaml.php"),
            providers: &["github", "gitlab", "gitea"],
            writes_repository: false,
            inputs: &[
                WorkflowInputDescriptor {
                    name: "file_path",
                    label: "Repository YAML file path",
                    kind: "text",
                    required: false,
                    placeholder: ".github/workflows/ci.yml",
                    help: "Relative path in the repository. Leave empty when validating pasted text.",
                },
                WorkflowInputDescriptor {
                    name: "yaml_text",
                    label: "YAML text",
                    kind: "textarea",
                    required: false,
                    placeholder: "name: CI\non: push",
                    help: "Inline YAML to validate. Leave empty when validating a repository file.",
                },
            ],
            outputs: &[
                WorkflowOutputDescriptor {
                    name: "valid",
                    label: "Valid",
                    kind: "boolean",
                    description: "True when the YAML document parsed successfully.",
                },
                WorkflowOutputDescriptor {
                    name: "label",
                    label: "Validated source",
                    kind: "text",
                    description: "The repository file path or `inline YAML text`.",
                },
                WorkflowOutputDescriptor {
                    name: "lines",
                    label: "Content lines",
                    kind: "number",
                    description: "Number of non-empty YAML content lines.",
                },
                WorkflowOutputDescriptor {
                    name: "error",
                    label: "Validation error",
                    kind: "text",
                    description: "Error message when the YAML is invalid; null when valid.",
                },
            ],
            steps: NO_STEPS,
            output_bindings: NO_BINDINGS,
        },
        kind: WorkflowKind::Script {
            script_name: "validate-yaml.php",
            script: concat!(
                include_str!("../scripts/actions/validate-yaml.php"),
                include_str!("../scripts/actions/provider_errors.inc"),
            ),
        },
    },
    SystemWorkflow {
        descriptor: WorkflowDescriptor {
            id: "request-approval",
            name: "Request user approval",
            description: "Pause the workflow and list the target in the approvals inbox. Approving resumes the workflow; refusing stops it. Empty diffs are skipped automatically inside composites.",
            language: "user",
            kind: "approval",
            script_name: None,
            providers: PROVIDERS_ALL,
            writes_repository: false,
            inputs: APPROVAL_INPUTS,
            outputs: APPROVAL_OUTPUTS,
            steps: NO_STEPS,
            output_bindings: NO_BINDINGS,
        },
        kind: WorkflowKind::Approval,
    },
    SystemWorkflow {
        descriptor: WorkflowDescriptor {
            id: "catbus-review",
            name: "AI review with Catbus agent",
            description: "Send a diff to a Catbus agent configured in Settings and return its review and verdict. Skipped with a clear note when no AI connector is configured.",
            language: "catbus",
            kind: "ai",
            script_name: None,
            providers: PROVIDERS_ALL,
            writes_repository: false,
            inputs: CATBUS_REVIEW_INPUTS,
            outputs: CATBUS_REVIEW_OUTPUTS,
            steps: NO_STEPS,
            output_bindings: NO_BINDINGS,
        },
        kind: WorkflowKind::CatbusReview,
    },
    SystemWorkflow {
        descriptor: WorkflowDescriptor {
            id: "internal-pr-review",
            name: "Internal pull request review",
            description: "Run an internal Catbus review of a pull request with a selected prompt. The review is stored in Source Stove and never posted to the provider.",
            language: "catbus",
            kind: "ai",
            script_name: None,
            providers: PROVIDERS_ALL,
            writes_repository: false,
            inputs: INTERNAL_REVIEW_INPUTS,
            outputs: INTERNAL_REVIEW_OUTPUTS,
            steps: NO_STEPS,
            output_bindings: NO_BINDINGS,
        },
        kind: WorkflowKind::InternalPrReview,
    },
];

/// Return descriptors for every system-defined workflow.
#[must_use]
pub fn descriptors() -> Vec<WorkflowDescriptor> {
    SYSTEM_WORKFLOWS
        .iter()
        .map(|workflow| workflow.descriptor.clone())
        .collect()
}

/// Find a system-defined workflow by its slug.
#[must_use]
pub fn find(id: &str) -> Option<&'static SystemWorkflow> {
    SYSTEM_WORKFLOWS.iter().find(|workflow| workflow.descriptor.id == id)
}

impl SystemWorkflow {
    /// Whether this workflow can run against repositories from `provider`.
    #[must_use]
    pub fn supports_provider(&self, provider: &str) -> bool {
        self.descriptor.providers.contains(&provider)
    }

    /// Embedded PHP source for script workflows.
    #[must_use]
    pub const fn script_source(&self) -> Option<&'static str> {
        match &self.kind {
            WorkflowKind::Script { script, .. } => Some(script),
            WorkflowKind::Composite { .. }
            | WorkflowKind::Approval
            | WorkflowKind::CatbusReview
            | WorkflowKind::InternalPrReview => None,
        }
    }
}

/// JSON context passed to a script workflow.
#[derive(Debug, Clone, Serialize)]
pub struct WorkflowContext<'a> {
    pub workflow: WorkflowInfo<'a>,
    pub run_id: &'a str,
    pub repository: WorkflowRepository<'a>,
    pub inputs: &'a BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorkflowInfo<'a> {
    pub id: &'a str,
    pub name: &'a str,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorkflowRepository<'a> {
    pub id: &'a str,
    pub path: &'a str,
    pub name: &'a str,
    pub provider: &'a str,
    pub external_id: &'a str,
    pub default_branch: Option<&'a str>,
    pub web_url: &'a str,
    pub source: WorkflowSource<'a>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorkflowSource<'a> {
    pub id: &'a str,
    pub label: &'a str,
    pub provider: &'a str,
    pub base_url: &'a str,
    pub api_base_url: String,
    pub actions_api_base_url: String,
    pub username: &'a str,
    pub token: &'a str,
}

/// Outbound HTTP call recorded by a PHP workflow script.
#[derive(Debug, Clone, Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct ScriptAuditRecord {
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub method: String,
    #[serde(default)]
    pub route: String,
    #[serde(default)]
    pub status: Option<u16>,
    #[serde(default)]
    pub outcome: String,
    #[serde(default)]
    pub error: Option<String>,
}

/// Result of one script process plus its structured outputs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptRunResult {
    pub runtime: String,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub success: bool,
    pub outputs: Value,
    pub outbound: Vec<ScriptAuditRecord>,
}

/// Execute a script workflow with a private JSON context file and output file.
///
/// # Errors
///
/// Returns an error when the temporary files cannot be written, no PHP runtime
/// can be started, or a successful script wrote invalid JSON outputs.
pub fn run_script_workflow(
    workflow: &SystemWorkflow,
    script: &'static str,
    context: &WorkflowContext<'_>,
) -> Result<ScriptRunResult, String> {
    let temp_root = std::env::temp_dir();
    let dir = temp_root.join(format!(
        "source-stove-workflow-{}-{}",
        std::process::id(),
        random_hex(8)?
    ));
    fs::create_dir_all(&dir).map_err(|error| format!("create workflow temp dir {}: {error}", dir.display()))?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
        .map_err(|error| format!("restrict workflow temp dir: {error}"))?;

    let script_path = dir.join("workflow.php");
    let context_path = dir.join("context.json");
    let output_path = dir.join("outputs.json");
    let audit_path = dir.join("audit.jsonl");
    let audit_provider = context.repository.source.provider;
    let result = (|| {
        write_private_atomic(&script_path, script.as_bytes())?;
        let rendered = serde_json::to_vec(context).map_err(|error| format!("serialize workflow context: {error}"))?;
        write_private_atomic(&context_path, &rendered)?;
        let mut result = run_php(
            &dir,
            &script_path,
            &context_path,
            &output_path,
            &audit_path,
            audit_provider,
        )?;
        result.outputs = read_outputs(&output_path, result.success, workflow.descriptor.id)?;
        result.outbound = read_script_audit(&audit_path);
        Ok(result)
    })();
    let _ = fs::remove_dir_all(&dir);
    result
}

fn read_script_audit(path: &Path) -> Vec<ScriptAuditRecord> {
    let Ok(contents) = fs::read_to_string(path) else {
        return Vec::new();
    };
    contents
        .lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str::<ScriptAuditRecord>(line).ok())
        .collect()
}

fn read_outputs(path: &Path, success: bool, workflow_id: &str) -> Result<Value, String> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Ok(Value::Object(Map::new()));
        }
        Err(error) => return Err(format!("read workflow outputs JSON: {error}")),
    };
    if text.trim().is_empty() {
        return Ok(Value::Object(Map::new()));
    }
    match serde_json::from_str::<Value>(&text) {
        Ok(value @ Value::Object(_)) => Ok(value),
        Ok(_) => Err(format!("workflow `{workflow_id}` outputs must be a JSON object")),
        Err(error) if success => Err(format!("workflow `{workflow_id}` wrote invalid outputs JSON: {error}")),
        Err(_) => Ok(Value::Object(Map::new())),
    }
}

fn php_binaries() -> Vec<String> {
    if let Ok(binary) = std::env::var("SOURCE_STOVE_PHP_BIN")
        && !binary.trim().is_empty()
    {
        return vec![binary];
    }
    vec!["phpr".to_owned(), "php".to_owned()]
}

fn is_php_cli(binary: &str) -> bool {
    let name = Path::new(binary)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(binary);
    name.starts_with("php") && !name.starts_with("phpr")
}

fn run_php(
    dir: &Path,
    script: &Path,
    context: &Path,
    output_path: &Path,
    audit_path: &Path,
    audit_provider: &str,
) -> Result<ScriptRunResult, String> {
    let binaries = php_binaries();
    let mut last_error = None;
    for (index, binary) in binaries.iter().enumerate() {
        let mut command = Command::new(binary);
        if is_php_cli(binary) {
            // systemd units use MemoryDenyWriteExecute=yes; PHP's PCRE JIT
            // cannot allocate executable memory under that restriction.
            command.arg("-d").arg("pcre.jit=0");
        }
        let output = command
            .arg(script)
            .arg(context)
            .arg(output_path)
            .current_dir(dir)
            .stdin(Stdio::null())
            .env("SOURCE_STOVE_CONTEXT", context)
            .env("SOURCE_STOVE_OUTPUT_FILE", output_path)
            .env("SOURCE_STOVE_WORKFLOW_SCRIPT", script)
            .env("SOURCE_STOVE_AUDIT_FILE", audit_path)
            .env("SOURCE_STOVE_AUDIT_PROVIDER", audit_provider)
            .output();
        match output {
            Ok(output) => {
                let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
                let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
                let exit_code = output.status.code();
                return Ok(ScriptRunResult {
                    runtime: binary.clone(),
                    success: output.status.success(),
                    exit_code,
                    stdout,
                    stderr,
                    outputs: Value::Object(Map::new()),
                    outbound: Vec::new(),
                });
            }
            Err(error) if error.kind() == ErrorKind::NotFound && index + 1 < binaries.len() => {
                last_error = Some(format!("{binary}: {error}"));
            }
            Err(error) => {
                return Err(format!("could not run PHP runtime `{binary}`: {error}"));
            }
        }
    }
    Err(format!(
        "no PHP runtime found (tried {}): {}",
        binaries.join(", "),
        last_error.unwrap_or_else(|| "install phpr or php".to_owned())
    ))
}

/// Empty JSON object used for workflow outputs without values.
#[must_use]
pub fn empty_outputs() -> Value {
    Value::Object(Map::new())
}

/// Resolve a dot-path against a JSON context.
#[must_use]
pub fn resolve_path<'a>(context: &'a Value, path: &str) -> Option<&'a Value> {
    let mut current = context;
    for segment in path.split('.') {
        if segment.is_empty() {
            return None;
        }
        current = current.get(segment)?;
    }
    Some(current)
}

/// Resolve a template that is exactly one `{{ path }}` placeholder, preserving
/// the raw JSON value (useful for workflow outputs). Otherwise falls back to
/// string rendering.
#[must_use]
pub fn resolve_template_value(template: &str, context: &Value) -> Value {
    let trimmed = template.trim();
    if let Some(inner) = trimmed.strip_prefix("{{").and_then(|value| value.strip_suffix("}}")) {
        let path = inner.trim();
        if !path.is_empty() && !path.contains("{{") && !path.contains("}}") {
            return resolve_path(context, path).cloned().unwrap_or(Value::Null);
        }
    }
    Value::String(render_template(template, context))
}

/// Interpolate `{{ path }}` placeholders in a template. Missing or non-scalar
/// paths render as an empty string (forgiving templater semantics).
#[must_use]
pub fn render_template(template: &str, context: &Value) -> String {
    let mut output = String::new();
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        output.push_str(&rest[..start]);
        let after_start = &rest[start + 2..];
        let Some(end) = after_start.find("}}") else {
            output.push_str(&rest[start..]);
            return output;
        };
        let path = after_start[..end].trim();
        if let Some(value) = resolve_path(context, path) {
            match value {
                Value::String(text) => output.push_str(text),
                Value::Bool(flag) => output.push_str(if *flag { "true" } else { "false" }),
                Value::Number(number) => output.push_str(&number.to_string()),
                Value::Null | Value::Array(_) | Value::Object(_) => {}
            }
        }
        rest = &after_start[end + 2..];
    }
    output.push_str(rest);
    output
}

/// Repository/source snapshot sent to a workflow worker.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkflowJobSource {
    pub id: String,
    pub label: String,
    pub provider: String,
    pub base_url: String,
    pub api_base_url: String,
    pub actions_api_base_url: String,
    pub username: String,
    pub token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkflowJobRepository {
    pub id: String,
    pub path: String,
    pub name: String,
    pub provider: String,
    pub external_id: String,
    pub default_branch: Option<String>,
    pub web_url: String,
    pub source: WorkflowJobSource,
}

/// Approval request carried back by a worker when a workflow pauses.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkflowPendingApproval {
    pub step_id: String,
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub diff: String,
    #[serde(default)]
    pub review: Option<String>,
    #[serde(default)]
    pub verdict: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
}

/// Continuation state stored with a paused job and handed back on approval.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkflowResumeState {
    Approval {
        workflow_id: String,
        inputs: BTreeMap<String, String>,
    },
    Composite {
        workflow_id: String,
        inputs: BTreeMap<String, String>,
        next_step_index: usize,
        template_context: Box<Value>,
        step_results: Vec<WorkflowStepResult>,
        last_stdout: String,
        last_stderr: String,
        last_runtime: Option<String>,
        last_exit_code: Option<i32>,
        approval_step_id: String,
        approval_started_at: u64,
    },
}

/// One dispatchable workflow job for one repository target.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkflowJob {
    pub job_id: String,
    pub run_id: String,
    pub username: String,
    pub workflow_id: String,
    pub repository: WorkflowJobRepository,
    pub inputs: BTreeMap<String, String>,
    #[serde(default)]
    pub ai_connector: Option<AiConnector>,
    /// Worker-host clone folder, injected by the worker process before execution.
    #[serde(default)]
    pub worker_clone_root: String,
    #[serde(default)]
    pub resume: Option<WorkflowResumeState>,
    #[serde(default)]
    pub attempt: u32,
}

/// Live progress update emitted by a worker while a job is running.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkflowProgress {
    pub message: String,
    #[serde(default)]
    pub step: String,
    #[serde(default)]
    pub percent: u8,
}

/// Result returned by a worker for one job.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkflowJobResult {
    pub status: WorkflowTargetStatus,
    pub summary: String,
    pub stdout: String,
    pub stderr: String,
    pub outputs: Value,
    pub steps: Vec<WorkflowStepResult>,
    pub runtime: Option<String>,
    pub exit_code: Option<i32>,
    pub started_at: u64,
    pub finished_at: u64,
    #[serde(default)]
    pub outbound: Vec<ScriptAuditRecord>,
    #[serde(default)]
    pub approval: Option<WorkflowPendingApproval>,
    #[serde(default)]
    pub resume: Option<WorkflowResumeState>,
}

struct JobOutcome {
    status: WorkflowTargetStatus,
    summary: String,
    stdout: String,
    stderr: String,
    outputs: Value,
    steps: Vec<WorkflowStepResult>,
    runtime: Option<String>,
    exit_code: Option<i32>,
    started_at: u64,
    finished_at: u64,
    outbound: Vec<ScriptAuditRecord>,
    approval: Option<WorkflowPendingApproval>,
    resume: Option<WorkflowResumeState>,
}

fn failed_outcome(message: String, started_at: u64) -> JobOutcome {
    JobOutcome {
        status: WorkflowTargetStatus::Failed,
        summary: message.clone(),
        stdout: String::new(),
        stderr: message,
        outputs: empty_outputs(),
        steps: Vec::new(),
        runtime: None,
        exit_code: None,
        started_at,
        finished_at: now_unix(),
        outbound: Vec::new(),
        approval: None,
        resume: None,
    }
}

pub type WorkflowProgressSink<'a> = &'a mut dyn FnMut(&WorkflowProgress);

/// Execute one workflow job on this worker.
#[must_use]
pub fn execute_workflow_job(job: &WorkflowJob) -> WorkflowJobResult {
    execute_workflow_job_with_progress(job, &mut |_| {})
}

/// Execute one workflow job while reporting live progress updates.
#[must_use]
pub fn execute_workflow_job_with_progress(job: &WorkflowJob, progress: WorkflowProgressSink<'_>) -> WorkflowJobResult {
    let started_at = now_unix();
    let Some(workflow) = find(&job.workflow_id) else {
        let outcome = failed_outcome(format!("unknown workflow `{}`", job.workflow_id), started_at);
        return into_job_result(outcome);
    };
    let worker_clone_root = if job.worker_clone_root.trim().is_empty() {
        crate::config::load_worker_clone_root(&crate::config::resolve_state_dir(None))
    } else {
        job.worker_clone_root.clone()
    };
    let outcome = if let Some(resume) = job.resume.as_ref() {
        execute_resumed_job(workflow, job, resume, started_at, progress, &worker_clone_root)
    } else {
        execute_job_definition(
            workflow,
            &job.run_id,
            &job.repository,
            &job.inputs,
            job.ai_connector.as_ref(),
            0,
            started_at,
            None,
            progress,
            &worker_clone_root,
        )
    };
    into_job_result(outcome)
}

fn execute_resumed_job(
    workflow: &'static SystemWorkflow,
    job: &WorkflowJob,
    resume: &WorkflowResumeState,
    started_at: u64,
    progress: WorkflowProgressSink<'_>,
    worker_clone_root: &str,
) -> JobOutcome {
    match resume {
        WorkflowResumeState::Approval { workflow_id, inputs } => {
            if workflow_id != workflow.descriptor.id {
                return failed_outcome(
                    format!(
                        "resume workflow mismatch: expected `{}`, got `{workflow_id}`",
                        workflow.descriptor.id
                    ),
                    started_at,
                );
            }
            if inputs != &job.inputs {
                return failed_outcome("resume inputs do not match the job inputs".to_owned(), started_at);
            }
            match &workflow.kind {
                WorkflowKind::Approval => JobOutcome {
                    status: WorkflowTargetStatus::Success,
                    summary: "approved by user".to_owned(),
                    stdout: String::new(),
                    stderr: String::new(),
                    outputs: serde_json::json!({"approved": true, "decision": "approved"}),
                    steps: Vec::new(),
                    runtime: None,
                    exit_code: None,
                    started_at,
                    finished_at: now_unix(),
                    outbound: Vec::new(),
                    approval: None,
                    resume: None,
                },
                _ => failed_outcome(
                    "approval resume state used for a non-approval workflow".to_owned(),
                    started_at,
                ),
            }
        }
        WorkflowResumeState::Composite {
            workflow_id,
            inputs,
            next_step_index,
            template_context,
            step_results,
            last_stdout,
            last_stderr,
            last_runtime,
            last_exit_code,
            approval_step_id,
            approval_started_at,
        } => {
            if workflow_id != workflow.descriptor.id {
                return failed_outcome(
                    format!(
                        "resume workflow mismatch: expected `{}`, got `{workflow_id}`",
                        workflow.descriptor.id
                    ),
                    started_at,
                );
            }
            if inputs != &job.inputs {
                return failed_outcome("resume inputs do not match the job inputs".to_owned(), started_at);
            }
            let WorkflowKind::Composite { .. } = &workflow.kind else {
                return failed_outcome(
                    "composite resume state used for a non-composite workflow".to_owned(),
                    started_at,
                );
            };
            execute_job_definition(
                workflow,
                &job.run_id,
                &job.repository,
                &job.inputs,
                job.ai_connector.as_ref(),
                0,
                started_at,
                Some(&CompositeResume {
                    next_step_index: *next_step_index,
                    template_context: template_context.as_ref().clone(),
                    step_results: step_results.clone(),
                    last_stdout: last_stdout.clone(),
                    last_stderr: last_stderr.clone(),
                    last_runtime: last_runtime.clone(),
                    last_exit_code: *last_exit_code,
                    approval_step_id: approval_step_id.clone(),
                    approval_started_at: *approval_started_at,
                }),
                progress,
                worker_clone_root,
            )
        }
    }
}

struct CompositeResume {
    next_step_index: usize,
    template_context: Value,
    step_results: Vec<WorkflowStepResult>,
    last_stdout: String,
    last_stderr: String,
    last_runtime: Option<String>,
    last_exit_code: Option<i32>,
    approval_step_id: String,
    approval_started_at: u64,
}

fn into_job_result(outcome: JobOutcome) -> WorkflowJobResult {
    WorkflowJobResult {
        status: outcome.status,
        summary: outcome.summary,
        stdout: outcome.stdout,
        stderr: outcome.stderr,
        outputs: outcome.outputs,
        steps: outcome.steps,
        runtime: outcome.runtime,
        exit_code: outcome.exit_code,
        started_at: outcome.started_at,
        finished_at: outcome.finished_at,
        outbound: outcome.outbound,
        approval: outcome.approval,
        resume: outcome.resume,
    }
}

fn validate_job_inputs(descriptor: &WorkflowDescriptor, inputs: &BTreeMap<String, String>) -> Result<(), String> {
    for (name, value) in inputs {
        let Some(definition) = descriptor.inputs.iter().find(|input| input.name == name) else {
            return Err(format!("unknown input `{name}` for workflow `{}`", descriptor.id));
        };
        if definition.required && value.trim().is_empty() {
            return Err(format!("input `{}` is required", definition.label));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn execute_job_definition(
    workflow: &'static SystemWorkflow,
    run_id: &str,
    repository: &WorkflowJobRepository,
    inputs: &BTreeMap<String, String>,
    ai_connector: Option<&AiConnector>,
    depth: usize,
    started_at: u64,
    resume: Option<&CompositeResume>,
    progress: WorkflowProgressSink<'_>,
    worker_clone_root: &str,
) -> JobOutcome {
    if depth > 8 {
        return failed_outcome("workflow call depth exceeded".to_owned(), started_at);
    }
    if !workflow.supports_provider(&repository.provider) {
        return JobOutcome {
            status: WorkflowTargetStatus::Skipped,
            summary: format!(
                "workflow supports {}, not {}",
                workflow.descriptor.providers.join(", "),
                repository.provider
            ),
            stdout: String::new(),
            stderr: String::new(),
            outputs: empty_outputs(),
            steps: Vec::new(),
            runtime: None,
            exit_code: None,
            started_at,
            finished_at: now_unix(),
            outbound: Vec::new(),
            approval: None,
            resume: None,
        };
    }
    match &workflow.kind {
        WorkflowKind::Script { script, .. } => {
            let source = &repository.source;
            let context = WorkflowContext {
                workflow: WorkflowInfo {
                    id: workflow.descriptor.id,
                    name: workflow.descriptor.name,
                },
                run_id,
                repository: WorkflowRepository {
                    id: &repository.id,
                    path: &repository.path,
                    name: &repository.name,
                    provider: &repository.provider,
                    external_id: &repository.external_id,
                    default_branch: repository.default_branch.as_deref(),
                    web_url: &repository.web_url,
                    source: WorkflowSource {
                        id: &source.id,
                        label: &source.label,
                        provider: &source.provider,
                        base_url: &source.base_url,
                        api_base_url: source.api_base_url.clone(),
                        actions_api_base_url: source.actions_api_base_url.clone(),
                        username: &source.username,
                        token: &source.token,
                    },
                },
                inputs,
            };
            match run_script_workflow(workflow, script, &context) {
                Ok(process) => {
                    let succeeded = process.success && process.exit_code == Some(0);
                    let summary = summarize_process_text(&process.stdout, &process.stderr, process.exit_code);
                    JobOutcome {
                        status: if succeeded {
                            WorkflowTargetStatus::Success
                        } else {
                            WorkflowTargetStatus::Failed
                        },
                        summary,
                        stdout: truncate_chars(&process.stdout, 32_000),
                        stderr: truncate_chars(&process.stderr, 32_000),
                        outputs: process.outputs,
                        steps: Vec::new(),
                        runtime: Some(process.runtime),
                        exit_code: process.exit_code,
                        started_at,
                        finished_at: now_unix(),
                        outbound: process.outbound,
                        approval: None,
                        resume: None,
                    }
                }
                Err(error) => failed_outcome(error, started_at),
            }
        }
        WorkflowKind::Approval => {
            let approval = pending_approval_from_inputs("", inputs);
            JobOutcome {
                status: WorkflowTargetStatus::Waiting,
                summary: format!("waiting for approval: {}", approval.title),
                stdout: String::new(),
                stderr: String::new(),
                outputs: empty_outputs(),
                steps: Vec::new(),
                runtime: None,
                exit_code: None,
                started_at,
                finished_at: now_unix(),
                outbound: Vec::new(),
                approval: Some(approval),
                resume: Some(WorkflowResumeState::Approval {
                    workflow_id: workflow.descriptor.id.to_owned(),
                    inputs: inputs.clone(),
                }),
            }
        }
        WorkflowKind::CatbusReview => execute_catbus_review(inputs, ai_connector, started_at),
        WorkflowKind::InternalPrReview => execute_internal_pr_review(
            inputs,
            ai_connector,
            started_at,
            progress,
            repository,
            worker_clone_root,
        ),
        WorkflowKind::Composite { steps, outputs } => {
            let mut template_context = serde_json::json!({
                "inputs": inputs,
                "steps": {}
            });
            let mut step_results = Vec::new();
            let mut all_outbound = Vec::new();
            let mut last_summary = String::new();
            let mut last_stdout = String::new();
            let mut last_stderr = String::new();
            let mut last_runtime = None;
            let mut last_exit = None;
            let mut start_index = 0;
            if let Some(saved) = resume {
                template_context = saved.template_context.clone();
                step_results.clone_from(&saved.step_results);
                last_stdout.clone_from(&saved.last_stdout);
                last_stderr.clone_from(&saved.last_stderr);
                last_runtime.clone_from(&saved.last_runtime);
                last_exit = saved.last_exit_code;
                start_index = saved.next_step_index;
                if let Some(steps_map) = template_context
                    .get_mut("steps")
                    .and_then(serde_json::Value::as_object_mut)
                {
                    steps_map.insert(
                        saved.approval_step_id.clone(),
                        serde_json::json!({
                            "outputs": {"approved": true, "decision": "approved"}
                        }),
                    );
                }
                let approved_at = saved.approval_started_at;
                step_results.push(WorkflowStepResult {
                    step_id: saved.approval_step_id.clone(),
                    workflow_id: "request-approval".to_owned(),
                    status: WorkflowTargetStatus::Success,
                    summary: "approved by user".to_owned(),
                    stdout: String::new(),
                    stderr: String::new(),
                    outputs: serde_json::json!({"approved": true, "decision": "approved"}),
                    runtime: None,
                    exit_code: None,
                    started_at: approved_at,
                    finished_at: now_unix(),
                    steps: Vec::new(),
                });
                "approved by user".clone_into(&mut last_summary);
            }
            for (step_index, step) in steps.iter().enumerate().skip(start_index) {
                let step_started = now_unix();
                let Some(child) = find(step.workflow_id) else {
                    let error = format!("unknown workflow `{}`", step.workflow_id);
                    step_results.push(WorkflowStepResult {
                        step_id: step.id.to_owned(),
                        workflow_id: step.workflow_id.to_owned(),
                        status: WorkflowTargetStatus::Failed,
                        summary: error.clone(),
                        stdout: String::new(),
                        stderr: error.clone(),
                        outputs: empty_outputs(),
                        runtime: None,
                        exit_code: None,
                        started_at: step_started,
                        finished_at: now_unix(),
                        steps: Vec::new(),
                    });
                    return JobOutcome {
                        status: WorkflowTargetStatus::Failed,
                        summary: error.clone(),
                        stdout: String::new(),
                        stderr: error,
                        outputs: empty_outputs(),
                        steps: step_results,
                        runtime: None,
                        exit_code: None,
                        started_at,
                        finished_at: now_unix(),
                        outbound: all_outbound,
                        approval: None,
                        resume: None,
                    };
                };
                let mut child_inputs = BTreeMap::new();
                for binding in step.inputs {
                    child_inputs.insert(
                        binding.name.to_owned(),
                        render_template(binding.template, &template_context),
                    );
                }
                if let Err(error) = validate_job_inputs(&child.descriptor, &child_inputs) {
                    step_results.push(WorkflowStepResult {
                        step_id: step.id.to_owned(),
                        workflow_id: step.workflow_id.to_owned(),
                        status: WorkflowTargetStatus::Failed,
                        summary: error.clone(),
                        stdout: String::new(),
                        stderr: error.clone(),
                        outputs: empty_outputs(),
                        runtime: None,
                        exit_code: None,
                        started_at: step_started,
                        finished_at: now_unix(),
                        steps: Vec::new(),
                    });
                    return JobOutcome {
                        status: WorkflowTargetStatus::Failed,
                        summary: format!("step {}: {error}", step.id),
                        stdout: String::new(),
                        stderr: error,
                        outputs: empty_outputs(),
                        steps: step_results,
                        runtime: None,
                        exit_code: None,
                        started_at,
                        finished_at: now_unix(),
                        outbound: all_outbound,
                        approval: None,
                        resume: None,
                    };
                }
                if matches!(child.kind, WorkflowKind::Approval) {
                    if depth > 0 {
                        return failed_outcome(
                            "approval steps are only supported in the root composite workflow".to_owned(),
                            started_at,
                        );
                    }
                    let approval = pending_approval_from_inputs(step.id, &child_inputs);
                    if approval.diff.trim().is_empty() {
                        let outputs = serde_json::json!({"approved": true, "decision": "skipped"});
                        step_results.push(WorkflowStepResult {
                            step_id: step.id.to_owned(),
                            workflow_id: step.workflow_id.to_owned(),
                            status: WorkflowTargetStatus::Skipped,
                            summary: "no diff to review; approval skipped".to_owned(),
                            stdout: String::new(),
                            stderr: String::new(),
                            outputs: outputs.clone(),
                            runtime: None,
                            exit_code: None,
                            started_at: step_started,
                            finished_at: now_unix(),
                            steps: Vec::new(),
                        });
                        if let Some(steps_map) = template_context
                            .get_mut("steps")
                            .and_then(serde_json::Value::as_object_mut)
                        {
                            steps_map.insert(step.id.to_owned(), serde_json::json!({ "outputs": outputs }));
                        }
                        "no diff to review; approval skipped".clone_into(&mut last_summary);
                        continue;
                    }
                    let resume = WorkflowResumeState::Composite {
                        workflow_id: workflow.descriptor.id.to_owned(),
                        inputs: inputs.clone(),
                        next_step_index: step_index + 1,
                        template_context: Box::new(template_context),
                        step_results: step_results.clone(),
                        last_stdout,
                        last_stderr,
                        last_runtime,
                        last_exit_code: last_exit,
                        approval_step_id: step.id.to_owned(),
                        approval_started_at: step_started,
                    };
                    return JobOutcome {
                        status: WorkflowTargetStatus::Waiting,
                        summary: format!("waiting for approval: {}", approval.title),
                        stdout: String::new(),
                        stderr: String::new(),
                        outputs: empty_outputs(),
                        steps: step_results,
                        runtime: None,
                        exit_code: None,
                        started_at,
                        finished_at: now_unix(),
                        outbound: all_outbound,
                        approval: Some(approval),
                        resume: Some(resume),
                    };
                }
                let outcome = execute_job_definition(
                    child,
                    run_id,
                    repository,
                    &child_inputs,
                    ai_connector,
                    depth + 1,
                    step_started,
                    None,
                    progress,
                    worker_clone_root,
                );
                all_outbound.extend(outcome.outbound.clone());
                let step_outputs = outcome.outputs.clone();
                let failed = outcome.status == WorkflowTargetStatus::Failed;
                let summary = outcome.summary.clone();
                let stdout = outcome.stdout.clone();
                let stderr = outcome.stderr.clone();
                let runtime = outcome.runtime.clone();
                let exit_code = outcome.exit_code;
                step_results.push(WorkflowStepResult {
                    step_id: step.id.to_owned(),
                    workflow_id: step.workflow_id.to_owned(),
                    status: outcome.status,
                    summary: outcome.summary,
                    stdout: outcome.stdout,
                    stderr: outcome.stderr,
                    outputs: step_outputs.clone(),
                    runtime: outcome.runtime,
                    exit_code: outcome.exit_code,
                    started_at: step_started,
                    finished_at: now_unix(),
                    steps: outcome.steps,
                });
                if let Some(steps_map) = template_context
                    .get_mut("steps")
                    .and_then(serde_json::Value::as_object_mut)
                {
                    steps_map.insert(step.id.to_owned(), serde_json::json!({ "outputs": step_outputs }));
                }
                if failed {
                    return JobOutcome {
                        status: WorkflowTargetStatus::Failed,
                        summary: format!("step {} failed: {summary}", step.id),
                        stdout,
                        stderr,
                        outputs: empty_outputs(),
                        steps: step_results,
                        runtime,
                        exit_code,
                        started_at,
                        finished_at: now_unix(),
                        outbound: all_outbound,
                        approval: None,
                        resume: None,
                    };
                }
                last_summary = summary;
                last_stdout = stdout;
                last_stderr = stderr;
                last_runtime = runtime;
                last_exit = exit_code;
            }
            let mut output_map = serde_json::Map::new();
            for binding in *outputs {
                output_map.insert(
                    binding.name.to_owned(),
                    resolve_template_value(binding.template, &template_context),
                );
            }
            JobOutcome {
                status: WorkflowTargetStatus::Success,
                summary: if last_summary.is_empty() {
                    "workflow completed".to_owned()
                } else {
                    last_summary
                },
                stdout: last_stdout,
                stderr: last_stderr,
                outputs: Value::Object(output_map),
                steps: step_results,
                runtime: last_runtime,
                exit_code: last_exit,
                started_at,
                finished_at: now_unix(),
                outbound: all_outbound,
                approval: None,
                resume: None,
            }
        }
    }
}

fn pending_approval_from_inputs(step_id: &str, inputs: &BTreeMap<String, String>) -> WorkflowPendingApproval {
    let optional = |key: &str| {
        inputs
            .get(key)
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    };
    let title = optional("title").unwrap_or_else(|| "Approval required".to_owned());
    WorkflowPendingApproval {
        step_id: step_id.to_owned(),
        title,
        description: inputs.get("description").cloned().unwrap_or_default(),
        diff: inputs.get("diff").cloned().unwrap_or_default(),
        review: optional("review"),
        verdict: optional("verdict"),
        note: optional("note"),
    }
}

const DEFAULT_CATBUS_REVIEW_PROMPT: &str = concat!(
    "You review a unified diff before a pull request is opened.\n\n",
    "Do not tell a story. State findings with their evidence, not how you found them. ",
    "No narrative arc, no build-up, no greeting or preamble, no restating the request, ",
    "no dramatised headings, no emoji. A finding is a terse sentence with file:line ",
    "evidence where useful, not an account of discovering it. Lead with the finding ",
    "when there is one. A failure gets the command and its output, not an account of ",
    "the surprise. Name a choice and its consequence; do not narrate rejected ",
    "alternatives unless the rejection is the finding.\n\n",
    "Work through this checklist and write one line per check:\n",
    "CHECK correctness: bugs, regressions or broken behaviour\n",
    "CHECK security: unsafe input handling, permissions or injection risks\n",
    "CHECK secrets: credentials, personal data or sensitive paths\n",
    "CHECK tests: missing or weakened test coverage\n\n",
    "Finish with exactly one line, either:\n",
    "VERDICT: clean\n",
    "or\n",
    "VERDICT: with findings"
);

fn catbus_skipped(summary: &str, note: &str, started_at: u64) -> JobOutcome {
    JobOutcome {
        status: WorkflowTargetStatus::Skipped,
        summary: summary.to_owned(),
        stdout: String::new(),
        stderr: String::new(),
        outputs: serde_json::json!({
            "review": "",
            "verdict": "unavailable",
            "clean": false,
            "findings": [],
            "note": note
        }),
        steps: Vec::new(),
        runtime: None,
        exit_code: None,
        started_at,
        finished_at: now_unix(),
        outbound: Vec::new(),
        approval: None,
        resume: None,
    }
}

fn execute_catbus_review(
    inputs: &BTreeMap<String, String>,
    ai_connector: Option<&AiConnector>,
    started_at: u64,
) -> JobOutcome {
    let diff = inputs.get("diff").map_or("", String::as_str);
    if diff.trim().is_empty() {
        return catbus_skipped("AI review skipped: no diff to review", "No diff to review.", started_at);
    }
    let Some(connector) = ai_connector else {
        return catbus_skipped(
            "AI review skipped: no AI connector configured",
            "Configure an AI connector in Settings to enable Catbus review.",
            started_at,
        );
    };
    if connector.kind != "catbus" {
        return failed_outcome(
            format!("unsupported AI connector kind `{}`", connector.kind),
            started_at,
        );
    }
    if connector.relay_url.trim().is_empty() || connector.relay_token.trim().is_empty() {
        return failed_outcome(
            "AI connector is missing its relay URL or token; update it in Settings".to_owned(),
            started_at,
        );
    }
    let run = match run_catbus_agent(connector, inputs) {
        Ok(run) => run,
        Err(error) => return catbus_failed(&error, "", started_at),
    };
    let review = run.stdout.trim().to_owned();
    if run.timed_out {
        return catbus_failed(
            &format!(
                "catbus-agent timed out after {} seconds",
                connector.timeout_secs.clamp(10, 600)
            ),
            &run.stderr,
            started_at,
        );
    }
    if run.status_code != Some(0) {
        let detail = last_nonempty_line(&run.stderr)
            .or_else(|| last_nonempty_line(&run.stdout))
            .unwrap_or_else(|| format!("catbus-agent exited with status {:?}", run.status_code));
        return catbus_failed(&detail, &run.stderr, started_at);
    }
    if review.is_empty() {
        return catbus_failed("catbus-agent returned an empty review", &run.stderr, started_at);
    }
    let verdict = catbus_verdict(&review);
    JobOutcome {
        status: WorkflowTargetStatus::Success,
        summary: format!("Catbus review: {verdict}"),
        stdout: truncate_chars(&review, 32_000),
        stderr: truncate_chars(&run.stderr, 32_000),
        outputs: serde_json::json!({
            "review": truncate_chars(&review, 32_000),
            "verdict": verdict,
            "clean": verdict == "clean",
            "note": ""
        }),
        steps: Vec::new(),
        runtime: Some("catbus-agent".to_owned()),
        exit_code: run.status_code,
        started_at,
        finished_at: now_unix(),
        outbound: vec![ScriptAuditRecord {
            provider: "catbus".to_owned(),
            method: "POST".to_owned(),
            route: "catbus-agent review".to_owned(),
            status: Some(200),
            outcome: "ok".to_owned(),
            error: None,
        }],
        approval: None,
        resume: None,
    }
}

fn sanitize_git_segment(segment: &str) -> String {
    let cleaned = segment
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch
            } else {
                '_'
            }
        })
        .collect::<String>();
    let trimmed = cleaned.trim_matches('.');
    if trimmed.is_empty() {
        "repository".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn repository_clone_url(repository: &WorkflowJobRepository) -> String {
    let mut url = repository.web_url.trim().trim_end_matches('/').to_owned();
    if url.is_empty() {
        url = format!(
            "{}/{}",
            repository.source.base_url.trim_end_matches('/'),
            repository.path.trim_matches('/')
        );
    }
    if Path::new(&url)
        .extension()
        .is_none_or(|extension| !extension.eq_ignore_ascii_case("git"))
    {
        url.push_str(".git");
    }
    url
}

fn git_credentials(repository: &WorkflowJobRepository) -> Option<(String, String)> {
    let token = repository.source.token.trim();
    if token.is_empty() {
        return None;
    }
    let username = match repository.provider.as_str() {
        "gitlab" => "oauth2".to_owned(),
        "github" => {
            let configured = repository.source.username.trim();
            if configured.is_empty() {
                "x-access-token".to_owned()
            } else {
                configured.to_owned()
            }
        }
        _ => {
            let configured = repository.source.username.trim();
            if configured.is_empty() {
                "token".to_owned()
            } else {
                configured.to_owned()
            }
        }
    };
    Some((username, token.to_owned()))
}

#[allow(clippy::result_large_err)]
fn credentials_callback(
    auth: Option<(String, String)>,
) -> impl FnMut(gix::credentials::helper::Action) -> gix::credentials::protocol::Result + 'static {
    move |action| match action {
        gix::credentials::helper::Action::Get(context) => {
            let Some((username, password)) = auth.clone() else {
                return Ok(None);
            };
            Ok(Some(gix::credentials::protocol::Outcome {
                identity: gix::sec::identity::Account {
                    username,
                    password,
                    oauth_refresh_token: None,
                },
                next: context.into(),
            }))
        }
        gix::credentials::helper::Action::Store(_) | gix::credentials::helper::Action::Erase(_) => Ok(None),
    }
}

fn strip_checkout_credentials(directory: &Path) -> Result<(), String> {
    let config_path = directory.join(".git").join("config");
    let Ok(content) = fs::read_to_string(&config_path) else {
        return Ok(());
    };
    let mut changed = false;
    let mut output = String::with_capacity(content.len());
    for line in content.lines() {
        let trimmed = line.trim();
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("extraheader") && (lower.contains("authorization") || lower.contains("basic ")) {
            changed = true;
            continue;
        }
        let is_url = lower.starts_with("url =") || lower.starts_with("pushurl =");
        if is_url
            && let Some((key, value)) = line.split_once('=')
            && let Ok(mut parsed) = url::Url::parse(value.trim())
            && (parsed.username() != "" || parsed.password().is_some())
        {
            let _ = parsed.set_password(None);
            let _ = parsed.set_username("");
            output.push_str(key.trim_end());
            output.push_str(" = ");
            output.push_str(parsed.as_str());
            output.push('\n');
            changed = true;
            continue;
        }
        output.push_str(line);
        output.push('\n');
    }
    if changed {
        fs::write(&config_path, output)
            .map_err(|error| format!("strip checkout credentials from {}: {error}", config_path.display()))?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum CheckoutSource {
    Cloned,
    Cached,
}

fn fetch_source_ref(ref_name: &str) -> String {
    if ref_name.starts_with("refs/") {
        ref_name.to_owned()
    } else {
        format!("refs/heads/{}", ref_name.trim_start_matches("refs/heads/"))
    }
}

fn checkout_with_gix(
    repository: &WorkflowJobRepository,
    clone_url: &str,
    directory: &Path,
    ref_name: Option<&str>,
) -> Result<CheckoutSource, String> {
    if directory.join(".git").is_dir() {
        match open_cached_checkout(directory) {
            Ok(mut repo) => {
                update_cached_checkout(&mut repo, repository, clone_url, directory, ref_name)?;
                strip_checkout_credentials(directory)?;
                return Ok(CheckoutSource::Cached);
            }
            Err(error) => {
                log::warn!(
                    "source-stove: cached checkout {} is unusable ({error}); cloning again",
                    directory.display()
                );
                if directory.exists() {
                    fs::remove_dir_all(directory)
                        .map_err(|error| format!("clear unusable checkout {}: {error}", directory.display()))?;
                }
            }
        }
    }
    clone_with_gix(repository, clone_url, directory, ref_name)?;
    Ok(CheckoutSource::Cloned)
}

fn open_cached_checkout(directory: &Path) -> Result<gix::Repository, String> {
    let options = gix::open::Options::default()
        .permissions(gix::open::Permissions::all())
        .with(gix::sec::Trust::Full);
    gix::open_opts(directory, options).map_err(|error| format!("open cached checkout: {error}"))
}

fn clear_worktree_directory(directory: &Path) -> Result<(), String> {
    if !directory.exists() {
        return fs::create_dir_all(directory)
            .map_err(|error| format!("create checkout worktree {}: {error}", directory.display()));
    }
    let entries =
        fs::read_dir(directory).map_err(|error| format!("read checkout worktree {}: {error}", directory.display()))?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("read checkout entry: {error}"))?;
        if entry.file_name() == ".git" {
            continue;
        }
        let path = entry.path();
        let file_type = entry
            .file_type()
            .map_err(|error| format!("read checkout entry type {}: {error}", path.display()))?;
        if file_type.is_dir() {
            fs::remove_dir_all(&path)
                .map_err(|error| format!("remove checkout directory {}: {error}", path.display()))?;
        } else {
            fs::remove_file(&path).map_err(|error| format!("remove checkout file {}: {error}", path.display()))?;
        }
    }
    Ok(())
}

fn update_cached_checkout(
    repo: &mut gix::Repository,
    repository: &WorkflowJobRepository,
    clone_url: &str,
    directory: &Path,
    ref_name: Option<&str>,
) -> Result<(), String> {
    let ref_name = ref_name
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .or_else(|| {
            repository
                .default_branch
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty())
        })
        .ok_or_else(|| "no ref available to fetch into cached checkout".to_owned())?;
    repo.committer_or_set_generic_fallback()
        .map_err(|error| format!("prepare git committer: {error}"))?;
    let source_ref = fetch_source_ref(ref_name);
    let refspec = format!("+{source_ref}:refs/remotes/origin/review-head");
    let url = gix::url::parse(clone_url.as_bytes().into()).map_err(|error| format!("parse clone url: {error}"))?;
    let remote = repo
        .remote_at(url)
        .map_err(|error| format!("open remote for cached checkout: {error}"))?;
    let remote = remote
        .with_fetch_tags(gix::remote::fetch::Tags::None)
        .with_refspecs(Some(refspec.as_str()), gix::remote::Direction::Fetch)
        .map_err(|error| format!("configure fetch refspec `{refspec}`: {error}"))?;
    let mut connection = remote
        .connect(gix::remote::Direction::Fetch)
        .map_err(|error| format!("connect remote for cached checkout: {error}"))?;
    connection.set_credentials(credentials_callback(git_credentials(repository)));
    let prepare = connection
        .prepare_fetch(gix::progress::Discard, gix::remote::ref_map::Options::default())
        .map_err(|error| format!("prepare fetch in cached checkout: {error}"))?;
    let depth = std::num::NonZeroU32::try_from(1_u32).map_err(|error| error.to_string())?;
    let prepare = prepare.with_shallow(gix::remote::fetch::Shallow::DepthAtRemote(depth));
    let _outcome = prepare
        .receive(gix::progress::Discard, &gix::interrupt::IS_INTERRUPTED)
        .map_err(|error| format!("fetch `{source_ref}` in cached checkout failed: {error}"))?;
    let mut reference = repo
        .find_reference("refs/remotes/origin/review-head")
        .map_err(|error| format!("find fetched ref in cached checkout: {error}"))?;
    let commit_id = reference
        .peel_to_id_in_place()
        .map_err(|error| format!("peel fetched ref in cached checkout: {error}"))?
        .detach();
    let commit = repo
        .find_object(commit_id)
        .map_err(|error| format!("find fetched commit in cached checkout: {error}"))?
        .peel_to_commit()
        .map_err(|error| format!("peel fetched commit in cached checkout: {error}"))?;
    let tree = commit
        .tree()
        .map_err(|error| format!("read fetched tree in cached checkout: {error}"))?;
    let mut index = repo
        .index_from_tree(&tree.id)
        .map_err(|error| format!("build checkout index in cached checkout: {error}"))?;
    let mut options = repo
        .checkout_options(gix::worktree::stack::state::attributes::Source::IdMapping)
        .map_err(|error| format!("resolve checkout options in cached checkout: {error}"))?;
    options.destination_is_initially_empty = true;
    clear_worktree_directory(directory)?;
    let progress = gix::progress::Discard;
    gix::worktree::state::checkout(
        &mut index,
        directory,
        repo.objects
            .clone()
            .into_arc()
            .map_err(|error| format!("share object database for cached checkout: {error}"))?,
        &progress,
        &progress,
        &gix::interrupt::IS_INTERRUPTED,
        options,
    )
    .map_err(|error| format!("checkout fetched commit in cached checkout: {error}"))?;
    index
        .write(gix::index::write::Options::default())
        .map_err(|error| format!("write checkout index in cached checkout: {error}"))?;
    let edit = gix::refs::transaction::RefEdit {
        change: gix::refs::transaction::Change::Update {
            log: gix::refs::transaction::LogChange {
                mode: gix::refs::transaction::RefLog::AndReference,
                force_create_reflog: false,
                message: "source-stove checkout".into(),
            },
            expected: gix::refs::transaction::PreviousValue::Any,
            new: gix::refs::Target::Object(commit_id),
        },
        name: "HEAD"
            .try_into()
            .map_err(|error| format!("build HEAD ref name in cached checkout: {error}"))?,
        deref: false,
    };
    repo.edit_reference(edit)
        .map_err(|error| format!("update HEAD in cached checkout: {error}"))?;
    Ok(())
}

fn clone_with_gix(
    repository: &WorkflowJobRepository,
    clone_url: &str,
    directory: &Path,
    ref_name: Option<&str>,
) -> Result<(), String> {
    let result = clone_with_gix_inner(repository, clone_url, directory, ref_name);
    if result.is_err() {
        let _ = fs::remove_dir_all(directory);
    }
    result
}

fn clone_with_gix_inner(
    repository: &WorkflowJobRepository,
    clone_url: &str,
    directory: &Path,
    ref_name: Option<&str>,
) -> Result<(), String> {
    if directory.exists() {
        fs::remove_dir_all(directory)
            .map_err(|error| format!("clear clone folder {}: {error}", directory.display()))?;
    }
    if let Some(parent) = directory.parent() {
        fs::create_dir_all(parent).map_err(|error| format!("create clone parent {}: {error}", parent.display()))?;
    }
    let url = gix::url::parse(clone_url.as_bytes().into()).map_err(|error| format!("parse clone url: {error}"))?;
    let mut prepare = gix::prepare_clone(url, directory).map_err(|error| format!("prepare clone: {error}"))?;
    let depth = std::num::NonZeroU32::try_from(1_u32).map_err(|error| error.to_string())?;
    prepare = prepare.with_shallow(gix::remote::fetch::Shallow::DepthAtRemote(depth));
    let auth = git_credentials(repository);
    prepare = prepare.configure_connection(move |connection| {
        connection.set_credentials(credentials_callback(auth.clone()));
        Ok(())
    });
    if let Some(ref_name) = ref_name {
        let source_ref = fetch_source_ref(ref_name);
        let refspec = format!("+{source_ref}:refs/remotes/origin/review-head");
        prepare = prepare
            .with_ref_name(Some(ref_name))
            .map_err(|error| format!("invalid ref name `{ref_name}`: {error}"))?;
        prepare = prepare.configure_remote(move |remote| {
            remote
                .with_refspecs(Some(refspec.as_str()), gix::remote::Direction::Fetch)
                .map_err(|error| Box::new(error) as Box<dyn std::error::Error + Send + Sync>)
        });
    } else {
        prepare = prepare.configure_remote(|remote| Ok(remote.with_fetch_tags(gix::remote::fetch::Tags::None)));
    }
    let (mut checkout, _fetch_outcome) = prepare
        .fetch_then_checkout(gix::progress::Discard, &gix::interrupt::IS_INTERRUPTED)
        .map_err(|error| format!("clone/fetch failed: {error}"))?;
    checkout
        .main_worktree(gix::progress::Discard, &gix::interrupt::IS_INTERRUPTED)
        .map_err(|error| format!("checkout failed: {error}"))?;
    strip_checkout_credentials(directory)?;
    Ok(())
}

fn connector_needs_repository_filesystem(connector: &AiConnector) -> bool {
    const FILESYSTEM_TOOLS: &[&str] = &[
        "Read", "FileTree", "Grep", "Write", "Edit", "Bash", "Git", "PHPUnit", "Composer", "Bun", "Plouf", "Delegate",
        "Spawn",
    ];
    connector
        .allowed_tools
        .iter()
        .any(|tool| FILESYSTEM_TOOLS.contains(&tool.as_str()))
}

#[allow(clippy::too_many_lines)]
fn prepare_repository_checkout(
    repository: &WorkflowJobRepository,
    inputs: &BTreeMap<String, String>,
    started_at: u64,
    progress: WorkflowProgressSink<'_>,
    worker_clone_root: &str,
) -> Result<PathBuf, String> {
    let clone_root = worker_clone_root.trim();
    if clone_root.is_empty() {
        return Err("no repository clone folder is configured for workers; set one in Settings".to_owned());
    }
    let clone_url = repository_clone_url(repository);
    let host = url::Url::parse(&clone_url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .unwrap_or_else(|| "provider".to_owned());
    let mut directory = PathBuf::from(clone_root);
    directory.push(sanitize_git_segment(&repository.provider));
    directory.push(sanitize_git_segment(&host));
    for segment in repository.path.split('/').filter(|segment| !segment.is_empty()) {
        directory.push(sanitize_git_segment(segment));
    }
    progress(&WorkflowProgress {
        step: "clone".to_owned(),
        message: format!("Preparing repository checkout at {}", directory.display()),
        percent: 1,
    });
    let number = inputs.get("pull_request_number").map_or("", String::as_str);
    let mut candidates = Vec::new();
    if !number.is_empty() {
        if repository.provider == "gitlab" {
            candidates.push(format!("refs/merge-requests/{number}/head"));
        } else {
            candidates.push(format!("refs/pull/{number}/head"));
        }
    }
    if let Some(branch) = repository
        .default_branch
        .as_deref()
        .filter(|branch| !branch.trim().is_empty())
    {
        candidates.push(branch.trim().to_owned());
    }
    progress(&WorkflowProgress {
        step: "clone".to_owned(),
        message: format!("Fetching review refs with gix into {}", directory.display()),
        percent: 1,
    });
    let mut last_error = String::new();
    let mut fetched = false;
    for candidate in &candidates {
        match checkout_with_gix(repository, &clone_url, &directory, Some(candidate)) {
            Ok(source) => {
                fetched = true;
                let detail = match source {
                    CheckoutSource::Cached => "cached checkout",
                    CheckoutSource::Cloned => "fresh clone",
                };
                progress(&WorkflowProgress {
                    step: "clone".to_owned(),
                    message: format!("Checked out {candidate} from {detail} at {}", directory.display()),
                    percent: 1,
                });
                break;
            }
            Err(error) => {
                progress(&WorkflowProgress {
                    step: "clone".to_owned(),
                    message: format!("Fetch {candidate} failed: {error}"),
                    percent: 1,
                });
                last_error = error;
            }
        }
    }
    if !fetched {
        progress(&WorkflowProgress {
            step: "clone".to_owned(),
            message: "Pull request ref unavailable; fetching remote default branch".to_owned(),
            percent: 1,
        });
        match checkout_with_gix(repository, &clone_url, &directory, None) {
            Ok(source) => {
                fetched = true;
                let detail = match source {
                    CheckoutSource::Cached => "cached checkout",
                    CheckoutSource::Cloned => "fresh clone",
                };
                progress(&WorkflowProgress {
                    step: "clone".to_owned(),
                    message: format!("Checked out default branch from {detail} at {}", directory.display()),
                    percent: 1,
                });
            }
            Err(error) => {
                if last_error.is_empty() {
                    last_error = error;
                }
            }
        }
    }
    if !fetched {
        return Err(format!(
            "could not prepare checkout in {} with gix: {last_error}",
            directory.display()
        ));
    }
    progress(&WorkflowProgress {
        step: "clone".to_owned(),
        message: format!("Checked out pull request head in {}", directory.display()),
        percent: 2,
    });
    let _ = started_at;
    Ok(directory)
}

#[allow(clippy::too_many_lines)]
fn execute_internal_pr_review(
    inputs: &BTreeMap<String, String>,
    ai_connector: Option<&AiConnector>,
    started_at: u64,
    progress: WorkflowProgressSink<'_>,
    repository: &WorkflowJobRepository,
    worker_clone_root: &str,
) -> JobOutcome {
    let diff = inputs.get("diff").map_or("", String::as_str);
    if diff.trim().is_empty() {
        return catbus_skipped(
            "Internal review skipped: no diff to review",
            "No diff to review.",
            started_at,
        );
    }
    let Some(base_connector) = ai_connector else {
        return catbus_skipped(
            "Internal review skipped: configure the AI connector",
            "Configure the AI connector in Settings to run an internal review.",
            started_at,
        );
    };
    if base_connector.kind != "catbus" {
        return catbus_failed(
            &format!("unsupported AI connector kind `{}`", base_connector.kind),
            "",
            started_at,
        );
    }
    if base_connector.relay_url.trim().is_empty() || base_connector.relay_token.trim().is_empty() {
        return catbus_skipped(
            "Internal review skipped: AI connector relay is incomplete",
            "Set the AI connector relay URL and token in Settings.",
            started_at,
        );
    }
    let allowed_tools = match inputs.get("allowed_tools") {
        Some(raw) => match serde_json::from_str::<Vec<String>>(raw) {
            Ok(tools) => tools,
            Err(error) => {
                return catbus_failed(&format!("invalid prompt allowed_tools input: {error}"), "", started_at);
            }
        },
        None => base_connector.allowed_tools.clone(),
    };
    let mut connector = base_connector.clone();
    connector.allowed_tools = allowed_tools;
    let connector = &connector;
    let review_prompt = inputs
        .get("review_prompt")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map_or_else(
            || {
                review::default_prompts()
                    .into_iter()
                    .next()
                    .map(|prompt| prompt.prompt)
                    .unwrap_or_default()
            },
            str::to_owned,
        );
    let title = inputs.get("title").map_or("", String::as_str);
    let description = inputs.get("description").map_or("", String::as_str);
    let chunks = review::split_diff_chunks(diff, review::DIFF_CHUNK_BYTES);
    if chunks.is_empty() {
        return catbus_skipped(
            "Internal review skipped: no diff chunks",
            "No diff chunks to review.",
            started_at,
        );
    }
    progress(&WorkflowProgress {
        step: "preparing".to_owned(),
        message: format!("Preparing {} review chunk(s)", chunks.len()),
        percent: 3,
    });
    let max_budgets: BTreeMap<String, f64> = inputs
        .get("max_budgets")
        .and_then(|raw| serde_json::from_str(raw).ok())
        .unwrap_or_default();
    if max_budgets.is_empty() {
        return catbus_failed(
            "review prompt has no maximum budget; add one in Settings",
            "",
            started_at,
        );
    }
    let mut meter = ReviewMeter::new(max_budgets.clone());
    let repo_root = if connector_needs_repository_filesystem(connector) {
        match prepare_repository_checkout(repository, inputs, started_at, progress, worker_clone_root) {
            Ok(root) => Some(root),
            Err(error) => {
                progress(&WorkflowProgress {
                    step: "error".to_owned(),
                    message: format!("AI review failed: {error}"),
                    percent: 3,
                });
                return catbus_failed_with_usage(&error, "", started_at, &meter);
            }
        }
    } else {
        progress(&WorkflowProgress {
            step: "info".to_owned(),
            message: "No repository filesystem tools are enabled; skipping local checkout".to_owned(),
            percent: 3,
        });
        None
    };
    let repo_root_text = repo_root
        .as_ref()
        .map_or_else(String::new, |root| root.to_string_lossy().into_owned());
    let review_timeout = connector.timeout_secs.clamp(600, 3600).saturating_mul(2);
    let mut answers = Vec::new();
    let mut findings = Vec::new();
    let mut any_request_changes = false;
    let mut any_approve = false;
    let mut outbound = Vec::new();
    let mut stderr_all = String::new();
    let mut last_exit_code = None;
    for (index, chunk) in chunks.iter().enumerate() {
        let chunk_number = index + 1;
        let percent = u8::try_from(5 + (index * 85 / chunks.len())).unwrap_or(100);
        let files_preview = if chunk.files.is_empty() {
            "diff".to_owned()
        } else {
            let names = chunk.files.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
            if chunk.files.len() > 3 {
                format!("{names} +{} more", chunk.files.len() - 3)
            } else {
                names
            }
        };
        progress(&WorkflowProgress {
            step: "reviewing".to_owned(),
            message: format!("Reviewing chunk {chunk_number}/{} ({files_preview})", chunks.len()),
            percent,
        });
        let next_percent = u8::try_from(5 + ((index + 1) * 85 / chunks.len())).unwrap_or(100);
        let chunk_end = next_percent.saturating_sub(1).max(percent);
        let mut live_percent = percent;
        let mut answer = String::new();
        let mut missing = Vec::new();
        for attempt in 0..2 {
            let prompt = review::build_chunk_prompt(
                &review_prompt,
                title,
                description,
                chunk,
                &missing,
                chunk_number,
                chunks.len(),
                &repo_root_text,
            );
            let baseline = meter.spent.clone();
            let mut chunk_spent = BTreeMap::new();
            let mut remaining = BTreeMap::new();
            for (currency, max) in &max_budgets {
                let already = meter.spent.get(currency).copied().unwrap_or(0.0);
                if already >= *max {
                    let detail = format!("budget exceeded for {currency}: spent {already:.6} of {max:.6}");
                    progress(&WorkflowProgress {
                        step: "error".to_owned(),
                        message: format!("AI review failed: {detail}"),
                        percent: live_percent,
                    });
                    return catbus_failed_with_usage(&detail, "", started_at, &meter);
                }
                remaining.insert(currency.clone(), max - already);
            }
            let run_result = {
                let mut emit_event = |kind: &str, message: &str| {
                    if kind == "cost" {
                        parse_cost_message(message, &mut chunk_spent);
                    }
                    if kind == "usage" {
                        let (input, output, cache_read, cache_write) = parse_usage_message(message);
                        meter.input_tokens = meter.input_tokens.saturating_add(input);
                        meter.output_tokens = meter.output_tokens.saturating_add(output);
                        meter.cache_read_tokens = meter.cache_read_tokens.saturating_add(cache_read);
                        meter.cache_write_tokens = meter.cache_write_tokens.saturating_add(cache_write);
                    }
                    let bump = match kind {
                        "sse" | "tool" => 2,
                        "error" => 0,
                        _ => 1,
                    };
                    live_percent = live_percent.saturating_add(bump).min(chunk_end);
                    progress(&WorkflowProgress {
                        step: kind.to_owned(),
                        message: message.to_owned(),
                        percent: live_percent,
                    });
                };
                run_catbus_agent_prompt(
                    connector,
                    &prompt,
                    review_timeout,
                    &remaining,
                    repo_root.as_deref(),
                    &mut emit_event,
                )
            };
            for (currency, amount) in chunk_spent {
                meter.spent.insert(
                    currency.clone(),
                    baseline.get(&currency).copied().unwrap_or(0.0) + amount,
                );
            }
            let run = match run_result {
                Ok(run) => run,
                Err(error) => {
                    let message = format!("AI review failed: {error}");
                    progress(&WorkflowProgress {
                        step: "error".to_owned(),
                        message,
                        percent: live_percent,
                    });
                    return catbus_failed_with_usage(&error, "", started_at, &meter);
                }
            };
            last_exit_code = run.status_code;
            stderr_all.push_str(&run.stderr);
            outbound.push(ScriptAuditRecord {
                provider: "catbus".to_owned(),
                method: "POST".to_owned(),
                route: format!("catbus-agent internal PR review chunk {chunk_number}/{}", chunks.len()),
                status: Some(200),
                outcome: "ok".to_owned(),
                error: None,
            });
            if run.timed_out {
                let detail = format!("catbus-agent timed out after {review_timeout} seconds");
                progress(&WorkflowProgress {
                    step: "error".to_owned(),
                    message: format!("AI review failed: {detail}"),
                    percent: live_percent,
                });
                return catbus_failed_with_usage(&detail, &run.stderr, started_at, &meter);
            }
            if run.status_code != Some(0) {
                let detail = last_nonempty_line(&run.stderr)
                    .or_else(|| last_nonempty_line(&run.stdout))
                    .unwrap_or_else(|| format!("catbus-agent exited with status {:?}", run.status_code));
                progress(&WorkflowProgress {
                    step: "error".to_owned(),
                    message: format!("AI review failed: {detail}"),
                    percent: live_percent,
                });
                return catbus_failed_with_usage(&detail, &run.stderr, started_at, &meter);
            }
            run.stdout.trim().clone_into(&mut answer);
            if answer.is_empty() {
                progress(&WorkflowProgress {
                    step: "error".to_owned(),
                    message: "AI review failed: catbus-agent returned an empty review".to_owned(),
                    percent: live_percent,
                });
                return catbus_failed_with_usage(
                    "catbus-agent returned an empty review",
                    &run.stderr,
                    started_at,
                    &meter,
                );
            }
            let missing_now = review::missing_coverage(&answer, &chunk.files);
            if missing_now.is_empty() || attempt == 1 {
                break;
            }
            missing = missing_now;
            progress(&WorkflowProgress {
                step: "coverage".to_owned(),
                message: format!("Retrying chunk {chunk_number}/{} for uncovered files", chunks.len()),
                percent: chunk_end,
            });
        }
        if chunks.len() > 1 {
            answers.push(format!("## Chunk {chunk_number}/{}\n\n{answer}", chunks.len()));
        } else {
            answers.push(answer.clone());
        }
        for finding in review::parse_findings(&answer) {
            if !findings.contains(&finding) {
                findings.push(finding);
            }
        }
        match review::parse_verdict(&answer) {
            "request changes" => any_request_changes = true,
            "approve" => any_approve = true,
            _ => {}
        }
        progress(&WorkflowProgress {
            step: "reviewing".to_owned(),
            message: format!("Reviewed chunk {chunk_number}/{}", chunks.len()),
            percent: next_percent,
        });
    }
    let blocking = findings
        .iter()
        .any(|finding| matches!(finding.severity.as_str(), "important" | "pre_existing"));
    let verdict = if any_request_changes || blocking {
        "request changes"
    } else if any_approve {
        "approve"
    } else {
        "unknown"
    };
    let clean = verdict == "approve" && !blocking;
    let review = truncate_chars(&answers.join("\n\n---\n\n"), 64_000);
    progress(&WorkflowProgress {
        step: "finishing".to_owned(),
        message: "Finalizing internal review".to_owned(),
        percent: 99,
    });
    let mut outputs = serde_json::json!({
        "review": review,
        "verdict": verdict,
        "clean": clean,
        "findings": findings,
        "note": ""
    });
    meter.apply_outputs(&mut outputs);
    JobOutcome {
        status: WorkflowTargetStatus::Success,
        summary: format!("Internal review: {verdict}"),
        stdout: review,
        stderr: truncate_chars(&stderr_all, 32_000),
        outputs,
        steps: Vec::new(),
        runtime: Some("catbus-agent".to_owned()),
        exit_code: last_exit_code,
        started_at,
        finished_at: now_unix(),
        outbound,
        approval: None,
        resume: None,
    }
}

#[derive(Clone, Default)]
struct ReviewMeter {
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
    spent: BTreeMap<String, f64>,
    max_budgets: BTreeMap<String, f64>,
}

impl ReviewMeter {
    fn new(max_budgets: BTreeMap<String, f64>) -> Self {
        Self {
            max_budgets,
            ..Self::default()
        }
    }

    fn budget_usage_json(&self) -> Vec<Value> {
        let mut currencies = std::collections::BTreeSet::new();
        for currency in self.max_budgets.keys().chain(self.spent.keys()) {
            currencies.insert(currency.clone());
        }
        currencies
            .into_iter()
            .map(|currency| {
                let max = self.max_budgets.get(&currency).copied().unwrap_or(0.0);
                let spent = self.spent.get(&currency).copied().unwrap_or(0.0);
                serde_json::json!({
                    "currency": currency,
                    "spent_micros": amount_to_micros(spent),
                    "max_micros": amount_to_micros(max),
                })
            })
            .collect()
    }

    fn apply_outputs(&self, outputs: &mut Value) {
        if let Some(map) = outputs.as_object_mut() {
            map.insert("input_tokens".to_owned(), serde_json::json!(self.input_tokens));
            map.insert("output_tokens".to_owned(), serde_json::json!(self.output_tokens));
            map.insert(
                "cache_read_tokens".to_owned(),
                serde_json::json!(self.cache_read_tokens),
            );
            map.insert(
                "cache_write_tokens".to_owned(),
                serde_json::json!(self.cache_write_tokens),
            );
            map.insert("budget_usage".to_owned(), serde_json::json!(self.budget_usage_json()));
        }
    }
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]
fn amount_to_micros(amount: f64) -> u64 {
    if !amount.is_finite() || amount <= 0.0 {
        0
    } else {
        (amount * 1_000_000.0).round().clamp(0.0, u64::MAX as f64) as u64
    }
}

fn catbus_failed_with_usage(message: &str, stderr: &str, started_at: u64, meter: &ReviewMeter) -> JobOutcome {
    let mut outcome = catbus_failed(message, stderr, started_at);
    meter.apply_outputs(&mut outcome.outputs);
    outcome
}

fn catbus_failed(message: &str, stderr: &str, started_at: u64) -> JobOutcome {
    JobOutcome {
        status: WorkflowTargetStatus::Failed,
        summary: format!("AI review failed: {}", truncate_chars(message, 240)),
        stdout: String::new(),
        stderr: truncate_chars(stderr, 32_000),
        outputs: empty_outputs(),
        steps: Vec::new(),
        runtime: Some("catbus-agent".to_owned()),
        exit_code: None,
        started_at,
        finished_at: now_unix(),
        outbound: vec![ScriptAuditRecord {
            provider: "catbus".to_owned(),
            method: "POST".to_owned(),
            route: "catbus-agent review".to_owned(),
            status: None,
            outcome: "error".to_owned(),
            error: Some(truncate_chars(message, 500)),
        }],
        approval: None,
        resume: None,
    }
}

fn catbus_verdict(answer: &str) -> &'static str {
    let lower = answer.to_ascii_lowercase();
    if lower.contains("verdict: with findings") || lower.contains("verdict: findings") {
        "with findings"
    } else if lower.contains("verdict: clean") {
        "clean"
    } else {
        "unknown"
    }
}

fn last_nonempty_line(text: &str) -> Option<String> {
    text.lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(|line| truncate_chars(line, 500))
}

const PLOUF_SKILL: &str = "\
## Plouf code graph skill

The Plouf tool is enabled together with this skill. Use Plouf to orient
before reading files blindly:

- On first use in a repository, or after large refactors, run Plouf with
  {\"action\":\"index\"} from the repository root to build/refresh the graph index.
- Use Plouf orient/find/sig/body/callers/uses/missing to locate definitions and
  understand blast radius before editing or reporting a finding.
- Use Plouf twin and tests to find duplicated behaviour and existing test coverage.
- Use Plouf grep when you need a symbol-aware search; fall back to Grep/Read for
  non-code files or when the index is unavailable.
- If plouf-rs is missing or the index cannot be built, fall back to Read, Grep,
  and FileTree instead of retrying the same failing Plouf call.
";

pub(crate) fn catbus_identity(connector: &AiConnector) -> String {
    let tools = connector.allowed_tools.join(", ");
    let prompt = connector.system_prompt.trim();
    let mut identity = if tools.is_empty() {
        format!("---\nAllowedTools:\n---\n{prompt}\n")
    } else {
        format!("---\nAllowedTools: {tools}\n---\n{prompt}\n")
    };
    if connector.allowed_tools.iter().any(|tool| tool == "Plouf") {
        identity.push('\n');
        identity.push_str(PLOUF_SKILL);
    }
    identity
}

fn catbus_prompt(inputs: &BTreeMap<String, String>) -> String {
    let mut prompt = inputs
        .get("review_prompt")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_CATBUS_REVIEW_PROMPT)
        .to_owned();
    prompt.push_str("\n\n");
    if let Some(title) = inputs
        .get("title")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        prompt.push_str("Title: ");
        prompt.push_str(title);
        prompt.push('\n');
    }
    if let Some(description) = inputs
        .get("description")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        prompt.push_str("Description:\n");
        prompt.push_str(description);
        prompt.push('\n');
    }
    prompt.push_str("\nDiff:\n");
    prompt.push_str(inputs.get("diff").map_or("", String::as_str).trim());
    prompt.push('\n');
    prompt
}

struct CatbusRun {
    status_code: Option<i32>,
    timed_out: bool,
    stdout: String,
    stderr: String,
}

fn run_catbus_agent(connector: &AiConnector, inputs: &BTreeMap<String, String>) -> Result<CatbusRun, String> {
    let no_budgets = BTreeMap::new();
    run_catbus_agent_prompt(
        connector,
        &catbus_prompt(inputs),
        connector.timeout_secs.clamp(10, 600),
        &no_budgets,
        None,
        &mut |_, _| {},
    )
}

fn run_catbus_agent_prompt(
    connector: &AiConnector,
    prompt_text: &str,
    timeout_secs: u64,
    budgets: &BTreeMap<String, f64>,
    working_dir: Option<&Path>,
    on_event: &mut dyn FnMut(&str, &str),
) -> Result<CatbusRun, String> {
    let timeout_secs = timeout_secs.clamp(10, 7200);
    let dir = std::env::temp_dir().join(format!("source-stove-catbus-{}", random_hex(16)?));
    fs::create_dir_all(&dir).map_err(|error| format!("create catbus temp dir: {error}"))?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
        .map_err(|error| format!("protect catbus temp dir: {error}"))?;
    let result = (|| -> Result<CatbusRun, String> {
        let identity_path = dir.join("identity.md");
        let tools_path = dir.join("tools.json");
        let sessions_dir = dir.join("sessions");
        fs::create_dir_all(&sessions_dir).map_err(|error| format!("create catbus session dir: {error}"))?;
        write_private_atomic(&identity_path, catbus_identity(connector).as_bytes())
            .map_err(|error| format!("write catbus identity: {error}"))?;
        let tools_config = serde_json::json!({ "allow": connector.allowed_tools });
        let tools_bytes =
            serde_json::to_vec(&tools_config).map_err(|error| format!("encode catbus tool policy: {error}"))?;
        write_private_atomic(&tools_path, &tools_bytes)
            .map_err(|error| format!("write catbus tool policy: {error}"))?;
        let mut command = Command::new(&connector.binary);
        command
            .arg("--prompt-file")
            .arg("-")
            .arg("--no-tui")
            .arg("--once")
            .arg("--ansi=false")
            .arg("--timeout")
            .arg(timeout_secs.to_string())
            .arg("--identity-file")
            .arg(&identity_path)
            .arg("--tools-config")
            .arg(&tools_path)
            .arg("--gate")
            .arg("open")
            .arg("--session-dir")
            .arg(&sessions_dir)
            .env("CATBUS_RELAY_URL", &connector.relay_url)
            .env("CATBUS_RELAY_TOKEN", &connector.relay_token)
            .env("CATBUS_EVENT_STREAM", "1")
            .env("NO_COLOR", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(work_dir) = working_dir {
            command.arg("--cwd").arg(work_dir).current_dir(work_dir);
        } else {
            command.current_dir(&dir);
        }
        if !budgets.is_empty() {
            let encoded =
                serde_json::to_string(budgets).map_err(|error| format!("encode CATBUS_MAX_BUDGETS: {error}"))?;
            command.env("CATBUS_MAX_BUDGETS", encoded);
        }
        run_command_with_timeout(
            command,
            prompt_text.as_bytes(),
            Duration::from_secs(timeout_secs + 5),
            on_event,
        )
    })();
    let _ = fs::remove_dir_all(&dir);
    result
}

fn read_pipe(mut pipe: impl Read) -> String {
    let mut bytes = Vec::new();
    let _ = pipe.read_to_end(&mut bytes);
    String::from_utf8_lossy(&bytes).into_owned()
}

fn event_text(value: &Value, key: &str) -> String {
    match value.get(key) {
        Some(Value::String(text)) => truncate_chars(text, 500),
        Some(other) => truncate_chars(&other.to_string(), 500),
        None => String::new(),
    }
}

fn event_u64(value: &Value, key: &str) -> u64 {
    value.get(key).and_then(Value::as_u64).unwrap_or(0)
}

#[allow(clippy::too_many_lines)]
fn format_catbus_event(payload: &str) -> Option<(String, String)> {
    let value: Value = serde_json::from_str(payload).ok()?;
    let event = value.get("event").and_then(Value::as_str)?;
    let entry = match event {
        "request" => (
            "request",
            format!(
                "Sending request: {} | attempt {}",
                event_text(&value, "label"),
                event_u64(&value, "attempt")
            ),
        ),
        "response" => (
            "response",
            format!(
                "HTTP {} | {} | attempt {}",
                event_u64(&value, "status"),
                event_text(&value, "content_type"),
                event_u64(&value, "attempt")
            ),
        ),
        "sse_message_start" => (
            "sse",
            format!(
                "message_start | model {} | input {} tokens",
                event_text(&value, "model"),
                event_u64(&value, "input_tokens")
            ),
        ),
        "sse_block_start" => {
            let block = event_text(&value, "block");
            let tool = event_text(&value, "tool");
            let detail = if tool.is_empty() {
                block
            } else {
                format!("{block} {tool}")
            };
            ("sse", format!("content_block_start | {detail}"))
        }
        "sse_delta" => (
            "sse",
            format!(
                "content_block_delta | {} | {}",
                event_text(&value, "block"),
                value.get("text").and_then(Value::as_str).unwrap_or("")
            ),
        ),
        "cost" => {
            let parts = value
                .get("amounts")
                .and_then(Value::as_array)
                .map(|amounts| {
                    amounts
                        .iter()
                        .map(|entry| {
                            format!(
                                "{} {:.6}",
                                event_text(entry, "currency"),
                                entry.get("amount").and_then(Value::as_f64).unwrap_or(0.0)
                            )
                        })
                        .collect::<Vec<_>>()
                        .join(" | ")
                })
                .unwrap_or_default();
            ("cost", format!("Cost so far | {parts}"))
        }
        "usage" => (
            "usage",
            format!(
                "Usage | input {} | output {} | cache_read {} | cache_write {}",
                event_u64(&value, "input_tokens"),
                event_u64(&value, "output_tokens"),
                event_u64(&value, "cache_read_tokens"),
                event_u64(&value, "cache_write_tokens")
            ),
        ),
        "sse_block_stop" => ("sse", "content_block_stop".to_owned()),
        "sse_message_delta" => (
            "sse",
            format!(
                "message_delta | stop_reason {} | output {} tokens",
                event_text(&value, "stop_reason"),
                event_u64(&value, "output_tokens")
            ),
        ),
        "sse_message_stop" => ("sse", "message_stop | reply complete".to_owned()),
        "tool" => ("tool", format!("Using tool {}", event_text(&value, "label"))),
        "tool_result" => (
            "tool_result",
            format!(
                "Tool {} | {} | {} bytes",
                if value.get("ok").and_then(Value::as_bool).unwrap_or(false) {
                    "ok"
                } else {
                    "failed"
                },
                event_text(&value, "label"),
                event_u64(&value, "bytes")
            ),
        ),
        "retry" => (
            "retry",
            if event_u64(&value, "status") == 0 {
                format!(
                    "network error | retrying in {} ms | next attempt {}",
                    event_u64(&value, "wait_ms"),
                    event_u64(&value, "next_attempt")
                )
            } else {
                format!(
                    "HTTP {} | retrying in {} ms | next attempt {}",
                    event_u64(&value, "status"),
                    event_u64(&value, "wait_ms"),
                    event_u64(&value, "next_attempt")
                )
            },
        ),
        "answer" => (
            "answer",
            format!(
                "Reply complete | {} answer chars | {} reasoning chars | {} streamed bytes",
                event_u64(&value, "answer_chars"),
                event_u64(&value, "reasoning_chars"),
                event_u64(&value, "streamed_bytes")
            ),
        ),
        "error" => ("error", format!("Error | {}", event_text(&value, "message"))),
        other => ("event", format!("{other} | {payload}")),
    };
    Some((entry.0.to_owned(), entry.1))
}

fn run_command_with_timeout(
    mut command: Command,
    stdin_data: &[u8],
    timeout: Duration,
    on_event: &mut dyn FnMut(&str, &str),
) -> Result<CatbusRun, String> {
    let mut child = command
        .spawn()
        .map_err(|error| format!("failed to start catbus-agent: {error}"))?;
    let stdin = child.stdin.take();
    let payload = stdin_data.to_vec();
    let writer = thread::spawn(move || {
        if let Some(mut stdin) = stdin {
            let _ = stdin.write_all(&payload);
            let _ = stdin.flush();
        }
    });
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let out_reader = thread::spawn(move || stdout_pipe.map_or_else(String::new, |mut pipe| read_pipe(&mut pipe)));
    let (line_tx, line_rx) = std::sync::mpsc::channel::<String>();
    let err_reader = thread::spawn(move || {
        stderr_pipe.map_or_else(String::new, |pipe| {
            let mut captured = String::new();
            for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                if !line.starts_with("@@CATBUS_EVENT ") {
                    captured.push_str(&line);
                    captured.push('\n');
                }
                let _ = line_tx.send(line);
            }
            captured
        })
    });
    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let mut last_activity = Instant::now();
    let mut last_heartbeat = Instant::now();
    let status = loop {
        while let Ok(line) = line_rx.try_recv() {
            if emit_catbus_stderr_line(&line, on_event) {
                last_activity = Instant::now();
            }
        }
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {}
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = writer.join();
                let _ = out_reader.join();
                let _ = err_reader.join();
                return Err(format!("wait for catbus-agent: {error}"));
            }
        }
        if Instant::now() >= deadline {
            timed_out = true;
            let _ = child.kill();
            break child.wait().ok();
        }
        if last_activity.elapsed() >= Duration::from_secs(15) && last_heartbeat.elapsed() >= Duration::from_secs(15) {
            on_event(
                "heartbeat",
                &format!(
                    "Still waiting for Catbus ({})",
                    format_duration(last_activity.elapsed())
                ),
            );
            last_heartbeat = Instant::now();
        }
        thread::sleep(Duration::from_millis(100));
    };
    while let Ok(line) = line_rx.try_recv() {
        emit_catbus_stderr_line(&line, on_event);
    }
    if timed_out {
        on_event(
            "error",
            &format!("catbus-agent did not finish within {}s", timeout.as_secs()),
        );
    }
    let _ = writer.join();
    let stdout = out_reader.join().unwrap_or_default();
    let stderr = err_reader.join().unwrap_or_default();
    while let Ok(line) = line_rx.try_recv() {
        emit_catbus_stderr_line(&line, on_event);
    }
    Ok(CatbusRun {
        status_code: status.and_then(|exit| exit.code()),
        timed_out,
        stdout,
        stderr,
    })
}

fn parse_usage_message(message: &str) -> (u64, u64, u64, u64) {
    let mut input = 0_u64;
    let mut output = 0_u64;
    let mut cache_read = 0_u64;
    let mut cache_write = 0_u64;
    for part in message.split('|').skip(1) {
        let mut fields = part.split_whitespace();
        let (Some(key), Some(value)) = (fields.next(), fields.next()) else {
            continue;
        };
        let Ok(value) = value.parse::<u64>() else {
            continue;
        };
        match key {
            "input" => input = value,
            "output" => output = value,
            "cache_read" => cache_read = value,
            "cache_write" => cache_write = value,
            _ => {}
        }
    }
    (input, output, cache_read, cache_write)
}

fn parse_cost_message(message: &str, out: &mut BTreeMap<String, f64>) {
    for part in message.split('|').skip(1) {
        let mut fields = part.split_whitespace();
        let (Some(currency), Some(amount)) = (fields.next(), fields.next()) else {
            continue;
        };
        if let Ok(amount) = amount.parse::<f64>()
            && amount.is_finite()
        {
            out.insert(currency.to_owned(), amount);
        }
    }
}

fn emit_catbus_stderr_line(line: &str, on_event: &mut dyn FnMut(&str, &str)) -> bool {
    if let Some(payload) = line.strip_prefix("@@CATBUS_EVENT ") {
        if let Some((kind, message)) = format_catbus_event(payload) {
            on_event(&kind, &message);
        }
        return true;
    }
    if !line.trim().is_empty() {
        on_event("log", line.trim());
        return true;
    }
    false
}

fn format_duration(duration: Duration) -> String {
    let seconds = duration.as_secs();
    if seconds < 60 {
        format!("{seconds}s")
    } else {
        format!("{}m {}s", seconds / 60, seconds % 60)
    }
}

fn summarize_process_text(stdout: &str, stderr: &str, exit_code: Option<i32>) -> String {
    let last_line = |text: &str| {
        text.lines()
            .rev()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map(str::to_owned)
    };
    if let Some(line) = last_line(stdout) {
        return truncate_chars(&line, 240);
    }
    if let Some(line) = last_line(stderr) {
        return truncate_chars(&line, 240);
    }
    match exit_code {
        Some(0) => "completed".to_owned(),
        Some(code) => format!("script exited with status {code}"),
        None => "script was terminated by a signal".to_owned(),
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut truncated = text.chars().take(max_chars).collect::<String>();
    truncated.push_str("\n[truncated]");
    truncated
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{render_template, resolve_template_value};

    #[test]
    fn php_cli_detection_disables_pcre_jit_only_for_php() {
        assert!(super::is_php_cli("/usr/bin/php"));
        assert!(super::is_php_cli("php8.4"));
        assert!(!super::is_php_cli("phpr"));
        assert!(!super::is_php_cli("/usr/local/bin/phpr"));
    }

    #[test]
    fn templates_resolve_inputs_and_step_outputs() {
        let context = json!({
            "inputs": {"title": "Update actions"},
            "steps": {
                "update": {
                    "outputs": {
                        "diff": "diff --git a/x b/x",
                        "has_changes": true,
                        "count": 2
                    }
                }
            }
        });
        assert_eq!(render_template("{{ inputs.title }}", &context), "Update actions");
        assert_eq!(
            render_template("prefix {{ steps.update.outputs.count }}", &context),
            "prefix 2"
        );
        assert_eq!(
            render_template("missing {{ nope.value }} tail", &context),
            "missing  tail"
        );
        assert_eq!(
            resolve_template_value("{{ steps.update.outputs.has_changes }}", &context),
            json!(true)
        );
        assert_eq!(
            resolve_template_value("{{ nope.value }}", &context),
            serde_json::Value::Null
        );
        assert_eq!(
            resolve_template_value("{{ inputs.title }} ({{ steps.update.outputs.count }})", &context),
            json!("Update actions (2)")
        );
    }
}

#[cfg(test)]
mod review_meter_tests {
    use super::{ReviewMeter, amount_to_micros};
    use std::collections::BTreeMap;

    #[test]
    fn review_meter_outputs_tokens_and_budget_micros() {
        let mut budgets = BTreeMap::new();
        budgets.insert("USD".to_owned(), 5.0);
        let mut meter = ReviewMeter::new(budgets);
        meter.input_tokens = 120;
        meter.output_tokens = 34;
        meter.cache_read_tokens = 56;
        meter.cache_write_tokens = 7;
        meter.spent.insert("USD".to_owned(), 0.123_456);
        let mut outputs = serde_json::json!({ "review": "ok" });
        meter.apply_outputs(&mut outputs);
        assert_eq!(outputs["input_tokens"], 120);
        assert_eq!(outputs["output_tokens"], 34);
        let usage = outputs["budget_usage"].as_array().expect("budget usage array");
        assert_eq!(usage.len(), 1);
        assert_eq!(usage[0]["currency"], "USD");
        assert_eq!(usage[0]["spent_micros"], 123_456);
        assert_eq!(usage[0]["max_micros"], 5_000_000);
        assert_eq!(amount_to_micros(f64::NAN), 0);
    }
}

#[cfg(test)]
mod git_credentials_tests {
    use super::{credentials_callback, strip_checkout_credentials};
    use crate::test_support::ScratchDir;

    #[test]
    fn credentials_callback_provides_basic_identity() {
        let mut callback = credentials_callback(Some(("x-access-token".to_owned(), "secret-token".to_owned())));
        let action = gix::credentials::helper::Action::get_for_url("https://example.test/acme/widget.git");
        let outcome = callback(action)
            .expect("credentials callback should succeed")
            .expect("identity should be returned");
        assert_eq!(outcome.identity.username, "x-access-token");
        assert_eq!(outcome.identity.password, "secret-token");
    }

    #[test]
    fn strip_checkout_credentials_cleans_git_config() {
        let scratch = ScratchDir::new("strip-credentials");
        let git_dir = scratch.path().join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();
        let config = git_dir.join("config");
        std::fs::write(
            &config,
            "[remote \"origin\"]\n\turl = https://user:secret-token@host/acme/widget.git\n\tpushurl = https://user:secret-token@host/acme/widget.git\n[http]\n\textraHeader = Authorization: Basic c2VjcmV0\n\tsslVerify = true\n",
        )
        .unwrap();
        strip_checkout_credentials(scratch.path()).unwrap();
        let cleaned = std::fs::read_to_string(&config).unwrap();
        assert!(!cleaned.contains("secret-token"));
        assert!(!cleaned.contains("Authorization"));
        assert!(!cleaned.contains("Basic "));
        assert!(cleaned.contains("url = https://host/acme/widget.git"));
        assert!(cleaned.contains("sslVerify = true"));
    }
}
