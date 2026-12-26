<!-- SPDX-License-Identifier: MPL-2.0 -->
<script setup lang="ts">
import MdIcon from './MdIcon.vue'
import { goBack, navigate } from '../router'

const props = withDefaults(
  defineProps<{
    fallback: string
    label?: string
    variant?: 'button' | 'link'
    always?: boolean
  }>(),
  {
    label: '',
    variant: 'button',
    always: false,
  },
)

function onClick(): void {
  if (props.always) {
    navigate(props.fallback)
    return
  }
  goBack(props.fallback)
}
</script>

<template>
  <button
    type="button"
    :class="
      variant === 'button'
        ? 'btn btn-outline-secondary'
        : 'btn btn-link p-0 mb-2 text-decoration-none'
    "
    @click="onClick"
  >
    <MdIcon name="back" :size="16" class="me-1" />{{ label || 'Back' }}
  </button>
</template>
