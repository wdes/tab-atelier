#!/usr/bin/env node
// SPDX-License-Identifier: MPL-2.0
/**
 * Benchmark the production diff viewer pipeline against unified diff files.
 *
 * Usage:
 *   node scripts/bench-diff-view.mjs <pr.diff>...
 *
 * The PR detail page mounts one DiffView per expanded file, so this script
 * splits a PR diff into files and reports the per-file cost (viewer mount)
 * plus the total cost if every file were expanded.
 */
import { readFileSync } from 'node:fs'
import { basename } from 'node:path'
import { performance } from 'node:perf_hooks'
import { DiffFile } from '@git-diff-view/vue'

const languages = {
  bash: 'bash',
  c: 'c',
  cc: 'cpp',
  cpp: 'cpp',
  css: 'css',
  go: 'go',
  h: 'c',
  hpp: 'cpp',
  htm: 'xml',
  html: 'xml',
  ini: 'ini',
  java: 'java',
  js: 'javascript',
  json: 'json',
  jsx: 'javascript',
  md: 'markdown',
  php: 'php',
  py: 'python',
  rb: 'ruby',
  rs: 'rust',
  scss: 'scss',
  sh: 'bash',
  sql: 'sql',
  toml: 'ini',
  ts: 'typescript',
  tsx: 'typescript',
  vue: 'xml',
  xml: 'xml',
  yaml: 'yaml',
  yml: 'yaml',
}

function languageFor(path) {
  const extension = path.toLowerCase().split('.').pop() ?? ''
  return languages[extension] ?? 'plaintext'
}

function splitFiles(diff) {
  if (diff.includes('diff --git ')) {
    return diff
      .split(/^(?=diff --git )/m)
      .filter((section) => section.startsWith('diff --git '))
      .map((section) => {
        const first = section.split('\n', 1)[0]
        const match = /^diff --git a\/(.+?) b\/(.+?)\s*$/.exec(first)
        return {
          path: match ? match[2] : 'file',
          diff: section,
        }
      })
  }
  return [{ path: basename('file'), diff }]
}

let totalFiles = 0
let totalBytes = 0
let totalMs = 0
let worstFileMs = 0
let worstFilePath = ''
let worstFileBytes = 0

console.log('file\tfiles\tdiff_bytes\tfiles_ms\tworst_file_ms\tworst_file_bytes')
for (const path of process.argv.slice(2)) {
  const raw = readFileSync(path, 'utf8')
  const files = splitFiles(raw)
  let totalForPr = 0
  let worst = 0
  let worstBytes = 0
  let worstPath = ''
  for (const file of files) {
    const name = file.path
    const oldName = name
    const language = languageFor(name)
    const before = performance.now()
    const diffFile = new DiffFile(oldName, '', name, '', [file.diff], language, language)
    diffFile.initTheme('dark')
    diffFile.initRaw()
    diffFile.buildSplitDiffLines()
    diffFile.buildUnifiedDiffLines()
    if (file.diff.length <= 120000) {
      diffFile.initSyntax()
    }
    const elapsed = performance.now() - before
    totalForPr += elapsed
    if (elapsed > worst) {
      worst = elapsed
      worstBytes = file.diff.length
      worstPath = name
    }
    if (typeof globalThis.gc === 'function') {
      globalThis.gc()
    }
  }
  const elapsed = totalForPr
  totalFiles += files.length
  totalBytes += raw.length
  totalMs += elapsed
  if (worst > worstFileMs) {
    worstFileMs = worst
    worstFilePath = `${basename(path)}:${worstPath}`
    worstFileBytes = worstBytes
  }
  console.log(
    `${basename(path)}\t${files.length}\t${raw.length}\t${elapsed.toFixed(2)}\t${worst.toFixed(2)}\t${worstBytes}`,
  )
}

const memory = process.memoryUsage()
console.log(
  `TOTAL\tfiles=${totalFiles}\tbytes=${totalBytes}\tms=${totalMs.toFixed(2)}\tworst=${worstFileMs.toFixed(2)}ms (${worstFilePath}, ${worstFileBytes} bytes)\trss=${(memory.rss / 1024 / 1024).toFixed(1)}MB\theapUsed=${(memory.heapUsed / 1024 / 1024).toFixed(1)}MB`,
)
