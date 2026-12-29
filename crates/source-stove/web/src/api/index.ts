// SPDX-License-Identifier: MPL-2.0
/**
 * Source Stove API surface. Every method delegates to the generated OpenAPI
 * facade (`api.gen.ts`) over the typed `ApiClient`, so request and response
 * shapes are checked against `openapi.json`.
 */
import { createApiFacade } from './api.gen'
import { ApiClient } from './authClient'
import { ApiError, errorMessage } from './baseClient'
import type { JsonValue, operations } from './types.gen'
import type { ReviewPrompt } from '../types'

export type { JsonValue }
export { ApiError, errorMessage }

type JsonBody<Op extends { requestBody?: object }> = Op extends {
  requestBody: { content: { 'application/json': infer Body } }
}
  ? Body
  : never

type CreateSourcePayload = JsonBody<operations['sources.create']>
type CreateImapPayload = JsonBody<operations['imap.create']>
type SaveAiConnectorPayload = JsonBody<operations['settings.saveAiConnector']>
type RenderPullRequestFilePayload = JsonBody<operations['repositories.renderPullRequestFile']>

const client = new ApiClient()
const generated = createApiFacade(client)

export const api = {
  login: (username: string, password: string) =>
    generated.auth.login({ body: { username, password } }),
  logout: () => generated.auth.logout(),
  me: () => generated.auth.me(),

  providers: () => generated.providers.list(),
  overview: () => generated.overview.get(),

  repositories: () => generated.repositories.list(),
  dismissedRepositories: () => generated.repositories.dismissed(),
  setupRepository: (id: string) => generated.repositories.setup({ path: { id } }),
  toggleFavoriteRepository: (id: string) => generated.repositories.favorite({ path: { id } }),
  dismissRepository: (id: string) => generated.repositories.dismiss({ path: { id } }),
  restoreRepository: (id: string) => generated.repositories.restore({ path: { id } }),
  refreshRepository: (id: string) => generated.repositories.refresh({ path: { id } }),
  repositoryIssues: (id: string) => generated.repositories.issues({ path: { id } }),
  repositoryPullRequests: (id: string) => generated.repositories.pullRequests({ path: { id } }),
  repositoryLabels: (id: string) => generated.repositories.labels({ path: { id } }),
  repositoryMilestones: (id: string) => generated.repositories.milestones({ path: { id } }),
  repositoryActionRuns: (id: string, offset: number, limit: number) =>
    generated.repositories.actions({ path: { id }, query: { offset: String(offset), limit: String(limit) } }),
  repositoryActionJobs: (id: string, runId: string) =>
    generated.repositories.actionJobs({ path: { id, run_id: runId } }),
  retryRepositoryActionRun: (id: string, runId: string) =>
    generated.repositories.retryActionRun({ path: { id, run_id: runId } }),
  retryRepositoryActionJob: (id: string, runId: string, jobId: string) =>
    generated.repositories.retryActionJob({ path: { id, run_id: runId, job_id: jobId } }),
  repositoryPullRequest: (id: string, number: number) =>
    generated.repositories.pullRequest({ path: { id, number: String(number) } }),
  pullRequestFileText: (id: string, number: number, path: string, gitRef: string) =>
    generated.repositories.pullRequestFileText({
      path: { id, number: String(number) },
      query: { path, git_ref: gitRef },
    }),
  renderPullRequestFile: (id: string, number: number, body: RenderPullRequestFilePayload) =>
    generated.repositories.renderPullRequestFile({
      path: { id, number: String(number) },
      body,
    }),
  setPullRequestFileReview: (
    id: string,
    number: number,
    path: string,
    hash: string,
    reviewed: boolean,
  ) =>
    generated.repositories.reviewFile({
      path: { id, number: String(number) },
      body: { path, hash, reviewed },
    }),
  submitPullRequestReviewAction: (
    id: string,
    number: number,
    action: string,
    body: string,
    assignSelf = false,
  ) =>
    generated.repositories.reviewAction({
      path: { id, number: String(number) },
      body: { action, body, assign_self: assignSelf },
    }),

  setPullRequestLabels: (id: string, number: number, labels: string[]) =>
    generated.repositories.setLabels({
      path: { id, number: String(number) },
      body: { labels },
    }),

  setIssueLabels: (id: string, number: number, labels: string[]) =>
    generated.repositories.setIssueLabels({
      path: { id, number: String(number) },
      body: { labels },
    }),

  setPullRequestMilestone: (id: string, number: number, milestoneId: number | null) =>
    generated.repositories.setPullRequestMilestone({
      path: { id, number: String(number) },
      body: { milestone_id: milestoneId },
    }),

  setIssueMilestone: (id: string, number: number, milestoneId: number | null) =>
    generated.repositories.setIssueMilestone({
      path: { id, number: String(number) },
      body: { milestone_id: milestoneId },
    }),

  setPullRequestTitle: (id: string, number: number, title: string) =>
    generated.repositories.setPullRequestTitle({
      path: { id, number: String(number) },
      body: { title },
    }),

  setIssueTitle: (id: string, number: number, title: string) =>
    generated.repositories.setIssueTitle({
      path: { id, number: String(number) },
      body: { title },
    }),

  reviewPrompts: () => generated.settings.reviewPrompts({}),

  saveReviewPrompts: (prompts: ReviewPrompt[]) =>
    generated.settings.saveReviewPrompts({ body: { prompts } }),

  pullRequestInternalReviews: (id: string, number: number) =>
    generated.repositories.internalReviews({
      path: { id, number: String(number) },
    }),

  startPullRequestInternalReview: (id: string, number: number, promptId: string) =>
    generated.repositories.startInternalReview({
      path: { id, number: String(number) },
      body: { prompt_id: promptId },
    }),

  pullRequestAssignees: (id: string, number: number) =>
    generated.repositories.pullRequestAssignees({
      path: { id, number: String(number) },
    }),

  pullRequestApprovals: (id: string, number: number) =>
    generated.repositories.pullRequestApprovals({
      path: { id, number: String(number) },
    }),

  projects: () => generated.projects.list(),
  createProject: (name: string) => generated.projects.create({ body: { name } }),
  renameProject: (id: string, name: string) =>
    generated.projects.rename({ path: { id }, body: { name } }),
  deleteProject: (id: string) => generated.projects.delete({ path: { id } }),
  assignRepository: (projectId: string, repositoryId: string) =>
    generated.projects.assign({ path: { project_id: projectId, repository_id: repositoryId } }),
  unassignRepository: (projectId: string, repositoryId: string) =>
    generated.projects.unassign({ path: { project_id: projectId, repository_id: repositoryId } }),

  sources: () => generated.sources.list(),
  createSource: (payload: CreateSourcePayload) => generated.sources.create({ body: payload }),
  syncSource: (id: string) => generated.sources.sync({ path: { id } }),
  changeSourceToken: (id: string, token: string) =>
    generated.sources.replaceToken({ path: { id }, body: { token } }),
  refreshSourceScopes: (id: string) => generated.sources.refreshScopes({ path: { id } }),
  deleteSource: (id: string) => generated.sources.delete({ path: { id } }),

  imapAccounts: () => generated.imap.list(),
  createImap: (payload: CreateImapPayload) => generated.imap.create({ body: payload }),
  pollImap: (id: string) => generated.imap.poll({ path: { id } }),
  refreshImapFolders: (id: string) => generated.imap.folders({ path: { id } }),
  saveImapFolders: (id: string, selected: string[]) =>
    generated.imap.saveFolders({ path: { id }, body: { selected } }),
  deleteImap: (id: string) => generated.imap.delete({ path: { id } }),

  workers: () => generated.workers.list(),
  audit: () => generated.audit.list(),

  settings: () => generated.settings.get(),
  updateSettings: (timezone: string) => generated.settings.update({ body: { timezone } }),
  saveAiConnector: (payload: SaveAiConnectorPayload) =>
    generated.settings.saveAiConnector({ body: payload }),
  deleteAiConnector: () => generated.settings.deleteAiConnector(),
  cloneRootSettings: () => generated.settings.cloneRoot({}),
  setCloneRoot: (path: string) => generated.settings.setCloneRoot({ body: { path } }),
  testCloneRoot: (path: string) => generated.settings.testCloneRoot({ body: { path } }),

  icons: () => generated.icons.list(),

  workflows: () => generated.workflows.list(),
  workflowRuns: () => generated.workflows.listRuns(),
  runWorkflow: (workflowId: string, repositoryIds: string[], inputs: Record<string, string>) =>
    generated.workflows.startRun({
      body: { workflow_id: workflowId, repository_ids: repositoryIds, inputs },
    }),
  workflowRun: (id: string) => generated.workflows.getRun({ path: { id } }),
  workflowApprovals: () => generated.approvals.list(),
  decideWorkflowApproval: (id: string, decision: 'approve' | 'refuse') =>
    generated.approvals.decide({ path: { id }, body: { decision } }),
}
