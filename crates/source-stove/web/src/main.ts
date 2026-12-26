// SPDX-License-Identifier: MPL-2.0

import { createApp } from 'vue'
import 'bootstrap/dist/css/bootstrap.min.css'
import 'bootstrap/dist/js/bootstrap.bundle.min.js'
import '@git-diff-view/vue/styles/diff-view.css'
import './style.css'
import App from './App.vue'
import { initTheme } from './theme'

const CHUNK_RELOAD_KEY = 'source-stove-chunk-reload-at'

// Hashed lazy chunks change on deploy. An already-open tab can still reference
// a chunk that the new package removed; reload once to pick up the new index.
window.addEventListener('vite:preloadError', (event) => {
  event.preventDefault()
  const lastReload = Number(sessionStorage.getItem(CHUNK_RELOAD_KEY) ?? '0')
  if (Date.now() - lastReload < 30_000) {
    return
  }
  try {
    sessionStorage.setItem(CHUNK_RELOAD_KEY, String(Date.now()))
  } catch {
    return
  }
  window.location.reload()
})

initTheme()
createApp(App).mount('#app')
