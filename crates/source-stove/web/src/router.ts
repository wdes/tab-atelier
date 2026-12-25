// SPDX-License-Identifier: MPL-2.0

import { ref } from 'vue'

const knownRoutes = new Set([
  '/',
  '/repositories',
  '/dismissed',
  '/projects',
  '/sources',
  '/email',
])

function normalize(pathname: string): string {
  return knownRoutes.has(pathname) ? pathname : '/'
}

export const currentPath = ref(normalize(window.location.pathname))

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
