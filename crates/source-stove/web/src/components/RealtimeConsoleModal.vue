<!-- SPDX-License-Identifier: MPL-2.0 -->
<script setup lang="ts">
import { nextTick, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import {
  clearRealtimeConsole,
  realtimeEntries,
  realtimeStatus,
  type RealtimeLogEntry,
} from '../realtime'

const props = defineProps<{
  open: boolean
}>()

const emit = defineEmits<{
  close: []
}>()

const body = ref<HTMLElement | null>(null)

function entryBadge(entry: RealtimeLogEntry): string {
  if (entry.kind === 'ping') {
    return 'ping frame'
  }
  return entry.kind
}

function entryBadgeClass(entry: RealtimeLogEntry): string {
  if (entry.kind === 'ping') {
    return 'text-bg-warning'
  }
  if (entry.kind === 'email_event') {
    return 'text-bg-primary'
  }
  return 'text-bg-dark'
}

function formatEntryTime(timestamp: number): string {
  return new Date(timestamp).toLocaleTimeString()
}

async function scrollToLatest(): Promise<void> {
  if (!props.open) {
    return
  }
  await nextTick()
  const element = body.value
  if (element) {
    element.scrollTop = element.scrollHeight
  }
}

function onKeydown(event: KeyboardEvent): void {
  if (props.open && event.key === 'Escape') {
    event.preventDefault()
    emit('close')
  }
}

watch(realtimeEntries, () => {
  void scrollToLatest()
})
watch(
  () => props.open,
  (open) => {
    if (open) {
      void scrollToLatest()
    }
  },
)

onMounted(() => {
  window.addEventListener('keydown', onKeydown)
})

onBeforeUnmount(() => {
  window.removeEventListener('keydown', onKeydown)
})
</script>

<template>
  <Teleport to="body">
    <div
      v-if="open"
      class="review-modal-backdrop"
      role="presentation"
      @click.self="emit('close')"
    >
      <div
        class="review-modal console-modal"
        role="dialog"
        aria-modal="true"
        aria-labelledby="realtime-console-title"
      >
        <div class="d-flex align-items-center justify-content-between gap-3 p-3 border-bottom">
          <div>
            <h2 id="realtime-console-title" class="h4 mb-0">Console</h2>
            <div class="small text-muted">WebSocket: {{ realtimeStatus }}</div>
          </div>
          <div class="d-flex align-items-center gap-2">
            <button
              type="button"
              class="btn btn-outline-secondary btn-sm"
              :disabled="realtimeEntries.length === 0"
              @click="clearRealtimeConsole"
            >
              Clear
            </button>
            <button
              type="button"
              class="btn-close"
              aria-label="Close console"
              @click="emit('close')"
            ></button>
          </div>
        </div>
        <div ref="body" class="review-modal-body console-body">
          <p v-if="realtimeEntries.length === 0" class="text-muted small mb-0">
            No WebSocket messages yet.
          </p>
          <div v-for="entry in realtimeEntries" :key="entry.id" class="console-entry">
            <div class="d-flex flex-wrap align-items-center gap-2 small">
              <span class="text-muted">{{ formatEntryTime(entry.at) }}</span>
              <span class="badge text-bg-secondary">{{ entry.direction }}</span>
              <span class="badge" :class="entryBadgeClass(entry)">{{ entryBadge(entry) }}</span>
            </div>
            <pre class="console-message mb-0 mt-1">{{ entry.text }}</pre>
          </div>
        </div>
      </div>
    </div>
  </Teleport>
</template>
