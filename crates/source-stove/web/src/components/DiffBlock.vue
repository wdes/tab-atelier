<!-- SPDX-License-Identifier: MPL-2.0 -->
<script setup lang="ts">
import { computed } from 'vue'
import { DiffModeEnum, DiffView } from '@git-diff-view/vue'
import { resolvedTheme } from '../theme'

const props = defineProps<{ diff: string; path?: string }>()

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
  return languages[extension] ?? 'plaintext'
}

const prepared = computed(() => {
  try {
    const fallback = props.path?.split('/').pop() ?? 'file'
    const { oldName, newName } = parseFileNames(props.diff, fallback)
    const language = languageFor(newName)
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
  <div class="workflow-diff">
    <DiffView
      v-if="prepared"
      :data="prepared"
      :diff-view-mode="DiffModeEnum.Unified"
      :diff-view-theme="resolvedTheme"
      :diff-view-highlight="props.diff.length <= 120000"
      diff-view-wrap
    />
    <pre v-else class="small bg-dark text-light rounded p-2 mb-0 workflow-output">{{ props.diff }}</pre>
  </div>
</template>
