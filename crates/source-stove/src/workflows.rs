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
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};

use serde::Serialize;
use serde_json::{Map, Value};

use crate::util::{random_hex, write_private_atomic};

/// Description of one workflow input rendered by the UI.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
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
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WorkflowOutputDescriptor {
    pub name: &'static str,
    pub label: &'static str,
    /// `text`, `boolean`, `number` or `json`.
    pub kind: &'static str,
    pub description: &'static str,
}

/// One workflow-to-workflow call inside a composite workflow.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WorkflowStepDefinition {
    pub id: &'static str,
    pub workflow_id: &'static str,
    pub inputs: &'static [WorkflowInputBinding],
}

/// Maps a child workflow input to a template resolved against the caller's
/// context (`{{ inputs.title }}`, `{{ steps.update.outputs.diff }}`).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WorkflowInputBinding {
    pub name: &'static str,
    pub template: &'static str,
}

/// Maps a composite workflow output to a template resolved after all steps ran.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WorkflowOutputBinding {
    pub name: &'static str,
    pub template: &'static str,
}

/// Public workflow metadata exposed by `GET /api/workflows`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WorkflowDescriptor {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub language: &'static str,
    /// `script` for PHP script workflows, `workflow` for composite workflows.
    pub kind: &'static str,
    pub script_name: Option<&'static str>,
    pub providers: &'static [&'static str],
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

const COMPOSITE_STEPS: &[WorkflowStepDefinition] = &[
    WorkflowStepDefinition {
        id: "update",
        workflow_id: "update-gh-actions",
        inputs: &[],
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
];

static SYSTEM_WORKFLOWS: &[SystemWorkflow] = &[
    SystemWorkflow {
        descriptor: WorkflowDescriptor {
            id: "update-gh-actions-pr",
            name: "Update GitHub Actions and open PR",
            description: "Run the GitHub Actions updater to generate a diff, then call the open-pr workflow to open a pull request with that diff.",
            language: "php",
            kind: "workflow",
            script_name: None,
            providers: &["github"],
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
            inputs: NO_INPUTS,
            outputs: UPDATE_OUTPUTS,
            steps: NO_STEPS,
            output_bindings: NO_BINDINGS,
        },
        kind: WorkflowKind::Script {
            script_name: "update-github-actions.php",
            script: include_str!("../scripts/actions/update-github-actions.php"),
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
            script: include_str!("../scripts/actions/open-pr.php"),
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
            script: include_str!("../scripts/actions/validate-yaml.php"),
        },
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
            WorkflowKind::Composite { .. } => None,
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

/// Result of one script process plus its structured outputs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptRunResult {
    pub runtime: String,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub success: bool,
    pub outputs: Value,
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
    let result = (|| {
        write_private_atomic(&script_path, script.as_bytes())?;
        let rendered = serde_json::to_vec(context).map_err(|error| format!("serialize workflow context: {error}"))?;
        write_private_atomic(&context_path, &rendered)?;
        let mut result = run_php(&dir, &script_path, &context_path, &output_path)?;
        result.outputs = read_outputs(&output_path, result.success, workflow.descriptor.id)?;
        Ok(result)
    })();
    let _ = fs::remove_dir_all(&dir);
    result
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

fn run_php(dir: &Path, script: &Path, context: &Path, output_path: &Path) -> Result<ScriptRunResult, String> {
    let binaries = php_binaries();
    let mut last_error = None;
    for (index, binary) in binaries.iter().enumerate() {
        let output = Command::new(binary)
            .arg(script)
            .arg(context)
            .arg(output_path)
            .current_dir(dir)
            .stdin(Stdio::null())
            .env("SOURCE_STOVE_CONTEXT", context)
            .env("SOURCE_STOVE_OUTPUT_FILE", output_path)
            .env("SOURCE_STOVE_WORKFLOW_SCRIPT", script)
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
/// paths render as an empty string (matching the forgiving templater).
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{render_template, resolve_template_value};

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
