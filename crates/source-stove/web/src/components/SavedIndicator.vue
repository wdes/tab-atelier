<!-- SPDX-License-Identifier: MPL-2.0 -->
<script setup lang="ts">
import MdIcon from './MdIcon.vue'

withDefaults(
  defineProps<{
    saving: boolean
    saved: boolean
    title?: string
    savingTitle?: string
    savedLabel?: string
    savingLabel?: string
  }>(),
  { title: 'Saved', savingTitle: 'Saving...', savedLabel: 'Saved', savingLabel: 'Saving...' },
)
</script>

<template>
  <span
    v-if="saving || saved"
    class="save-success"
    :class="{ 'save-loading': saving }"
    :title="saving ? savingTitle : title"
    :aria-label="saving ? savingTitle : title"
  >
    <span
      v-if="saving"
      class="spinner-border spinner-border-sm"
      role="status"
      aria-hidden="true"
    ></span>
    <MdIcon v-else name="approved" :size="18" />
    <span>{{ saving ? savingLabel : savedLabel }}</span>
  </span>
</template>
