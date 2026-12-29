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

export function parseRepositoryActionsPath(pathname: string): string | null {
  const match = /^\/repositories\/([^/]+)\/actions$/.exec(pathname)
  return match ? decodeURIComponent(match[1]) : null
}

export function repositoryActionsPath(repositoryId: string): string {
  return `/repositories/${encodeURIComponent(repositoryId)}/actions`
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
    parseRepositoryActionsPath(pathname) !== null ||
    parseProjectPath(pathname) !== null
  ) {
    return pathname
  }
  return '/'
}

interface StoveHistoryState {
  back?: string | null
  current?: string
}

function readHistoryState(): StoveHistoryState {
  const state: StoveHistoryState | null = window.history.state as StoveHistoryState | null
  return state ?? {}
}

const initialPath = normalize(window.location.pathname)
const initialState = readHistoryState()
if (initialPath !== window.location.pathname || typeof initialState.back === 'undefined') {
  window.history.replaceState(
    { ...initialState, back: initialState.back ?? null, current: initialPath },
    '',
    initialPath,
  )
}

export const currentPath = ref(initialPath)

/// Set by repository cards to preselect a single repository on the workflows page.
export const workflowSelection = ref<string[]>([])

export function startWorkflowFor(repositoryIds: string[]): void {
  workflowSelection.value = [...repositoryIds]
  navigate('/workflows')
}

window.addEventListener('popstate', () => {
  currentPath.value = normalize(window.location.pathname)
})

export function navigate(path: string): void {
  const next = normalize(path)
  if (window.location.pathname === next) {
    // Same-path navigations replace the current entry instead of stacking
    // duplicate history entries (mirrors the history-dedup rule).
    window.history.replaceState({ ...readHistoryState(), current: next }, '', next)
    currentPath.value = next
    return
  }
  window.history.pushState({ back: window.location.pathname, current: next }, '', next)
  currentPath.value = next
}

/**
 * History-aware back used by the shared BackButton.
 *
 * Prefer the real previous browser history entry so the user returns to the
 * exact URL they came from (e.g. the repository PR list with its scroll and
 * state). On a first in-app entry / deep link there is nothing to go back to
 * inside the SPA, so fall back to the canonical parent route.
 */
export function goBack(fallback: string): void {
  const back = readHistoryState().back
  if (typeof back === 'string' && back !== '') {
    window.history.back()
    return
  }
  navigate(fallback)
}
