<!-- SPDX-License-Identifier: MPL-2.0 -->
<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, ref, watch } from 'vue'
import type { LabelItem } from '../types'
import MdIcon from './MdIcon.vue'

const props = withDefaults(
  defineProps<{
    labels: LabelItem[]
    availableLabels: LabelItem[]
    open?: boolean
    showPrefix?: boolean
    title?: string
    triggerTitle?: string
  }>(),
  {
    open: false,
    showPrefix: false,
    title: 'Apply labels to this pull request',
  },
)

const emit = defineEmits<{
  save: [labels: string[]]
  'update:open': [open: boolean]
}>()

let initial = new Set<string>()
const selected = ref<Set<string>>(new Set())
const filter = ref('')
const activeIndex = ref(0)
const filterInput = ref<HTMLInputElement | null>(null)
const root = ref<HTMLElement | null>(null)
let closed = false

const options = computed(() => {
  const map = new Map<string, LabelItem>()
  for (const label of props.availableLabels) {
    if (!map.has(label.name)) {
      map.set(label.name, label)
    }
  }
  for (const label of props.labels) {
    if (!map.has(label.name)) {
      map.set(label.name, label)
    }
  }
  return [...map.values()].sort((left, right) => left.name.localeCompare(right.name))
})

const visible = computed(() => {
  const query = filter.value.trim().toLowerCase()
  if (!query) {
    return options.value
  }
  return options.value.filter(
    (label) =>
      label.name.toLowerCase().includes(query) ||
      (label.description ?? '').toLowerCase().includes(query),
  )
})

const triggerText = computed(() => (props.labels.length > 0 ? 'Edit labels' : 'Add labels'))
const triggerLabel = computed(
  () => props.triggerTitle ?? (props.open ? 'Close label editor' : triggerText.value),
)

watch([filter, options], () => {
  activeIndex.value = visible.value.length > 0 ? 0 : -1
})

function toggleLabel(name: string): void {
  const next = new Set(selected.value)
  if (next.has(name)) {
    next.delete(name)
  } else {
    next.add(name)
  }
  selected.value = next
}

function dotStyle(label: LabelItem): Record<string, string> {
  if (!label.color) {
    return {}
  }
  const hex = label.color.startsWith('#') ? label.color : `#${label.color}`
  return /^#[0-9a-fA-F]{6}$/.test(hex) ? { backgroundColor: hex } : {}
}

function labelStyle(label: LabelItem): Record<string, string> {
  if (!label.color) {
    return {}
  }
  const hex = label.color.startsWith('#') ? label.color : `#${label.color}`
  if (!/^#[0-9a-fA-F]{6}$/.test(hex)) {
    return {}
  }
  const red = Number.parseInt(hex.slice(1, 3), 16)
  const green = Number.parseInt(hex.slice(3, 5), 16)
  const blue = Number.parseInt(hex.slice(5, 7), 16)
  const luminance = 0.299 * red + 0.587 * green + 0.114 * blue
  return { backgroundColor: hex, color: luminance > 150 ? '#111111' : '#ffffff' }
}

function focusFilter(): void {
  filterInput.value?.focus()
  filterInput.value?.select()
}

function setActive(index: number): void {
  const total = visible.value.length
  if (total === 0) {
    activeIndex.value = -1
    return
  }
  activeIndex.value = (index + total) % total
  void nextTick(() => {
    const row = root.value?.querySelector<HTMLElement>(`[data-label-index="${activeIndex.value}"]`)
    row?.scrollIntoView({ block: 'nearest' })
  })
}

function isTextTarget(target: EventTarget | null): boolean {
  if (!(target instanceof HTMLElement)) {
    return false
  }
  if (target.isContentEditable) {
    return true
  }
  if (target instanceof HTMLInputElement) {
    return target.type !== 'checkbox'
  }
  return target instanceof HTMLTextAreaElement || target instanceof HTMLSelectElement
}

function selectedNames(): string[] {
  return [...selected.value]
}

function hasChanges(): boolean {
  return (
    selected.value.size !== initial.size ||
    [...selected.value].some((name) => !initial.has(name))
  )
}

function closeAndSave(): void {
  if (closed || !props.open) {
    return
  }
  closed = true
  if (hasChanges()) {
    emit('save', selectedNames())
  }
  emit('update:open', false)
}

function toggleEditor(): void {
  if (props.open) {
    closeAndSave()
    return
  }
  emit('update:open', true)
}

function onPointerDown(event: PointerEvent): void {
  if (closed || !props.open || !root.value) {
    return
  }
  const target = event.target
  if (!(target instanceof Node)) {
    return
  }
  if (root.value.contains(target)) {
    return
  }
  closeAndSave()
}

