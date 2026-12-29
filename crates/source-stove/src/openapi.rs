// SPDX-License-Identifier: MPL-2.0

//! Framework-neutral `OpenAPI` 3.1 document for the source-stove API.
//!
//! The document is the input of the web API generator, which runs
//! `openapi-typescript` and the typed facade generator.

use std::collections::BTreeMap;

use serde_json::json;
use tab_atelier_api::openapi::{Route, SpecInfo, json};

use crate::audit::AuditEntry;
use crate::data::{
    CloneRootTestResponse, ImapAccountView, InternalReviewsResponse, LabelsResponse, MilestoneResponse,
    MilestonesResponse, ProjectView, PullRequestApprovalsResponse, PullRequestAssigneesResponse, PullRequestDetailView,
    PullRequestFileRenderResponse, PullRequestFileTextResponse, PullRequestReviewActionResponse,
    PullRequestReviewResponse, RenderPullRequestFileRequest, RepositoryView, ReviewPromptsResponse, SourceView,
    TitleResponse, UserSettingsView, WorkerSettingsResponse, WorkflowApproval, WorkflowApprovalView, WorkflowRun,
};
use crate::providers::{ActionJob, ActionRunsPage, ProviderDescriptor};
use crate::routes::{
    ApprovalDecisionRequest, CloneRootRequest, CreateImap, CreateSource, FolderSelection, LoginRequest, MeResponse,
    Overview, ProjectName, PullRequestReviewActionRequest, ReplaceSourceToken, RepositoryIssuesResponse,
    RepositoryPullRequestsResponse, RunWorkflowRequest, SaveAiConnectorRequest, SetLabelsRequest, SetMilestoneRequest,
    SetPullRequestReviewRequest, SetReviewPromptsRequest, SetTitleRequest, StartInternalReviewRequest,
    UpdateSettingsRequest, UpdateSource,
};
use crate::workers::WorkerInfo;
use crate::workflows::WorkflowDescriptor;

/// Specification metadata shared by the served document and generators.
#[must_use]
pub fn info() -> SpecInfo {
    SpecInfo {
        title: "source-stove",
        description: "Source Stove provider, workflow, approval and repository review API.",
        version: env!("CARGO_PKG_VERSION").to_owned(),
        license: ("MPL-2.0", "https://www.mozilla.org/en-US/MPL/2.0/"),
        servers: vec![("http://127.0.0.1:8090", "Local source-stove")],
        tags: vec![
            ("Auth", "Sign-in and current user."),
            ("Providers", "Available repository providers."),
            ("Repositories", "Enrolled repositories, issue and pull request views."),
            ("Projects", "Project grouping."),
            ("Sources", "Provider accounts."),
            ("IMAP", "Email connector accounts and folding."),
            ("Workflows", "Workflow actions and runs."),
            ("Approvals", "Pending user approvals."),
            ("Settings", "User timezone and AI connector."),
            ("Audit", "Outbound provider HTTP audit log."),
            ("Workers", "Workflow worker pool."),
            ("Realtime", "Authenticated live update WebSocket."),
            ("Icons", "Material Design icon paths."),
        ],
        security: Vec::new(),
        security_schemes: json!({
            "sessionCookie": {
                "type": "apiKey",
                "in": "cookie",
                "name": "source_stove_session",
                "description": "Signed session cookie issued by /api/auth/login.",
            }
        }),
    }
}

