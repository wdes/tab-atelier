<!-- SPDX-License-Identifier: MPL-2.0 -->
<script setup lang="ts">
import { computed } from 'vue'
import { DiffModeEnum, DiffView, highlighter } from '@git-diff-view/vue'
import { resolvedTheme } from '../theme'
import type { PullRequestThread } from '../types'
import ReviewThread from './ReviewThread.vue'

const props = defineProps<{
  diff: string
  path?: string
  threads?: PullRequestThread[]
  newFile?: boolean
}>()

highlighter.setMaxLineToIgnoreSyntax(20_000)

function parseFileNames(diff: string, fallback: string): { oldName: string; newName: string } {
  let oldName = fallback
  let newName = fallback
  const gitHeader = /^diff --git a\/(.+?) b\/(.+?)\s*$/m.exec(diff)
  if (gitHeader) {
    oldName = gitHeader[1]
    newName = gitHeader[2]
  }
  const oldHeader = /^--- (?:a\/)?([^\t\n]+)/m.exec(diff)
  if (oldHeader && oldHeader[1] !== '/dev/null') {
    oldName = oldHeader[1]
  }
  const newHeader = /^\+\+\+ (?:b\/)?([^\t\n]+)/m.exec(diff)
  if (newHeader && newHeader[1] !== '/dev/null') {
    newName = newHeader[1]
  }
  return { oldName, newName }
}

function languageFor(path: string): string {
  const extension = path.toLowerCase().split('.').pop() ?? ''
  const languages: Record<string, string> = {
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
    phtml: 'php',
    php: 'php',
    php3: 'php',
    php4: 'php',
    php5: 'php',
    phps: 'php',
    inc: 'php',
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
  return languages[extension] ?? 'plaintext'
}

function maxLineDigits(diff: string): number {
  let digits = 2
  const hunkHeader = /^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@/gm
  for (const match of diff.matchAll(hunkHeader)) {
    const oldStart = Number(match[1] ?? 0)
    const oldCount = match[2] !== undefined ? Number(match[2]) : 1
    const newStart = Number(match[3] ?? 0)
    const newCount = match[4] !== undefined ? Number(match[4]) : 1
    const end = Math.max(oldStart + oldCount - 1, newStart + newCount - 1)
    digits = Math.max(digits, String(Math.max(0, end)).length)
  }
  return digits
}

const gutterStyle = computed(() => ({
  '--stove-diff-digits': String(maxLineDigits(props.diff)),
}))

function collectDiffLines(diff: string): { old: Set<number>; new: Set<number> } {
  const oldLines = new Set<number>()
  const newLines = new Set<number>()
  let oldLine = 0
  let newLine = 0
  let inHunk = false
  for (const line of diff.split('\n')) {
    const hunk = /^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@/.exec(line)
    if (hunk) {
      oldLine = Number(hunk[1] ?? 0)
      newLine = Number(hunk[3] ?? 0)
      inHunk = true
      continue
    }
    if (!inHunk) {
      continue
    }
    if (line.startsWith('+')) {
      newLines.add(newLine)
      newLine += 1
    } else if (line.startsWith('-')) {
      oldLines.add(oldLine)
      oldLine += 1
    } else if (line.startsWith(' ')) {
      oldLines.add(oldLine)
      newLines.add(newLine)
      oldLine += 1
      newLine += 1
    }
  }
  return { old: oldLines, new: newLines }
}

interface ThreadExtendData {
  oldFile: Record<string, { data: PullRequestThread[] }>
  newFile: Record<string, { data: PullRequestThread[] }>
}

const lineThreads = computed(() => {
  const oldFile: ThreadExtendData['oldFile'] = {}
  const newFile: ThreadExtendData['newFile'] = {}
  const unmatched: PullRequestThread[] = []
  const lines = collectDiffLines(props.diff)
  const push = (
    bucket: Record<string, { data: PullRequestThread[] }>,
    key: string,
    thread: PullRequestThread,
  ): void => {
    const existing = bucket[key]
    if (existing) {
      existing.data.push(thread)
    } else {
      bucket[key] = { data: [thread] }
    }
  }
  for (const thread of props.threads ?? []) {
    const lineNumber = thread.line
    if (lineNumber === null || lineNumber === undefined) {
      unmatched.push(thread)
      continue
    }
    const key = String(lineNumber)
    const oldMatch = lines.old.has(lineNumber)
    const newMatch = lines.new.has(lineNumber)
    if (thread.side === 'old' && oldMatch) {
      push(oldFile, key, thread)
      continue
    }
    if (thread.side === 'new' && newMatch) {
      push(newFile, key, thread)
      continue
    }
    if (newMatch) {
      push(newFile, key, thread)
      continue
    }
    if (oldMatch) {
      push(oldFile, key, thread)
      continue
    }
    unmatched.push(thread)
  }
  return { oldFile, newFile, unmatched }
})

const extendData = computed<ThreadExtendData>(() => ({
  oldFile: lineThreads.value.oldFile,
  newFile: lineThreads.value.newFile,
}))

function slotThreads(data: PullRequestThread[] | undefined): PullRequestThread[] {
  return data ?? []
}

const prepared = computed(() => {
  try {
    const fallback = props.path?.split('/').pop() ?? 'file'
    const { oldName, newName } = parseFileNames(props.diff, fallback)
    const language = languageFor(props.path ?? newName)
    return {
      oldFile: { fileName: oldName, fileLang: language },
      newFile: { fileName: newName, fileLang: language },
      hunks: [props.diff],
    }
  } catch {
    return null
  }
})
</script>

<template>
  <div class="workflow-diff" :class="{ 'diff-new-file': props.newFile }" :style="gutterStyle">
    <DiffView
      v-if="prepared"
      :data="prepared"
      :extend-data="extendData"
      :diff-view-mode="DiffModeEnum.Unified"
      :diff-view-theme="resolvedTheme"
      :diff-view-highlight="props.diff.length <= 500000"
      diff-view-wrap
    >
      <template #extend="{ data }">
        <div class="diff-review-threads">
          <ReviewThread
            v-for="thread in slotThreads(data)"
            :key="thread.id"
            :thread="thread"
            :show-location="false"
          />
        </div>
      </template>
    </DiffView>
    <pre v-else class="small bg-dark text-light rounded p-2 mb-0 workflow-output">{{ props.diff }}</pre>
    <div v-if="lineThreads.unmatched.length > 0" class="diff-unmatched-threads">
      <ReviewThread
        v-for="thread in lineThreads.unmatched"
        :key="`unmatched-${thread.id}`"
        :thread="thread"
      />
    </div>
  </div>
</template>
