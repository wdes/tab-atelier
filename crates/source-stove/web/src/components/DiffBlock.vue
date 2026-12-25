<!-- SPDX-License-Identifier: MPL-2.0 -->
<script setup lang="ts">
import { ref, watch } from 'vue'
import { api, errorMessage } from '../api'

const props = defineProps<{ diff: string }>()
const html = ref('')
const error = ref('')
const loading = ref(false)
let requestId = 0

async function render(diff: string): Promise<void> {
  const current = ++requestId
  error.value = ''
  html.value = ''
  if (diff.trim().length === 0) {
    loading.value = false
    return
  }
  loading.value = true
  try {
    const response = await api.renderDiff(diff)
    if (current === requestId) {
      html.value = response.html
    }
  } catch (caught) {
    if (current === requestId) {
      error.value = errorMessage(caught)
    }
  } finally {
    if (current === requestId) {
      loading.value = false
    }
  }
}

watch(
  () => props.diff,
  (diff) => {
    void render(diff)
  },
  { immediate: true },
)
</script>

<template>
  <div class="mt-1">
    <div v-if="error" class="alert alert-warning small py-1 px-2 mb-1">{{ error }}</div>
    <div v-if="html" class="workflow-diff" v-html="html"></div>
    <div v-else-if="loading" class="small text-muted">Rendering diff...</div>
    <pre v-else class="small bg-dark text-light rounded p-2 mb-0 workflow-output">{{ props.diff }}</pre>
  </div>
</template>
