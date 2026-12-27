// SPDX-License-Identifier: MPL-2.0

import { highlighter } from '@git-diff-view/vue'
import type { ElementContent, Root, RootContent } from 'hast'

const LANGUAGES: Record<string, string> = {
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

const MAX_HIGHLIGHT_LINES = 20_000

const HTML_ENTITIES: Record<string, string> = {
  '&': '&amp;',
  '<': '&lt;',
  '>': '&gt;',
  '"': '&quot;',
  "'": '&#39;',
}

export function languageFor(path: string): string {
  const extension = path.toLowerCase().split('.').pop() ?? ''
  return LANGUAGES[extension] ?? 'plaintext'
}

function escapeHtml(value: string): string {
  return value.replace(/[&<>"']/g, (character) => HTML_ENTITIES[character] ?? character)
}

function nodeToHtml(node: Root | RootContent | ElementContent): string {
  if (node.type === 'text') {
    return escapeHtml(node.value)
  }
  if (node.type === 'element') {
    const classes = node.properties.className
    const className = Array.isArray(classes) ? classes.map(String).join(' ') : ''
    const attribute = className === '' ? '' : ` class="${escapeHtml(className)}"`
    return `<${node.tagName}${attribute}>${node.children.map(nodeToHtml).join('')}</${node.tagName}>`
  }
  if ('children' in node && Array.isArray(node.children)) {
    return node.children.map(nodeToHtml).join('')
  }
  return ''
}

export function highlightSource(source: string, path: string): string {
  if (source.split('\n').length > MAX_HIGHLIGHT_LINES) {
    return escapeHtml(source)
  }
  const engine = highlighter.getHighlighterEngine()
  const language = languageFor(path)
  try {
    const tree = engine.registered(language)
      ? engine.highlight(language, source)
      : engine.highlightAuto(source)
    return nodeToHtml(tree)
  } catch {
    return escapeHtml(source)
  }
}
