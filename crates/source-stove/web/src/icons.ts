// SPDX-License-Identifier: MPL-2.0

import { reactive } from 'vue'
import { api } from './api'

/// Icon paths served by the Rust `material-design-icons` crate.
export const iconSet = reactive<Record<string, string>>({})

export async function loadIcons(): Promise<void> {
  try {
    Object.assign(iconSet, await api.icons())
  } catch {
    // Icons are decorative; the UI remains usable if this request fails.
  }
}

export function iconPath(name: string): string {
  return iconSet[name] ?? ''
}
