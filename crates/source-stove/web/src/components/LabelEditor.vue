<!-- SPDX-License-Identifier: MPL-2.0 -->
<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import type { LabelItem } from '../types'

const props = defineProps<{
  labels: LabelItem[]
  availableLabels: LabelItem[]
}>()

const emit = defineEmits<{
  save: [labels: string[]]
  close: []
}>()

const initial = new Set(props.labels.map((label) => label.name))
const selected = ref<Set<string>>(new Set(initial))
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
  if (closed) {
    return
  }
  closed = true
  if (hasChanges()) {
    emit('save', selectedNames())
  }
  emit('close')
}

function onPointerDown(event: PointerEvent): void {
  if (closed || !root.value) {
    return
  }
  const target = event.target
  if (!(target instanceof Node)) {
    return
  }
  if (root.value.contains(target)) {
    return
  }
  if (target instanceof HTMLElement && target.closest('[data-label-editor-trigger]')) {
    return
  }
  closeAndSave()
}

function onKeydown(event: KeyboardEvent): void {
  if (closed) {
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

onMounted(() => {
  document.addEventListener('pointerdown', onPointerDown, true)
  document.addEventListener('keydown', onKeydown, true)
  activeIndex.value = visible.value.length > 0 ? 0 : -1
  void nextTick(() => focusFilter())
})

onBeforeUnmount(() => {
  document.removeEventListener('pointerdown', onPointerDown, true)
  document.removeEventListener('keydown', onKeydown, true)
  if (!closed && hasChanges()) {
    emit('save', selectedNames())
  }
})
</script>

<template>
  <div
    ref="root"
    class="label-editor-popover"
    role="dialog"
    aria-label="Apply labels to this pull request"
  >
    <div class="d-flex align-items-center justify-content-between gap-2 mb-2">
      <strong class="label-editor-title">Apply labels to this pull request</strong>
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
</template>
