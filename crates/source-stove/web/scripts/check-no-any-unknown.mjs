#!/usr/bin/env node
// SPDX-License-Identifier: MPL-2.0
/**
 * Forbid explicit `any` and `unknown` TypeScript types in the UI source.
 * Generated OpenAPI types are post-processed to use JsonValue instead.
 */
import { readdirSync, readFileSync, statSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const __dirname = dirname(fileURLToPath(import.meta.url))
const root = resolve(__dirname, '../src')
const forbidden = /\b(any|unknown)\b/
const problems = []

function visit(directory) {
  for (const entry of readdirSync(directory)) {
    const full = join(directory, entry)
    if (statSync(full).isDirectory()) {
      visit(full)
      continue
    }
    if (!entry.endsWith('.ts') && !entry.endsWith('.vue')) {
      continue
    }
    const lines = readFileSync(full, 'utf8').split('\n')
    lines.forEach((line, index) => {
      if (forbidden.test(line)) {
        problems.push(`${full.slice(root.length + 1)}:${index + 1}: ${line.trim()}`)
      }
    })
  }
}

visit(root)
if (problems.length > 0) {
  console.error('forbidden any/unknown TypeScript type found:')
  for (const problem of problems) {
    console.error(`  ${problem}`)
  }
  process.exit(1)
}
