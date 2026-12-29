// SPDX-License-Identifier: MPL-2.0
/**
 * Named aliases over the OpenAPI-generated types. The source of truth is
 * `openapi.json` (rendered by `source-stove openapi`), then
 * `scripts/gen-web-api.mjs` regenerates `src/api/types.gen.ts` and the
 * generated facade `src/api/api.gen.ts`.
 */
import type { components, operations } from './api/types.gen'

type Schemas = components['schemas']

export type JsonValue = import('./api/types.gen').JsonValue
export type ProviderDescriptor = Schemas['ProviderDescriptor']
export type SourceView = Schemas['SourceView']
export type RepoCounts = Schemas['RepoCounts']
export type RepositoryView = Schemas['RepositoryView']
export type ProjectView = Schemas['ProjectView']
export type FolderView = Schemas['FolderView']
export type ImapAccountView = Schemas['ImapAccountView']
export type AiConnectorView = Schemas['AiConnectorView']
export type AuditActor = Schemas['AuditActor']
export type AuditActorKind = Schemas['AuditActorKind']
export type AuditEntry = Schemas['AuditEntry']
export type WorkerInfo = Schemas['WorkerInfo']
export type Person = Schemas['Person']
export type LabelItem = Schemas['LabelItem']
export type MilestoneItem = Schemas['MilestoneItem']
export type IssueItem = Schemas['IssueItem']
export type PullRequestItem = Schemas['PullRequestItem']
export type PullRequestFileView = Schemas['PullRequestFileView']
export type PullRequestFileLineRange = Schemas['PullRequestFileLineRange']
export type PullRequestComment = Schemas['PullRequestComment']
export type PullRequestThread = Schemas['PullRequestThread']
export type WorkflowApproval = Schemas['WorkflowApproval']
export type WorkflowApprovalDecision = Schemas['WorkflowApprovalDecision']
export type WorkflowApprovalView = Schemas['WorkflowApprovalView']
export type WorkflowDescriptor = Schemas['WorkflowDescriptor']
export type WorkflowInputDescriptor = Schemas['WorkflowInputDescriptor']
export type WorkflowOutputDescriptor = Schemas['WorkflowOutputDescriptor']
export type WorkflowInputBinding = Schemas['WorkflowInputBinding']
export type WorkflowOutputBinding = Schemas['WorkflowOutputBinding']
export type WorkflowStepDefinition = Schemas['WorkflowStepDefinition']
export type WorkflowStepResult = Schemas['WorkflowStepResult']
export type WorkflowTargetResult = Schemas['WorkflowTargetResult']
export type WorkflowTargetStatus = Schemas['WorkflowTargetStatus']
export type WorkflowRunStatus = Schemas['WorkflowRunStatus']
export type WorkflowRun = Schemas['WorkflowRun']
export type WorkflowRunProgress = Schemas['WorkflowRunProgress']
export type WorkflowLogLine = Schemas['WorkflowLogLine']
export type ReviewPrompt = Schemas['ReviewPrompt']
export type PromptBudget = Schemas['PromptBudget']
export type CloneRootTestResponse = {
  ok: boolean
  path: string
  worker_id: string
  message: string
}
export type WorkerSettingsResponse = {
  clone_root: string
}
export type InternalReviewView = Schemas['InternalReviewView']
export type InternalReviewBudgetUsage = Schemas['InternalReviewBudgetUsage']
export type InternalReviewsResponse = { reviews: InternalReviewView[] }

type JsonResponse<Op extends { responses: object }, Status extends number> = Op['responses'] extends {
  [K in Status]: { content: { 'application/json': infer Body } }
}
  ? Body
  : never

export type Me = JsonResponse<operations['auth.me'], 200>
export type Overview = JsonResponse<operations['overview.get'], 200>
export type RepositoryIssuesResponse = JsonResponse<operations['repositories.issues'], 200>
export type RepositoryPullRequestsResponse = JsonResponse<operations['repositories.pullRequests'], 200>
export type PullRequestDetailView = JsonResponse<operations['repositories.pullRequest'], 200>
export type PullRequestReviewResponse = JsonResponse<operations['repositories.reviewFile'], 200>
export type UserSettings = JsonResponse<operations['settings.get'], 200>

// Compatibility names used by views.
export type ActionInputDescriptor = WorkflowInputDescriptor
export type WorkflowStepDescriptor = WorkflowStepDefinition
export type Settings = UserSettings

export type ActionJob = Schemas['ActionJob']

export type ActionRun = Schemas['ActionRun']

export type ActionStep = Schemas['ActionStep']

export interface ActionRunsPage {
  runs: ActionRun[]
  total?: number | null
  has_more: boolean
}
