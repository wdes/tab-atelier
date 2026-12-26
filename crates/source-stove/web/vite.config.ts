// SPDX-License-Identifier: MPL-2.0

import { execSync } from 'node:child_process'
import { readFileSync } from 'node:fs'
import { defineConfig } from 'vite'
import vue from '@vitejs/plugin-vue'

let gitHash = 'dev'
try {
  gitHash = execSync('git rev-parse --short=8 HEAD', { encoding: 'utf8' }).trim()
} catch {
  // Packaging from a source archive without git metadata.
}

let appVersion = '0.0.1-dev'
try {
  const cargo = readFileSync(new URL('../Cargo.toml', import.meta.url), 'utf8')
  const match = /^version\s*=\s*"([^"]+)"/m.exec(cargo)
  if (match?.[1]) {
    appVersion = match[1]
  }
} catch {
  // Keep the fallback when the manifest is not beside the web directory.
}

const buildDate = new Date().toISOString().slice(0, 10)

export default defineConfig({
  plugins: [vue()],
  base: '/',
  define: {
    __APP_VERSION__: JSON.stringify(appVersion),
    __GIT_HASH__: JSON.stringify(gitHash),
    __BUILD_DATE__: JSON.stringify(buildDate),
  },
  build: {
    outDir: '../assets',
    emptyOutDir: true,
    assetsDir: 'vite',
  },
  server: {
    port: 5173,
    proxy: {
      '/api': 'http://127.0.0.1:8090',
    },
  },
})
