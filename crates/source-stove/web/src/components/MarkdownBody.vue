<!-- SPDX-License-Identifier: MPL-2.0 -->
<script lang="ts">
import { defineComponent, h, type VNode } from 'vue'

type MarkdownBlock =
  | { kind: 'paragraph'; text: string }
  | { kind: 'heading'; level: number; text: string }
  | { kind: 'code'; language: string; text: string }
  | { kind: 'quote'; text: string }
  | { kind: 'list'; ordered: boolean; items: string[] }
  | { kind: 'rule' }

type InlineToken =
  | { kind: 'text'; text: string }
  | { kind: 'code'; text: string }
  | { kind: 'strong'; children: InlineToken[] }
  | { kind: 'em'; children: InlineToken[] }
  | { kind: 'del'; children: InlineToken[] }
  | { kind: 'link'; href: string; children: InlineToken[] }

type RenderChild = string | VNode

function safeHref(raw: string): string | null {
  const value = raw.trim()
  if (/^(https?:\/\/|mailto:)/i.test(value)) {
    return value
  }
  return null
}

function findClosing(text: string, marker: string, from: number): number {
  let depth = 1
  let index = from
  while (index < text.length) {
    if (text.startsWith(marker, index)) {
      depth -= 1
      if (depth === 0) {
        return index
      }
      index += marker.length
      continue
    }
    index += 1
  }
  return -1
}

function parseLinkAt(text: string): { consumed: number; href: string; children: InlineToken[] } | null {
  if (text[0] !== '[') {
    return null
  }
  let depth = 0
  let close = -1
  for (let index = 0; index < text.length; index += 1) {
    const character = text[index]
    if (character === '[') {
      depth += 1
    } else if (character === ']') {
      depth -= 1
      if (depth === 0) {
        close = index
        break
      }
    }
  }
  if (close < 0 || text[close + 1] !== '(') {
    return null
  }
  let parenDepth = 0
  let end = -1
  for (let index = close + 1; index < text.length; index += 1) {
    const character = text[index]
    if (character === '(') {
      parenDepth += 1
    } else if (character === ')') {
      parenDepth -= 1
      if (parenDepth === 0) {
        end = index
        break
      }
    }
  }
  if (end < 0) {
    return null
  }
  const target = text.slice(close + 2, end).trim()
  const href = target.split(/\s+/)[0] ?? ''
  return {
    consumed: end + 1,
    href,
    children: parseInline(text.slice(1, close)),
  }
}

