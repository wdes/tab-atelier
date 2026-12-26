// SPDX-License-Identifier: MPL-2.0

import { ref } from 'vue'

export type Theme = 'auto' | 'light' | 'dark'
export type ResolvedTheme = 'light' | 'dark'

const STORAGE_KEY = 'source-stove.theme'

function isTheme(value: string | null): value is Theme {
  return value === 'auto' || value === 'light' || value === 'dark'
}

function readStoredTheme(): Theme {
  try {
    const stored = window.localStorage.getItem(STORAGE_KEY)
    if (isTheme(stored)) {
      return stored
    }
  } catch {
    // Private mode or blocked storage: fall back to auto.
  }
  return 'auto'
}

export const theme = ref<Theme>(readStoredTheme())
export const resolvedTheme = ref<ResolvedTheme>('dark')

function systemPrefersDark(): boolean {
  return (
    typeof window.matchMedia === 'function' &&
    window.matchMedia('(prefers-color-scheme: dark)').matches
  )
}

export function applyTheme(): void {
  const preference = theme.value
  const resolved: ResolvedTheme =
    preference === 'auto' ? (systemPrefersDark() ? 'dark' : 'light') : preference
  resolvedTheme.value = resolved
  document.documentElement.setAttribute('data-bs-theme', resolved)
}

export function initTheme(): void {
  applyTheme()
}

export function cycleTheme(): void {
  const order: Theme[] = ['auto', 'light', 'dark']
  const next = order[(order.indexOf(theme.value) + 1) % order.length] ?? 'auto'
  theme.value = next
  try {
    window.localStorage.setItem(STORAGE_KEY, theme.value)
  } catch {
    // Storage is optional; the toggle still works for this page load.
  }
  applyTheme()
}
