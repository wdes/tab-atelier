<!-- SPDX-License-Identifier: MPL-2.0 -->
<script setup lang="ts">
import { computed } from 'vue'
import type { RealtimeUpdate } from '../realtime'
import { currentPath, navigate, parsePullRequestPath, pullRequestPath } from '../router'

const props = defineProps<{
  update: RealtimeUpdate | null
  busy?: boolean
}>()

const emit = defineEmits<{
  refresh: []
  dismiss: []
}>()

const message = computed(() => {
  const update = props.update
  if (!update) {
    return ''
  }
  const kind =
    update.eventKind === 'pull_request'
      ? 'pull request'
      : update.eventKind === 'issue'
        ? 'issue'
        : 'repository'
  const number = update.number === null ? '' : ` #${update.number}`
  return `New ${kind}${number} update in ${update.repositoryPath}`
})

const targetPath = computed(() => {
  const update = props.update
  if (!update || update.eventKind !== 'pull_request' || update.number === null) {
    return null
  }
  return pullRequestPath(update.repositoryId, update.number)
})

const canOpen = computed(() => {
  const path = targetPath.value
  if (!path) {
    return false
  }
  const route = parsePullRequestPath(currentPath.value)
  const update = props.update
  if (
    route &&
    update &&
    route.id === update.repositoryId &&
    update.number !== null &&
    route.number === update.number
  ) {
    return false
  }
  return true
})

function openTarget(): void {
  const path = targetPath.value
  if (!path) {
    return
  }
  emit('dismiss')
  navigate(path)
}
</script>

<template>
  <div v-if="update" class="live-update-toast shadow" role="status" aria-live="polite">
    <div class="d-flex align-items-start gap-3">
      <div class="flex-grow-1">
        <div class="fw-semibold small">Live update</div>
        <div class="small">{{ message }}</div>
      </div>
      <div class="d-flex align-items-center gap-2">
        <button
          v-if="canOpen"
          type="button"
          class="btn btn-primary btn-sm text-nowrap"
          @click="openTarget"
        >
          Open
        </button>
        <button
          v-else
          type="button"
          class="btn btn-primary btn-sm text-nowrap"
          :disabled="busy"
          @click="emit('refresh')"
        >
          {{ busy ? 'Refreshing...' : 'Refresh' }}
        </button>
        <button type="button" class="btn-close" aria-label="Dismiss" @click="emit('dismiss')"></button>
      </div>
    </div>
  </div>
</template>