function onKeydown(event: KeyboardEvent): void {
  if (closed || !props.open) {
    return
  }
  if (event.key === 'Escape') {
    event.preventDefault()
    event.stopPropagation()
    closeAndSave()
    return
  }
  if ((event.ctrlKey || event.metaKey) && event.key === 'Enter') {
    event.preventDefault()
    event.stopPropagation()
    closeAndSave()
    return
  }
  const target = event.target
  const inFilter = target === filterInput.value
  if (event.key === '/' && !inFilter && !isTextTarget(target)) {
    event.preventDefault()
    focusFilter()
    return
  }
  if (event.key === 'ArrowDown') {
    event.preventDefault()
    setActive(activeIndex.value + 1)
    return
  }
  if (event.key === 'ArrowUp') {
    event.preventDefault()
    setActive(activeIndex.value - 1)
    return
  }
  if (event.key === 'Enter' || event.key === ' ') {
    if (inFilter && event.key === ' ') {
      return
    }
    if (
      event.key === ' ' &&
      target instanceof HTMLInputElement &&
      target.type === 'checkbox'
    ) {
      return
    }
    const label = visible.value[activeIndex.value]
    if (label) {
      event.preventDefault()
      toggleLabel(label.name)
    }
  }
}

function resetEditor(): void {
  initial = new Set(props.labels.map((label) => label.name))
  selected.value = new Set(initial)
  filter.value = ''
  activeIndex.value = options.value.length > 0 ? 0 : -1
  closed = false
}

function attachListeners(): void {
  document.addEventListener('pointerdown', onPointerDown, true)
  document.addEventListener('keydown', onKeydown, true)
}

function detachListeners(): void {
  document.removeEventListener('pointerdown', onPointerDown, true)
  document.removeEventListener('keydown', onKeydown, true)
}

watch(
  () => props.open,
  (isOpen) => {
    if (isOpen) {
      resetEditor()
      attachListeners()
      void nextTick(() => {
        activeIndex.value = visible.value.length > 0 ? 0 : -1
        focusFilter()
      })
    } else {
      detachListeners()
    }
  },
  { immediate: true },
)

onBeforeUnmount(() => {
  detachListeners()
  if (props.open && !closed && hasChanges()) {
    emit('save', selectedNames())
  }
})
</script>

<template>
  <div ref="root" class="label-editor-wrap position-relative d-flex flex-wrap align-items-center gap-1">
    <span
      v-if="showPrefix"
      class="small text-muted d-inline-flex align-items-center gap-1 me-1"
    >
      <MdIcon name="label" :size="14" />Labels:
    </span>
    <span
      v-for="label in labels"
      :key="label.name"
      class="badge rounded-pill"
      :class="label.color ? 'pr-label' : 'text-bg-secondary'"
      :style="labelStyle(label)"
    >
      {{ label.name }}
    </span>
    <button
      type="button"
      class="btn btn-link btn-sm p-0 label-edit-trigger"
      data-label-editor-trigger
      :title="triggerLabel"
      :aria-label="triggerLabel"
      :aria-expanded="open"
      @click="toggleEditor"
    >
      {{ triggerText }}
    </button>
    <div
      v-if="open"
      class="label-editor-popover"
      role="dialog"
      :aria-label="title"
    >
      <div class="d-flex align-items-center justify-content-between gap-2 mb-2">
        <strong class="label-editor-title">{{ title }}</strong>
        <button
          type="button"
          class="btn-close"
          aria-label="Close label editor"
          @click="closeAndSave"
        ></button>
      </div>
      <input
        ref="filterInput"
        v-model="filter"
        type="search"
        class="form-control form-control-sm label-editor-filter"
        placeholder="Filter labels..."
        aria-label="Filter labels"
        autocomplete="off"
      />
      <div class="label-editor-list">
        <p v-if="visible.length === 0" class="text-muted small mb-0 py-2">
          No labels match this filter.
        </p>
        <label
          v-for="(label, index) in visible"
          :key="label.name"
          class="label-option"
          :class="{ 'is-active': index === activeIndex }"
          :data-label-index="index"
          @click="activeIndex = index"
        >
          <input
            class="form-check-input label-option-check mt-1"
            type="checkbox"
            :checked="selected.has(label.name)"
            @change="toggleLabel(label.name)"
            @focus="activeIndex = index"
          />
          <span class="label-color-dot" :style="dotStyle(label)"></span>
          <span class="label-option-text">
            <span class="label-option-name">{{ label.name }}</span>
            <span v-if="label.description" class="label-option-description">
              {{ label.description }}
            </span>
          </span>
        </label>
      </div>
      <div class="label-editor-footer">
        Changes save when you close this panel.<br />
        <kbd>/</kbd> filter | <kbd>&uarr;&darr;</kbd> move | <kbd>Space</kbd>/<kbd>Enter</kbd> toggle<br />
        <kbd>Esc</kbd> or <kbd>Ctrl+Enter</kbd> save &amp; close
      </div>
    </div>
  </div>
</template>
