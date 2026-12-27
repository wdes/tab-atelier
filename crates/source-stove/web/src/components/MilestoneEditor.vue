<!-- SPDX-License-Identifier: MPL-2.0 -->
<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, ref, useId, watch } from 'vue'
import type { MilestoneItem } from '../types'
import MdIcon from './MdIcon.vue'

interface MilestoneOption {
  id: number | null
  title: string
  description: string
  dueOn: string | null
  state: string | null
}

const props = withDefaults(
  defineProps<{
    milestone?: MilestoneItem | null
    availableMilestones: MilestoneItem[]
    open?: boolean
    showPrefix?: boolean
    title?: string
    triggerTitle?: string
  }>(),
  {
    milestone: null,
    open: false,
    showPrefix: false,
    title: 'Set milestone',
  },
)

const emit = defineEmits<{
  save: [milestoneId: number | null]
  'update:open': [open: boolean]
}>()

const groupName = `milestone-option-${useId()}`
let initial: number | null = null
const selectedId = ref<number | null>(null)
const filter = ref('')
const activeIndex = ref(0)
const filterInput = ref<HTMLInputElement | null>(null)
const root = ref<HTMLElement | null>(null)
let closed = false

const options = computed<MilestoneOption[]>(() => {
  const map = new Map<number, MilestoneItem>()
  for (const milestone of props.availableMilestones) {
    if (!map.has(milestone.id)) {
      map.set(milestone.id, milestone)
    }
  }
  if (props.milestone && !map.has(props.milestone.id)) {
    map.set(props.milestone.id, props.milestone)
  }
  const items = [...map.values()].sort((left, right) => left.title.localeCompare(right.title))
  return [
    {
      id: null,
      title: 'No milestone',
      description: 'Clear the current milestone',
      dueOn: null,
      state: null,
    },
    ...items.map((milestone) => ({
      id: milestone.id,
      title: milestone.title,
      description: milestone.description ?? '',
      dueOn: milestone.due_on ?? null,
      state: milestone.state ?? null,
    })),
  ]
})

const visible = computed(() => {
  const query = filter.value.trim().toLowerCase()
  if (!query) {
    return options.value
  }
  return options.value.filter(
    (option) =>
      option.title.toLowerCase().includes(query) ||
      option.description.toLowerCase().includes(query),
  )
})

const triggerText = computed(() => (props.milestone ? 'Edit milestone' : 'Add milestone'))
const triggerLabel = computed(
  () => props.triggerTitle ?? (props.open ? 'Close milestone editor' : triggerText.value),
)

watch([filter, options], () => {
  activeIndex.value = visible.value.length > 0 ? 0 : -1
})

function selectMilestone(id: number | null): void {
  selectedId.value = id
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
    const row = root.value?.querySelector<HTMLElement>(
      `[data-milestone-index="${activeIndex.value}"]`,
    )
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
    return target.type !== 'radio'
  }
  return target instanceof HTMLTextAreaElement || target instanceof HTMLSelectElement
}

function hasChanges(): boolean {
  return selectedId.value !== initial
}

function closeAndSave(): void {
  if (closed || !props.open) {
    return
  }
  closed = true
  if (hasChanges()) {
    emit('save', selectedId.value)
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
    if (event.key === ' ' && target instanceof HTMLInputElement && target.type === 'radio') {
      return
    }
    const option = visible.value[activeIndex.value]
    if (option) {
      event.preventDefault()
      selectMilestone(option.id)
    }
  }
}

function resetEditor(): void {
  initial = props.milestone?.id ?? null
  selectedId.value = initial
  filter.value = ''
  const selectedIndex = options.value.findIndex((option) => option.id === initial)
  activeIndex.value = selectedIndex >= 0 ? selectedIndex : options.value.length > 0 ? 0 : -1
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
    emit('save', selectedId.value)
  }
})
</script>

<template>
  <div
    ref="root"
    class="label-editor-wrap milestone-editor-wrap position-relative d-flex flex-wrap align-items-center gap-1"
  >
    <span
      v-if="showPrefix"
      class="small text-muted d-inline-flex align-items-center gap-1 me-1"
    >
      <MdIcon name="calendar" :size="14" />Milestone:
    </span>
    <span
      v-if="milestone"
      class="badge rounded-pill text-bg-info milestone-badge"
      :title="milestone.description ?? milestone.title"
    >
      {{ milestone.title }}
    </span>
    <button
      type="button"
      class="btn btn-link btn-sm p-0 label-edit-trigger"
      data-milestone-editor-trigger
      :title="triggerLabel"
      :aria-label="triggerLabel"
      :aria-expanded="open"
      @click="toggleEditor"
    >
      {{ triggerText }}
    </button>
    <div
      v-if="open"
      class="label-editor-popover milestone-editor-popover"
      role="dialog"
      :aria-label="title"
    >
      <div class="d-flex align-items-center justify-content-between gap-2 mb-2">
        <strong class="label-editor-title">{{ title }}</strong>
        <button
          type="button"
          class="btn-close"
          aria-label="Close milestone editor"
          @click="closeAndSave"
        ></button>
      </div>
      <input
        ref="filterInput"
        v-model="filter"
        type="search"
        class="form-control form-control-sm label-editor-filter"
        placeholder="Filter milestones..."
        aria-label="Filter milestones"
        autocomplete="off"
      />
      <div class="label-editor-list">
        <p v-if="visible.length === 0" class="text-muted small mb-0 py-2">
          No milestones match this filter.
        </p>
        <label
          v-for="(option, index) in visible"
          :key="option.id ?? 'none'"
          class="label-option milestone-option"
          :class="{ 'is-active': index === activeIndex }"
          :data-milestone-index="index"
          @click="activeIndex = index"
        >
          <input
            class="form-check-input label-option-check mt-1"
            type="radio"
            :name="groupName"
            :checked="selectedId === option.id"
            @change="selectMilestone(option.id)"
            @focus="activeIndex = index"
          />
          <span class="label-option-text">
            <span class="label-option-name">
              {{ option.title }}
              <span
                v-if="
                  option.state &&
                  option.state !== 'active' &&
                  option.state !== 'open'
                "
                class="badge text-bg-secondary ms-1"
              >
                {{ option.state }}
              </span>
            </span>
            <span v-if="option.description" class="label-option-description">
              {{ option.description }}
            </span>
            <span v-if="option.dueOn" class="label-option-description">
              Due {{ option.dueOn.slice(0, 10) }}
            </span>
          </span>
        </label>
      </div>
      <div class="label-editor-footer">
        Changes save when you close this panel.<br />
        <kbd>/</kbd> filter | <kbd>&uarr;&darr;</kbd> move | <kbd>Space</kbd>/<kbd>Enter</kbd> select<br />
        <kbd>Esc</kbd> or <kbd>Ctrl+Enter</kbd> save &amp; close
      </div>
    </div>
  </div>
</template>
