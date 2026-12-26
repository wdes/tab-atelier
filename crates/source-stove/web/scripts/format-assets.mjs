// SPDX-License-Identifier: MPL-2.0

import { readdirSync, readFileSync, writeFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import { join } from 'node:path'

const assetsRoot = fileURLToPath(new URL('../../assets', import.meta.url))
const viteDir = join(assetsRoot, 'vite')
const jsHeader = '// SPDX-License-Identifier: MPL-2.0'
const cssHeader = '/* SPDX-License-Identifier: MPL-2.0 */'

const indexPath = join(assetsRoot, 'index.html')
const index = readFileSync(indexPath, 'utf8')
if (!index.includes('SPDX-License-Identifier:')) {
  writeFileSync(
    indexPath,
    index.replace(/^(<!doctype html>\r?\n)/i, '$1<!-- SPDX-License-Identifier: MPL-2.0 -->\n'),
  )
}

for (const name of readdirSync(viteDir)) {
  if (!name.endsWith('.js') && !name.endsWith('.css')) continue
  const file = join(viteDir, name)
  let text = readFileSync(file, 'utf8')
  if (!text.includes('SPDX-License-Identifier:')) {
    text = `${name.endsWith('.js') ? jsHeader : cssHeader}\n${text}`
  }
  if (name.endsWith('.css')) {
    text = [...text]
      .map((character) => {
        const code = character.codePointAt(0)
        if (code <= 0x7f) return character
        return `\\${code.toString(16)} `
      })
      .join('')
  } else if ([...text].some((character) => character.codePointAt(0) > 0x7f)) {
    text = [...text]
      .map((character) => {
        const code = character.codePointAt(0)
        if (code <= 0x7f) return character
        if (code <= 0xffff) return `\\u${code.toString(16).padStart(4, '0')}`
        const shifted = code - 0x10000
        const high = 0xd800 + (shifted >> 10)
        const low = 0xdc00 + (shifted & 0x3ff)
        return `\\u${high.toString(16).padStart(4, '0')}\\u${low.toString(16).padStart(4, '0')}`
      })
      .join('')
  }
  text = text.replace(/[ \t]+$/gm, '')
  writeFileSync(file, text)
}
