<!-- SPDX-License-Identifier: MPL-2.0 -->
<script setup lang="ts">
import MdIcon from './MdIcon.vue'

withDefaults(
  defineProps<{
    title?: string
    loading?: boolean
    loadingTitle?: string
  }>(),
  { title: 'Saved', loading: false, loadingTitle: 'Saving...' },
)
</script>

<template>
  <span
    class="save-success"
    :class="{ 'save-loading': loading }"
    :title="loading ? loadingTitle : title"
    :aria-label="loading ? loadingTitle : title"
  >
    <span
      v-if="loading"
      class="spinner-border spinner-border-sm"
      role="status"
      aria-hidden="true"
    ></span>
    <MdIcon v-else name="approved" :size="18" />
    <span>{{ loading ? 'Saving...' : 'Saved' }}</span>
  </span>
</template>
