// SPDX-License-Identifier: MPL-2.0

/**
 * Escape HTML, then wrap every case-insensitive occurrence of `query` inside
 * `label` in `<mark>` for autocomplete rows.
 */
export function highlightMatch(
  label: string | null | undefined,
  query: string | null | undefined,
): string {
  const safeLabel = escapeHtml(label ?? '')
  if (query === null || query === undefined || query === '') {
    return safeLabel
  }
  const pattern = escapeHtml(String(query)).replace(/[.*+?^${}()|[\]\\]/g, '\\$&')
  if (pattern === '') {
    return safeLabel
  }
  const regex = new RegExp('(' + pattern + ')', 'gi')
  return safeLabel.replace(regex, '<mark>$1</mark>')
}

function escapeHtml(text: string | null | undefined): string {
  return String(text)
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;')
    .replace(/'/g, '&#39;')
}