/// All HTTP operations exposed by the web UI and API.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn routes() -> Vec<Route> {
    vec![
        Route::post("/api/auth/login", "Auth", "Sign in")
            .operation_id("auth.login")
            .body::<LoginRequest>("Username and password")
            .json::<MeResponse>(200, "Signed in")
            .unauthorized(),
        Route::post("/api/auth/logout", "Auth", "Sign out")
            .operation_id("auth.logout")
            .described(204, "Signed out"),
        Route::get("/api/auth/me", "Auth", "Current user")
            .operation_id("auth.me")
            .ok::<MeResponse>("Signed-in user")
            .unauthorized(),
        Route::get("/api/providers", "Providers", "List providers")
            .operation_id("providers.list")
            .ok::<Vec<ProviderDescriptor>>("Providers"),
        Route::get("/api/overview", "Repositories", "Overview")
            .operation_id("overview.get")
            .ok::<Overview>("Projects and repositories"),
        Route::get("/api/repositories", "Repositories", "List repositories")
            .operation_id("repositories.list")
            .ok::<Vec<RepositoryView>>("Enrolled repositories"),
        Route::get(
            "/api/repositories/dismissed",
            "Repositories",
            "List dismissed repositories",
        )
        .operation_id("repositories.dismissed")
        .ok::<Vec<RepositoryView>>("Dismissed repositories"),
        Route::post("/api/repositories/{id}/setup", "Repositories", "Set up repository")
            .operation_id("repositories.setup")
            .ok::<RepositoryView>("Updated repository"),
        Route::post(
            "/api/repositories/{id}/favorite",
            "Repositories",
            "Toggle repository favorite",
        )
        .operation_id("repositories.favorite")
        .ok::<RepositoryView>("Updated repository"),
        Route::post("/api/repositories/{id}/dismiss", "Repositories", "Dismiss repository")
            .operation_id("repositories.dismiss")
            .ok::<RepositoryView>("Updated repository"),
        Route::post("/api/repositories/{id}/restore", "Repositories", "Restore repository")
            .operation_id("repositories.restore")
            .ok::<RepositoryView>("Updated repository"),
        Route::post("/api/repositories/{id}/refresh", "Repositories", "Refresh repository")
            .operation_id("repositories.refresh")
            .ok::<RepositoryView>("Updated repository"),
        Route::get(
            "/api/repositories/{id}/issues",
            "Repositories",
            "List repository issues",
        )
        .operation_id("repositories.issues")
        .ok::<RepositoryIssuesResponse>("Repository issues"),
        Route::get(
            "/api/repositories/{id}/pull-requests",
            "Repositories",
            "List repository pull requests",
        )
        .operation_id("repositories.pullRequests")
        .ok::<RepositoryPullRequestsResponse>("Repository pull requests"),
        Route::get(
            "/api/repositories/{id}/labels",
            "Repositories",
            "List repository label definitions",
        )
        .operation_id("repositories.labels")
        .ok::<LabelsResponse>("Repository labels"),
        Route::get(
            "/api/repositories/{id}/actions",
            "Repositories",
            "List repository workflow runs/pipelines",
        )
        .operation_id("repositories.actions")
        .query_str("offset", "Zero-based run offset")
        .query_str("limit", "Maximum runs to return (1-100)")
        .ok::<ActionRunsPage>("Workflow runs/pipelines"),
        Route::post(
            "/api/repositories/{id}/actions/{run_id}/retry",
            "Repositories",
            "Re-run all failed jobs of a workflow run/pipeline",
        )
        .operation_id("repositories.retryActionRun")
        .ok::<serde_json::Value>("Rerun requested"),
        Route::post(
            "/api/repositories/{id}/actions/{run_id}/jobs/{job_id}/retry",
            "Repositories",
            "Re-run one failed workflow job",
        )
        .operation_id("repositories.retryActionJob")
        .ok::<serde_json::Value>("Rerun requested"),
        Route::get(
            "/api/repositories/{id}/actions/{run_id}/jobs",
            "Repositories",
            "List jobs and steps for one workflow run/pipeline",
        )
        .operation_id("repositories.actionJobs")
        .ok::<Vec<ActionJob>>("Workflow jobs/steps"),
        Route::get(
            "/api/repositories/{id}/milestones",
            "Repositories",
            "List repository milestone definitions",
        )
        .operation_id("repositories.milestones")
        .ok::<MilestonesResponse>("Repository milestones"),
        Route::put(
            "/api/repositories/{id}/issues/{number}/milestone",
            "Repositories",
            "Assign or clear issue milestone",
        )
        .operation_id("repositories.setIssueMilestone")
        .body::<SetMilestoneRequest>("Milestone id, or null to clear")
        .ok::<MilestoneResponse>("Updated milestone"),
        Route::put(
            "/api/repositories/{id}/pull-requests/{number}/milestone",
            "Repositories",
            "Assign or clear pull request milestone",
        )
        .operation_id("repositories.setPullRequestMilestone")
        .body::<SetMilestoneRequest>("Milestone id, or null to clear")
        .ok::<MilestoneResponse>("Updated milestone"),
        Route::get(
            "/api/repositories/{id}/pull-requests/{number}/internal-reviews",
            "Repositories",
            "List internal pull request reviews",
        )
        .operation_id("repositories.internalReviews")
        .ok::<InternalReviewsResponse>("Internal reviews"),
        Route::post(
            "/api/repositories/{id}/pull-requests/{number}/internal-reviews",
            "Repositories",
            "Start an internal pull request review",
        )
        .operation_id("repositories.startInternalReview")
        .body::<StartInternalReviewRequest>("Selected prompt")
        .ok::<WorkflowRun>("Started workflow run"),
        Route::put(
            "/api/repositories/{id}/issues/{number}/labels",
            "Repositories",
            "Replace issue labels",
        )
        .operation_id("repositories.setIssueLabels")
        .body::<SetLabelsRequest>("Labels to apply")
        .ok::<LabelsResponse>("Updated labels"),
        Route::put(
            "/api/repositories/{id}/issues/{number}/title",
            "Repositories",
            "Replace issue title",
        )
        .operation_id("repositories.setIssueTitle")
        .body::<SetTitleRequest>("New title")
        .ok::<TitleResponse>("Updated title"),
        Route::get(
            "/api/repositories/{id}/pull-requests/{number}",
            "Repositories",
            "Pull request detail",
        )
        .operation_id("repositories.pullRequest")
        .ok::<PullRequestDetailView>("Pull request with changed files"),
        Route::get(
            "/api/repositories/{id}/pull-requests/{number}/assignees",
            "Repositories",
            "Resolve pull request assignees",
        )
        .operation_id("repositories.pullRequestAssignees")
        .ok::<PullRequestAssigneesResponse>("Pull request assignees"),
        Route::get(
            "/api/repositories/{id}/pull-requests/{number}/approvals",
            "Repositories",
            "Resolve pull request approvals",
        )
        .operation_id("repositories.pullRequestApprovals")
        .ok::<PullRequestApprovalsResponse>("Pull request approvals"),
        Route::get(
            "/api/repositories/{id}/pull-requests/{number}/image",
            "Repositories",
            "Fetch pull request image file",
        )
        .operation_id("repositories.pullRequestImage")
        .query_str("path", "Repository file path")
        .query_str("git_ref", "Commit SHA or ref of the file version")
        .binary(200, "Raw image file bytes")
        .unauthorized(),
        Route::get(
            "/api/repositories/{id}/pull-requests/{number}/file-text",
            "Repositories",
            "Fetch full UTF-8 pull request file text",
        )
        .operation_id("repositories.pullRequestFileText")
        .query_str("path", "Repository file path")
        .query_str("git_ref", "Commit SHA or ref of the file version")
        .ok::<PullRequestFileTextResponse>("Full UTF-8 file text"),
        Route::post(
            "/api/repositories/{id}/pull-requests/{number}/file-render",
            "Repositories",
            "Render Markdown from a pull request file",
        )
        .operation_id("repositories.renderPullRequestFile")
        .body::<RenderPullRequestFileRequest>("Markdown render mode, rich diff sides and changed line ranges")
        .ok::<PullRequestFileRenderResponse>("Rendered Markdown HTML"),
        Route::put(
            "/api/repositories/{id}/pull-requests/{number}/review",
            "Repositories",
            "Persist pull request file approval",
        )
        .operation_id("repositories.reviewFile")
        .body::<SetPullRequestReviewRequest>("File path, content hash and reviewed state")
        .ok::<PullRequestReviewResponse>("Stored file review state"),
        Route::post(
            "/api/repositories/{id}/pull-requests/{number}/review-action",
            "Repositories",
            "Submit pull request review action",
        )
        .operation_id("repositories.reviewAction")
        .body::<PullRequestReviewActionRequest>("Review action and comment")
        .ok::<PullRequestReviewActionResponse>("Submitted review"),
        Route::put(
            "/api/repositories/{id}/pull-requests/{number}/labels",
            "Repositories",
            "Replace pull request labels",
        )
        .operation_id("repositories.setLabels")
        .body::<SetLabelsRequest>("Labels to apply")
        .ok::<LabelsResponse>("Updated labels"),
        Route::put(
            "/api/repositories/{id}/pull-requests/{number}/title",
            "Repositories",
            "Replace pull request title",
        )
        .operation_id("repositories.setPullRequestTitle")
        .body::<SetTitleRequest>("New title")
        .ok::<TitleResponse>("Updated title"),
        Route::get("/api/projects", "Projects", "List projects")
            .operation_id("projects.list")
            .ok::<Vec<ProjectView>>("Projects"),
        Route::post("/api/projects", "Projects", "Create project")
            .operation_id("projects.create")
            .body::<ProjectName>("Project name")
            .json::<ProjectView>(201, "Created project"),
        Route::patch("/api/projects/{id}", "Projects", "Rename project")
            .operation_id("projects.rename")
            .body::<ProjectName>("New project name")
            .ok::<ProjectView>("Renamed project"),
        Route::delete("/api/projects/{id}", "Projects", "Delete project")
            .operation_id("projects.delete")
            .described(204, "Deleted project"),
        Route::post(
            "/api/projects/{project_id}/repositories/{repository_id}",
            "Projects",
            "Assign repository to project",
        )
        .operation_id("projects.assign")
        .ok::<RepositoryView>("Updated repository"),
        Route::delete(
            "/api/projects/{project_id}/repositories/{repository_id}",
            "Projects",
            "Unassign repository from project",
        )
        .operation_id("projects.unassign")
        .ok::<RepositoryView>("Updated repository"),
        Route::get("/api/sources", "Sources", "List sources")
            .operation_id("sources.list")
            .ok::<Vec<SourceView>>("Sources"),
        Route::post("/api/sources", "Sources", "Create source")
            .operation_id("sources.create")
            .body::<CreateSource>("Source credentials")
            .json::<SourceView>(201, "Created source"),
        Route::patch("/api/sources/{id}", "Sources", "Update source")
            .operation_id("sources.update")
            .body::<UpdateSource>("Source changes")
            .ok::<SourceView>("Updated source"),
        Route::put("/api/sources/{id}/token", "Sources", "Replace source token")
            .operation_id("sources.replaceToken")
            .body::<ReplaceSourceToken>("New token")
            .ok::<SourceView>("Updated source"),
        Route::delete("/api/sources/{id}", "Sources", "Delete source")
            .operation_id("sources.delete")
            .described(204, "Deleted source"),
        Route::post("/api/sources/{id}/sync", "Sources", "Sync source")
            .operation_id("sources.sync")
            .ok::<SourceView>("Synced source"),
        Route::post(
            "/api/sources/{id}/token-scopes/refresh",
            "Sources",
            "Refresh token scopes",
        )
        .operation_id("sources.refreshScopes")
        .ok::<SourceView>("Updated source"),
        Route::get("/api/imap", "IMAP", "List IMAP accounts")
            .operation_id("imap.list")
            .ok::<Vec<ImapAccountView>>("IMAP accounts"),
        Route::post("/api/imap", "IMAP", "Create IMAP account")
            .operation_id("imap.create")
            .body::<CreateImap>("IMAP credentials")
            .json::<ImapAccountView>(201, "Created IMAP account"),
        Route::post("/api/imap/{id}/poll", "IMAP", "Poll IMAP account now")
            .operation_id("imap.poll")
            .ok::<ImapAccountView>("Polled IMAP account"),
        Route::get("/api/imap/{id}/folders", "IMAP", "Reload IMAP folders")
            .operation_id("imap.folders")
            .ok::<ImapAccountView>("Account with refreshed folders"),
        Route::put("/api/imap/{id}/folders", "IMAP", "Save selected IMAP folders")
            .operation_id("imap.saveFolders")
            .body::<FolderSelection>("Selected folder paths")
            .ok::<ImapAccountView>("Updated IMAP account"),
        Route::delete("/api/imap/{id}", "IMAP", "Delete IMAP account")
            .operation_id("imap.delete")
            .described(204, "Deleted IMAP account"),
        Route::get("/api/workers", "Workers", "List workers")
            .operation_id("workers.list")
            .ok::<Vec<WorkerInfo>>("Workers"),
        Route::get("/api/ws", "Realtime", "Authenticated live update WebSocket")
            .operation_id("realtime.websocket")
            .described(101, "Switching protocols to the authenticated WebSocket stream")
            .unauthorized(),
        Route::get("/api/audit", "Audit", "Latest outbound provider requests")
            .operation_id("audit.list")
            .ok::<Vec<AuditEntry>>("Audit entries"),
        Route::get("/api/settings", "Settings", "Read settings")
            .operation_id("settings.get")
            .ok::<UserSettingsView>("User settings"),
        Route::put("/api/settings", "Settings", "Update timezone")
            .operation_id("settings.update")
            .body::<UpdateSettingsRequest>("Timezone")
            .ok::<UserSettingsView>("Updated settings"),
        Route::put("/api/settings/ai-connector", "Settings", "Save AI connector")
            .operation_id("settings.saveAiConnector")
            .body::<SaveAiConnectorRequest>("AI connector settings")
            .ok::<UserSettingsView>("Updated settings"),
        Route::delete("/api/settings/ai-connector", "Settings", "Delete AI connector")
            .operation_id("settings.deleteAiConnector")
            .ok::<UserSettingsView>("Updated settings"),
        Route::get("/api/settings/clone-root", "Settings", "Read worker clone folder")
            .operation_id("settings.cloneRoot")
            .ok::<WorkerSettingsResponse>("Worker clone folder"),
        Route::put("/api/settings/clone-root", "Settings", "Save worker clone folder")
            .operation_id("settings.setCloneRoot")
            .body::<CloneRootRequest>("Clone folder path")
            .ok::<WorkerSettingsResponse>("Updated worker clone folder"),
        Route::post(
            "/api/settings/clone-root/test",
            "Settings",
            "Test worker clone folder access",
        )
        .operation_id("settings.testCloneRoot")
        .body::<CloneRootRequest>("Clone folder path")
        .ok::<CloneRootTestResponse>("Worker access probe"),
        Route::get("/api/review-prompts", "Settings", "List internal review prompts")
            .operation_id("settings.reviewPrompts")
            .ok::<ReviewPromptsResponse>("Internal review prompts"),
        Route::put("/api/review-prompts", "Settings", "Replace internal review prompts")
            .operation_id("settings.saveReviewPrompts")
            .body::<SetReviewPromptsRequest>("Review prompts")
            .ok::<ReviewPromptsResponse>("Saved review prompts"),
        Route::get("/api/icons", "Icons", "Material Design icon paths")
            .operation_id("icons.list")
            .ok::<BTreeMap<String, String>>("Icon path map"),
        Route::get("/api/workflows", "Workflows", "List workflow actions")
            .operation_id("workflows.list")
            .ok::<Vec<WorkflowDescriptor>>("Workflow definitions"),
        Route::get("/api/workflows/runs", "Workflows", "List workflow runs")
            .operation_id("workflows.listRuns")
            .ok::<Vec<WorkflowRun>>("Workflow runs"),
        Route::post("/api/workflows/runs", "Workflows", "Start workflow run")
            .operation_id("workflows.startRun")
            .body::<RunWorkflowRequest>("Workflow, repositories and inputs")
            .json::<WorkflowRun>(202, "Started workflow run"),
        Route::get("/api/workflows/runs/{id}", "Workflows", "Get workflow run")
            .operation_id("workflows.getRun")
            .ok::<WorkflowRun>("Workflow run"),
        Route::get("/api/workflow-approvals", "Approvals", "List waiting approvals")
            .operation_id("approvals.list")
            .ok::<Vec<WorkflowApprovalView>>("Pending approvals"),
        Route::post("/api/workflow-approvals/{id}/decision", "Approvals", "Decide approval")
            .operation_id("approvals.decide")
            .body::<ApprovalDecisionRequest>("Approve or refuse")
            .ok::<WorkflowApproval>("Updated approval"),
    ]
}

/// The assembled `OpenAPI` document as pretty-printed JSON.
#[must_use]
pub fn json_document() -> String {
    json(&info(), &routes())
}
