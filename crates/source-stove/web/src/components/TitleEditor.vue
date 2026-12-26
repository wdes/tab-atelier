<!-- SPDX-License-Identifier: MPL-2.0 -->
<script setup lang="ts">
import { nextTick, ref } from 'vue'
import { navigate } from '../router'

const props = withDefaults(
  defineProps<{
    title: string
    href?: string
    external?: boolean
    route?: boolean
    heading?: boolean
    editable?: boolean
  }>(),
  {
    external: false,
    route: false,
    heading: false,
    editable: true,
  },
)

const emit = defineEmits<{
  save: [title: string]
}>()

const editing = ref(false)
const draft = ref('')
const input = ref<HTMLInputElement | null>(null)

function startEditing(): void {
  draft.value = props.title
  editing.value = true
  void nextTick(() => {
    input.value?.focus()
    input.value?.select()
  })
}

function cancel(): void {
  editing.value = false
  draft.value = props.title
}

function submit(): void {
  const next = draft.value.trim()
  if (!next) {
    return
  }
  editing.value = false
  if (next !== props.title) {
    emit('save', next)
  }
}

function onLinkClick(event: MouseEvent): void {
  if (!props.route || !props.href) {
    return
  }
  event.preventDefault()
  navigate(props.href)
}
</script>

<template>
  <div class="title-editor" :class="{ 'mb-1': heading }">
    <form v-if="editing" class="d-flex flex-wrap align-items-center gap-2" @submit.prevent="submit">
      <input
        ref="input"
        v-model="draft"
        type="text"
        class="form-control form-control-sm title-editor-input"
        maxlength="500"
        aria-label="Title"
        required
        @keydown.esc.stop.prevent="cancel"
      />
      <button type="submit" class="btn btn-primary btn-sm" :disabled="!draft.trim()">
        Save
      </button>
      <button type="button" class="btn btn-link btn-sm p-0" @click="cancel">Cancel</button>
    </form>
    <div v-else class="d-flex flex-wrap align-items-center gap-2">
      <h1 v-if="heading" class="h2 mb-0 d-inline-flex align-items-center gap-2">
        <slot name="leading" />
        <span>{{ title }}</span>
      </h1>
      <a
        v-else-if="href"
        class="fw-semibold text-decoration-none"
        :href="href"
        :target="external ? '_blank' : undefined"
        :rel="external ? 'noopener noreferrer' : undefined"
        @click="onLinkClick"
      >
        <slot name="leading" />
        {{ title }}
      </a>
      <span v-else class="fw-semibold">
        <slot name="leading" />
        {{ title }}
      </span>
      <button
        v-if="editable"
        type="button"
        class="btn btn-link btn-sm p-0 title-edit-trigger"
        title="Edit title"
        @click="startEditing"
      >
        Edit title
      </button>
    </div>
  </div>
</template>
