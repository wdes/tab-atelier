// SPDX-License-Identifier: MPL-2.0

export interface ProviderDescriptor {
  id: string
  name: string
  default_base_url: string
  token_label: string
  supports_email: boolean
}

export interface SourceView {
  id: string
  provider: string
  provider_name: string
  label: string
  base_url: string
  username: string
  token_set: boolean
  created_at: number
  last_sync_at: number | null
  last_error: string | null
  repository_count: number
}

export interface RepoCounts {
  issues: number | null
  open_prs: number | null
  refreshed_at: number | null
  error: string | null
}

export interface RepositoryView {
  id: string
  source_id: string
  provider: string
  provider_name: string
  source_label: string
  path: string
  name: string
  description: string | null
  web_url: string
  default_branch: string | null
  archived: boolean
  setup: boolean
  dismissed: boolean
  project_id: string | null
  counts: RepoCounts
  last_event_at: number | null
}

export interface ProjectView {
  id: string
  name: string
  created_at: number
  repository_count: number
}

export interface Overview {
  projects: ProjectView[]
  repositories: RepositoryView[]
}

export interface FolderView {
  path: string
  name: string
  selected: boolean
  last_uid: number
  uid_validity: number | null
}

export interface ImapAccountView {
  id: string
  label: string
  host: string
  port: number
  security: string
  username: string
  created_at: number
  last_polled_at: number | null
  last_error: string | null
  folders: FolderView[]
}

export interface Me {
  username: string
}

export interface ActionInputDescriptor {
  name: string
  label: string
  kind: string
  required: boolean
  placeholder: string
  help: string
}

export interface WorkflowOutputDescriptor {
  name: string
  label: string
  kind: string
  description: string
}

export interface WorkflowInputBinding {
  name: string
  template: string
}

export interface WorkflowStepDescriptor {
  id: string
  workflow_id: string
  inputs: WorkflowInputBinding[]
}

export interface WorkflowOutputBinding {
  name: string
  template: string
}

export interface WorkflowDescriptor {
  id: string
  name: string
  description: string
  language: string
  kind: 'script' | 'workflow'
  script_name: string | null
  providers: string[]
  inputs: ActionInputDescriptor[]
  outputs: WorkflowOutputDescriptor[]
  steps: WorkflowStepDescriptor[]
  output_bindings: WorkflowOutputBinding[]
}

export interface WorkflowStepResult {
  step_id: string
  workflow_id: string
  status: 'success' | 'failed' | 'skipped'
  summary: string
  stdout: string
  stderr: string
  outputs: Record<string, unknown>
  runtime: string | null
  exit_code: number | null
  started_at: number
  finished_at: number
  steps: WorkflowStepResult[]
}

export interface WorkflowTargetResult {
  repository_id: string
  repository_path: string
  provider: string
  status: 'success' | 'failed' | 'skipped'
  summary: string
  stdout: string
  stderr: string
  outputs: Record<string, unknown>
  steps: WorkflowStepResult[]
  runtime: string | null
  exit_code: number | null
  started_at: number
  finished_at: number
}

export interface WorkflowRun {
  id: string
  workflow_id: string
  workflow_name: string
  status: 'running' | 'success' | 'partial' | 'failed'
  total: number
  repository_ids: string[]
  inputs: Record<string, string>
  created_at: number
  finished_at: number | null
  results: WorkflowTargetResult[]
}

export interface Person {
  name: string
  username: string
  avatar_url: string | null
}

export interface LabelItem {
  name: string
  color: string | null
}

export interface IssueItem {
  number: number
  title: string
  web_url: string
  labels: LabelItem[]
  assignees: Person[]
  created_at: string | null
}

export interface PullRequestItem {
  number: number
  title: string
  web_url: string
  labels: LabelItem[]
  assignees: Person[]
  approvals: Person[]
  is_draft: boolean
  target_branch: string
  created_at: string
}

export interface RepositoryIssuesResponse {
  repository: RepositoryView
  issues: IssueItem[]
}

export interface RepositoryPullRequestsResponse {
  repository: RepositoryView
  pull_requests: PullRequestItem[]
}

export interface UserSettings {
  timezone: string
}

export interface AuditActor {
  kind: 'user' | 'automation'
  user_id: string | null
}

export interface AuditEntry {
  id: string
  provider: string
  route: string
  actor: AuditActor
  status: number | null
  outcome: string
  error: string | null
  last_action_at: number
}

export interface WorkerInfo {
  id: string
  name: string
  status: string
  last_seen_at: number
}
