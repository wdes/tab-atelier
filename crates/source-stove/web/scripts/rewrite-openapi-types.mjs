#!/usr/bin/env node
// SPDX-License-Identifier: MPL-2.0
/**
 * Post-process openapi-typescript output:
 *  - define JsonValue once for otherwise-untyped schema fields,
 *  - replace generated `unknown` with JsonValue,
 *  - fail if `any` or `unknown` remains (the source tree forbids both).
 */
import { readFileSync, writeFileSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const __dirname = dirname(fileURLToPath(import.meta.url))
const target = resolve(__dirname, '../src/api/types.gen.ts')
let source = readFileSync(target, 'utf8')
source = source.replace(/\bunknown\b/g, 'JsonValue')
const header =
  '// SPDX-License-Identifier: MPL-2.0\n\nexport type JsonValue = string | number | boolean | null | Array<string | number | boolean | null> | { [key: string]: string | number | boolean | null }\n\n'
source = header + source
if (/\b(any|unknown)\b/.test(source)) {
  console.error('generated types still contain any/unknown')
  process.exit(1)
}
writeFileSync(target, source)
console.error(`rewrote ${target}`)
