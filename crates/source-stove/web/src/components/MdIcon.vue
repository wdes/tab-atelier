<!-- SPDX-License-Identifier: MPL-2.0 -->
<script setup lang="ts">
import { computed } from 'vue'
import { iconPath } from '../icons'

const props = withDefaults(defineProps<{ name: string; size?: number | string }>(), {
  size: 18,
})

const path = computed(() => iconPath(props.name))
</script>

<template>
  <svg
    v-if="path"
    class="md-icon"
    :width="size"
    :height="size"
    viewBox="0 0 24 24"
    fill="currentColor"
    aria-hidden="true"
  >
    <path :d="path" />
  </svg>
</template>
