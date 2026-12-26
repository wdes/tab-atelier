// SPDX-License-Identifier: MPL-2.0

import { ref } from 'vue'

const knownRoutes = new Set([
  '/',
  '/repositories',
  '/dismissed',
  '/projects',
  '/sources',
  '/email',
  '/workflows',
  '/approvals',
  '/settings',
  '/audit',
])

export type RepositoryItemsKind = 'issues' | 'pull-requests'

export interface RepositoryItemsRoute {
  id: string
  kind: RepositoryItemsKind
}

export function parseRepositoryItemsPath(pathname: string): RepositoryItemsRoute | null {
  const match = /^\/repositories\/([^/]+)\/(issues|pull-requests)$/.exec(pathname)
  if (!match) {
    return null
  }
  return {
    id: decodeURIComponent(match[1]),
    kind: match[2] as RepositoryItemsKind,
  }
}

export function repositoryItemsPath(repositoryId: string, kind: RepositoryItemsKind): string {
  return `/repositories/${encodeURIComponent(repositoryId)}/${kind}`
}

export interface PullRequestRoute {
  id: string
  number: number
}

export function parsePullRequestPath(pathname: string): PullRequestRoute | null {
  const match = /^\/repositories\/([^/]+)\/pull-requests\/(\d+)$/.exec(pathname)
  if (!match) {
    return null
  }
  return {
    id: decodeURIComponent(match[1]),
    number: Number.parseInt(match[2], 10),
  }
}

export function pullRequestPath(repositoryId: string, number: number): string {
  return `/repositories/${encodeURIComponent(repositoryId)}/pull-requests/${number}`
}

export function parseProjectPath(pathname: string): string | null {
  const match = /^\/projects\/([^/]+)$/.exec(pathname)
  return match ? decodeURIComponent(match[1]) : null
}

export function projectPath(projectId: string): string {
  return `/projects/${encodeURIComponent(projectId)}`
}

function normalize(pathname: string): string {
  if (
    knownRoutes.has(pathname) ||
    parseRepositoryItemsPath(pathname) ||
    parsePullRequestPath(pathname) ||
    parseProjectPath(pathname) !== null
  ) {
    return pathname
  }
  return '/'
}

export const currentPath = ref(normalize(window.location.pathname))

/// Set by repository cards to preselect a single repository on the workflows page.
export const workflowSelection = ref<string[]>([])

export function startWorkflowFor(repositoryIds: string[]): void {
  workflowSelection.value = [...repositoryIds]
  navigate('/workflows')
}

if (normalize(window.location.pathname) !== window.location.pathname) {
  window.history.replaceState({}, '', normalize(window.location.pathname))
}

window.addEventListener('popstate', () => {
  currentPath.value = normalize(window.location.pathname)
})

export function navigate(path: string): void {
  const next = normalize(path)
  if (window.location.pathname !== next) {
    window.history.pushState({}, '', next)
  }
  currentPath.value = next
}
