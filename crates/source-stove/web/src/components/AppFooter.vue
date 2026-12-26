<!-- SPDX-License-Identifier: MPL-2.0 -->
<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref } from 'vue'
import { applyTheme, cycleTheme, theme } from '../theme'
import RealtimeConsoleModal from './RealtimeConsoleModal.vue'

const currentYear = new Date().getFullYear()
const appVersion = `${__APP_VERSION__} (${__GIT_HASH__}, ${__BUILD_DATE__})`
const themeLabel = computed(() => `Theme: ${theme.value}`)
const consoleOpen = ref(false)
let themeMql: MediaQueryList | null = null

function onSystemThemeChange(): void {
  if (theme.value === 'auto') {
    applyTheme()
  }
}

onMounted(() => {
  applyTheme()
  if (typeof window !== 'undefined' && typeof window.matchMedia === 'function') {
    themeMql = window.matchMedia('(prefers-color-scheme: dark)')
    themeMql.addEventListener('change', onSystemThemeChange)
  }
})

onBeforeUnmount(() => {
  if (themeMql) {
    themeMql.removeEventListener('change', onSystemThemeChange)
    themeMql = null
  }
})
</script>

<template>
  <footer class="py-3 border-top bg-body-tertiary mt-auto">
    <div class="container stove-container text-center text-muted small">
      <span>
        Source Stove by
        <a
          href="https://wdes.fr/en?utm_source=source-stove"
          class="text-muted text-decoration-none"
          target="_blank"
          rel="noopener noreferrer"
        >Wdes SAS</a>
        &copy; {{ currentYear }} - {{ appVersion }}
      </span>
      <button
        type="button"
        name="theme-toggle"
        class="btn btn-link p-0 m-0 ms-3 align-baseline text-muted text-decoration-none small"
        title="Click to cycle theme (auto / light / dark)"
        @click="cycleTheme"
      >{{ themeLabel }}</button>
      <button
        type="button"
        class="btn btn-link p-0 m-0 ms-3 align-baseline text-muted text-decoration-none small"
        title="Open the WebSocket message console"
        @click="consoleOpen = true"
      >Console</button>
      <RealtimeConsoleModal :open="consoleOpen" @close="consoleOpen = false" />
    </div>
  </footer>
</template>
