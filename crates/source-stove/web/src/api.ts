// SPDX-License-Identifier: MPL-2.0

import type {
  WorkflowDescriptor,
  ImapAccountView,
  Me,
  Overview,
  ProjectView,
  ProviderDescriptor,
  RepositoryIssuesResponse,
  RepositoryPullRequestsResponse,
  RepositoryView,
  SourceView,
  AuditEntry,
  UserSettings,
  WorkerInfo,
  WorkflowRun,
} from './types'

export class ApiError extends Error {
  status: number

  constructor(status: number, message: string) {
    super(message)
    this.name = 'ApiError'
    this.status = status
  }
}

async function request<T>(path: string, options: RequestInit = {}): Promise<T> {
  const headers = new Headers(options.headers)
  if (options.body !== undefined && !headers.has('Content-Type')) {
    headers.set('Content-Type', 'application/json')
  }
  const response = await fetch(path, {
    credentials: 'include',
    ...options,
    headers,
  })
  if (response.status === 204) {
    return undefined as T
  }
  const text = await response.text()
  let payload: unknown = null
  if (text.length > 0) {
    try {
      payload = JSON.parse(text)
    } catch {
      payload = null
    }
  }
  if (!response.ok) {
    const message =
      payload && typeof payload === 'object' && 'error' in payload
        ? String((payload as { error: unknown }).error)
        : `request failed with HTTP ${response.status}`
    throw new ApiError(response.status, message)
  }
  return payload as T
}

function post<T>(path: string, body?: unknown): Promise<T> {
  return request<T>(path, {
    method: 'POST',
    body: body === undefined ? undefined : JSON.stringify(body),
  })
}

function patch<T>(path: string, body: unknown): Promise<T> {
  return request<T>(path, { method: 'PATCH', body: JSON.stringify(body) })
}

function put<T>(path: string, body: unknown): Promise<T> {
  return request<T>(path, { method: 'PUT', body: JSON.stringify(body) })
}

function remove(path: string): Promise<void> {
  return request<void>(path, { method: 'DELETE' })
}

export interface CreateSourcePayload {
  provider: string
  label: string
  base_url: string
  username: string
  token: string
}

export interface CreateImapPayload {
  label: string
  host: string
  port: number
  security: string
  username: string
  password: string
}

export const api = {
  me: () => request<Me>('/api/auth/me'),
  login: (username: string, password: string) =>
    post<Me>('/api/auth/login', { username, password }),
  logout: () => post<void>('/api/auth/logout'),
  providers: () => request<ProviderDescriptor[]>('/api/providers'),
  overview: () => request<Overview>('/api/overview'),
  repositories: () => request<RepositoryView[]>('/api/repositories'),
  dismissedRepositories: () => request<RepositoryView[]>('/api/repositories/dismissed'),
  setupRepository: (id: string) =>
    post<RepositoryView>(`/api/repositories/${encodeURIComponent(id)}/setup`),
  dismissRepository: (id: string) =>
    post<RepositoryView>(`/api/repositories/${encodeURIComponent(id)}/dismiss`),
  restoreRepository: (id: string) =>
    post<RepositoryView>(`/api/repositories/${encodeURIComponent(id)}/restore`),
  refreshRepository: (id: string) =>
    post<RepositoryView>(`/api/repositories/${encodeURIComponent(id)}/refresh`),
  projects: () => request<ProjectView[]>('/api/projects'),
  createProject: (name: string) => post<ProjectView>('/api/projects', { name }),
  renameProject: (id: string, name: string) =>
    patch<ProjectView>(`/api/projects/${encodeURIComponent(id)}`, { name }),
  deleteProject: (id: string) => remove(`/api/projects/${encodeURIComponent(id)}`),
  assignRepository: (projectId: string, repositoryId: string) =>
    post<RepositoryView>(
      `/api/projects/${encodeURIComponent(projectId)}/repositories/${encodeURIComponent(repositoryId)}`,
    ),
  unassignRepository: (projectId: string, repositoryId: string) =>
    remove(
      `/api/projects/${encodeURIComponent(projectId)}/repositories/${encodeURIComponent(repositoryId)}`,
    ),
  sources: () => request<SourceView[]>('/api/sources'),
  createSource: (payload: CreateSourcePayload) => post<SourceView>('/api/sources', payload),
  deleteSource: (id: string) => remove(`/api/sources/${encodeURIComponent(id)}`),
  syncSource: (id: string) => post<SourceView>(`/api/sources/${encodeURIComponent(id)}/sync`),
  imapAccounts: () => request<ImapAccountView[]>('/api/imap'),
  createImap: (payload: CreateImapPayload) => post<ImapAccountView>('/api/imap', payload),
  deleteImap: (id: string) => remove(`/api/imap/${encodeURIComponent(id)}`),
  refreshImapFolders: (id: string) =>
    request<ImapAccountView>(`/api/imap/${encodeURIComponent(id)}/folders`),
  pollImap: (id: string) =>
    post<ImapAccountView>(`/api/imap/${encodeURIComponent(id)}/poll`),
  saveImapFolders: (id: string, selected: string[]) =>
    put<ImapAccountView>(`/api/imap/${encodeURIComponent(id)}/folders`, { selected }),
  workflows: () => request<WorkflowDescriptor[]>('/api/workflows'),
  workflowRuns: () => request<WorkflowRun[]>('/api/workflows/runs'),
  workflowRun: (id: string) =>
    request<WorkflowRun>(`/api/workflows/runs/${encodeURIComponent(id)}`),
  runWorkflow: (workflowId: string, repositoryIds: string[], inputs: Record<string, string>) =>
    post<WorkflowRun>('/api/workflows/runs', {
      workflow_id: workflowId,
      repository_ids: repositoryIds,
      inputs,
    }),
  renderDiff: (diff: string) => post<{ html: string }>('/api/render/diff', { diff }),
  icons: () => request<Record<string, string>>('/api/icons'),
  repositoryIssues: (id: string) =>
    request<RepositoryIssuesResponse>(`/api/repositories/${encodeURIComponent(id)}/issues`),
  repositoryPullRequests: (id: string) =>
    request<RepositoryPullRequestsResponse>(
      `/api/repositories/${encodeURIComponent(id)}/pull-requests`,
    ),
  audit: () => request<AuditEntry[]>('/api/audit'),
  workers: () => request<WorkerInfo[]>('/api/workers'),
  settings: () => request<UserSettings>('/api/settings'),
  updateSettings: (timezone: string) =>
    put<UserSettings>('/api/settings', { timezone }),
}

export function errorMessage(error: unknown): string {
  if (error instanceof Error) {
    return error.message
  }
  return String(error)
}
