<!-- SPDX-License-Identifier: MPL-2.0 -->
<script setup lang="ts">
import MdIcon from './MdIcon.vue'

withDefaults(
  defineProps<{
    title?: string
  }>(),
  { title: 'Saved' },
)
</script>

<template>
  <span class="save-success" :title="title" :aria-label="title">
    <MdIcon name="approved" :size="18" />
    <span>Saved</span>
  </span>
</template>