function parseInline(raw: string): InlineToken[] {
  const tokens: InlineToken[] = []
  let buffer = ''
  let index = 0
  const flush = (): void => {
    if (buffer.length > 0) {
      tokens.push({ kind: 'text', text: buffer })
      buffer = ''
    }
  }
  while (index < raw.length) {
    const rest = raw.slice(index)
    if (rest.startsWith('\\') && index + 1 < raw.length) {
      buffer += raw[index + 1] ?? ''
      index += 2
      continue
    }
    if (rest.startsWith('`')) {
      const ticks = /^`+/.exec(rest)?.[0] ?? ''
      const close = raw.indexOf(ticks, index + ticks.length)
      if (close >= 0) {
        flush()
        tokens.push({ kind: 'code', text: raw.slice(index + ticks.length, close) })
        index = close + ticks.length
        continue
      }
    }
    if (rest.startsWith('![')) {
      const link = parseLinkAt(rest.slice(1))
      if (link) {
        flush()
        tokens.push({ kind: 'link', href: link.href, children: link.children })
        index += link.consumed + 1
        continue
      }
    }
    if (rest.startsWith('[')) {
      const link = parseLinkAt(rest)
      if (link) {
        flush()
        tokens.push({ kind: 'link', href: link.href, children: link.children })
        index += link.consumed
        continue
      }
    }
    if (rest.startsWith('<')) {
      const auto = /^<((?:https?:\/\/|mailto:)[^>\s]+)>/.exec(rest)
      if (auto) {
        flush()
        const href = auto[1] ?? ''
        tokens.push({ kind: 'link', href, children: [{ kind: 'text', text: href }] })
        index += auto[0].length
        continue
      }
    }
    if (rest.startsWith('**') || rest.startsWith('__') || rest.startsWith('~~')) {
      const marker = rest.slice(0, 2)
      const close = findClosing(raw, marker, index + 2)
      if (close > index + 2) {
        flush()
        const children = parseInline(raw.slice(index + 2, close))
        const kind = marker === '~~' ? 'del' : 'strong'
        tokens.push({ kind, children })
        index = close + 2
        continue
      }
    }
    if (rest.startsWith('*') || rest.startsWith('_')) {
      const marker = rest.slice(0, 1)
      const close = raw.indexOf(marker, index + 1)
      if (close > index + 1 && raw[close + 1] !== marker) {
        flush()
        tokens.push({ kind: 'em', children: parseInline(raw.slice(index + 1, close)) })
        index = close + 1
        continue
      }
    }
    if (rest.startsWith('http://') || rest.startsWith('https://')) {
      const match = /^https?:\/\/[^\s<]+/.exec(rest)
      if (match) {
        const rawUrl = (match[0] ?? '').replace(/[),.;:!?]+$/, '')
        flush()
        tokens.push({ kind: 'link', href: rawUrl, children: [{ kind: 'text', text: rawUrl }] })
        index += rawUrl.length
        continue
      }
    }
    buffer += rest[0] ?? ''
    index += 1
  }
  flush()
  return tokens
}

function renderText(text: string): RenderChild[] {
  const parts = text.split('\n')
  const children: RenderChild[] = []
  parts.forEach((part, index) => {
    if (index > 0) {
      children.push(h('br'))
    }
    if (part.length > 0) {
      children.push(part)
    }
  })
  return children
}

function renderInlineTokens(tokens: InlineToken[]): RenderChild[] {
  const children: RenderChild[] = []
  for (const token of tokens) {
    switch (token.kind) {
      case 'text':
        children.push(...renderText(token.text))
        break
      case 'code':
        children.push(h('code', { class: 'markdown-inline-code' }, token.text))
        break
      case 'strong':
        children.push(h('strong', renderInlineTokens(token.children)))
        break
      case 'em':
        children.push(h('em', renderInlineTokens(token.children)))
        break
      case 'del':
        children.push(h('del', renderInlineTokens(token.children)))
        break
      case 'link': {
        const href = safeHref(token.href)
        if (href) {
          children.push(
            h(
              'a',
              { href, target: '_blank', rel: 'noopener noreferrer' },
              renderInlineTokens(token.children),
            ),
          )
        } else {
          children.push(...renderInlineTokens(token.children))
        }
        break
      }
    }
  }
  return children
}

function renderInline(text: string): RenderChild[] {
  return renderInlineTokens(parseInline(text))
}

function parseMarkdown(source: string): MarkdownBlock[] {
  const lines = source.replace(/\r\n?/g, '\n').split('\n')
  const blocks: MarkdownBlock[] = []
  let index = 0
  while (index < lines.length) {
    const line = lines[index] ?? ''
    if (line.trim() === '') {
      index += 1
      continue
    }
    const fence = /^\s*```([A-Za-z0-9_+-]*)\s*$/.exec(line)
    if (fence) {
      const language = fence[1] ?? ''
      const code: string[] = []
      index += 1
      while (index < lines.length && !/^\s*```\s*$/.test(lines[index] ?? '')) {
        code.push(lines[index] ?? '')
        index += 1
      }
      if (index < lines.length) {
        index += 1
      }
      blocks.push({ kind: 'code', language, text: code.join('\n') })
      continue
    }
    const heading = /^(#{1,6})\s+(.*)$/.exec(line)
    if (heading) {
      blocks.push({
        kind: 'heading',
        level: (heading[1] ?? '#').length,
        text: heading[2] ?? '',
      })
      index += 1
      continue
    }
    if (/^\s*(---+|\*\*\*+|___+)\s*$/.test(line)) {
      blocks.push({ kind: 'rule' })
      index += 1
      continue
    }
    if (/^\s*>/.test(line)) {
      const quote: string[] = []
      while (index < lines.length && /^\s*>/.test(lines[index] ?? '')) {
        quote.push((lines[index] ?? '').replace(/^\s*>\s?/, ''))
        index += 1
      }
      blocks.push({ kind: 'quote', text: quote.join('\n') })
      continue
    }
    const listItem = /^(\s*)([-*+]|\d+[.)])\s+(.*)$/.exec(line)
    if (listItem) {
      const ordered = /\d/.test(listItem[2] ?? '')
      const items: string[] = []
      while (index < lines.length) {
        const current = lines[index] ?? ''
        const item = /^(\s*)([-*+]|\d+[.)])\s+(.*)$/.exec(current)
        if (item && /\d/.test(item[2] ?? '') === ordered) {
          items.push(item[3] ?? '')
          index += 1
        } else if (
          current.trim() !== '' &&
          items.length > 0 &&
          !/^\s*```/.test(current) &&
          !/^(#{1,6})\s/.test(current) &&
          !/^\s*>/.test(current)
        ) {
          items[items.length - 1] = `${items[items.length - 1] ?? ''}\n${current.trim()}`
          index += 1
        } else {
          break
        }
      }
      blocks.push({ kind: 'list', ordered, items })
      continue
    }
    const paragraph: string[] = []
    while (index < lines.length) {
      const current = lines[index] ?? ''
      if (
        current.trim() === '' ||
        /^\s*```/.test(current) ||
        /^(#{1,6})\s/.test(current) ||
        /^\s*>/.test(current) ||
        /^(\s*)([-*+]|\d+[.)])\s+/.test(current)
      ) {
        break
      }
      paragraph.push(current)
      index += 1
    }
    blocks.push({ kind: 'paragraph', text: paragraph.join('\n') })
  }
  return blocks
}

function renderBlock(block: MarkdownBlock): VNode {
  switch (block.kind) {
    case 'paragraph':
      return h('p', { class: 'markdown-paragraph' }, renderInline(block.text))
    case 'heading': {
      const level = Math.min(6, Math.max(1, block.level))
      return h(`h${level}`, { class: 'markdown-heading' }, renderInline(block.text))
    }
    case 'code':
      return h('pre', { class: 'markdown-code' }, [
        h(
          'code',
          block.language ? { class: `language-${block.language}` } : {},
          block.text,
        ),
      ])
    case 'quote':
      return h('blockquote', { class: 'markdown-quote' }, [
        h('p', { class: 'markdown-paragraph' }, renderInline(block.text)),
      ])
    case 'list':
      return h(
        block.ordered ? 'ol' : 'ul',
        { class: 'markdown-list' },
        block.items.map((item) => h('li', renderInline(item))),
      )
    case 'rule':
      return h('hr', { class: 'markdown-rule' })
  }
}

export default defineComponent({
  name: 'MarkdownBody',
  props: {
    source: {
      type: String,
      required: true,
    },
  },
  setup(props) {
    return () =>
      h(
        'div',
        { class: 'markdown-body' },
        parseMarkdown(props.source).map((block) => renderBlock(block)),
      )
  },
})
</script>
