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
])

function normalize(pathname: string): string {
  return knownRoutes.has(pathname) ? pathname : '/'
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
