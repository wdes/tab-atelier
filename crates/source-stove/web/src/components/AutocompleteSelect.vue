<!-- SPDX-License-Identifier: MPL-2.0 -->
<script setup lang="ts">
/**
 * Searchable autocomplete dropdown.
 *
 * Always renders the input + listbox (no native select fallback), supports
 * typed custom values when requested, and teleports the list so it survives
 * scrolling containers.
 */
import { computed, onBeforeUnmount, ref, useId, watch } from 'vue'
import { highlightMatch } from '../highlightMatch'

interface AutocompleteOptionPart {
  text: string
  bold?: boolean
  muted?: boolean
}

interface AutocompleteOption {
  value: string
  label: string
  parts?: AutocompleteOptionPart[]
}

const props = withDefaults(
  defineProps<{
    modelValue?: string
    options?: AutocompleteOption[]
    placeholder?: string
    disabled?: boolean
    id?: string
    ariaLabel?: string
    inputClass?: string | Record<string, boolean>
    allowCustomValue?: boolean
    inputTestId?: string
    noResultsText?: string
    autocomplete?: string
  }>(),
  {
    modelValue: '',
    options: () => [],
    placeholder: '',
    disabled: false,
    id: '',
    ariaLabel: '',
    inputClass: '',
    allowCustomValue: false,
    inputTestId: '',
    noResultsText: 'No results',
    autocomplete: 'off',
  },
)

const emit = defineEmits<{
  'update:modelValue': [value: string]
}>()

const DROPDOWN_MAX_HEIGHT = 240

const generatedId = useId()
const inputRef = ref<HTMLInputElement | null>(null)
const query = ref('')
const open = ref(false)
const highlightIndex = ref(-1)
const dropdownTop = ref(0)
const dropdownOpenUpward = ref(false)
const dropdownBottom = ref(0)
const dropdownLeft = ref(0)
const dropdownWidth = ref(0)
const dropdownMaxWidth = ref(0)
let blurTimer: ReturnType<typeof setTimeout> | null = null

const baseId = computed(() => (props.id !== '' ? props.id : generatedId))
const listboxId = computed(() => `${baseId.value}-listbox`)
const statusId = computed(() => `${baseId.value}-status`)
const widgetLabel = computed(() => props.ariaLabel || props.placeholder)

const selectedLabel = computed(() => {
  const match = props.options.find((option) => option.value === props.modelValue)
  if (match) {
    return match.label
  }
  if (props.allowCustomValue && props.modelValue !== '') {
    return props.modelValue
  }
  return ''
})

const filteredOptions = computed(() => {
  if (!query.value) {
    return props.options
  }
  const needle = query.value.toLowerCase()
  return props.options.filter((option) => option.label.toLowerCase().includes(needle))
})

const showListbox = computed(() => open.value && filteredOptions.value.length > 0)
const popupOpen = computed(
  () => open.value && (filteredOptions.value.length > 0 || query.value !== ''),
)
const activeOptionId = computed(() => {
  if (!showListbox.value || highlightIndex.value < 0) {
    return undefined
  }
  return optionId(highlightIndex.value)
})
const dropdownMaxHeightPx = computed(() => `${DROPDOWN_MAX_HEIGHT}px`)

query.value = selectedLabel.value
watch(
  () => props.modelValue,
  () => {
    query.value = selectedLabel.value
  },
)
watch(
  () => props.options,
  () => {
    query.value = selectedLabel.value
  },
)

function optionId(index: number): string {
  return `${baseId.value}-option-${String(index)}`
}

function onInputFocus(): void {
  if (blurTimer !== null) {
    clearTimeout(blurTimer)
    blurTimer = null
  }
  open.value = true
  if (!props.allowCustomValue) {
    query.value = ''
  }
  highlightIndex.value = -1
  repositionDropdown()
  attachReflowListeners()
}

function onInputBlur(): void {
  blurTimer = setTimeout(() => {
    blurTimer = null
    open.value = false
    detachReflowListeners()
    if (props.allowCustomValue) {
      const matched = props.options.find((option) => option.label === query.value)
      if (matched) {
        emit('update:modelValue', matched.value)
      } else {
        emit('update:modelValue', query.value)
      }
      return
    }
    query.value = selectedLabel.value
  }, 200)
}

function onInputChange(event: Event): void {
  query.value = (event.target as HTMLInputElement).value
  open.value = true
  highlightIndex.value = -1
  repositionDropdown()
}

function onKeydown(event: KeyboardEvent): void {
  if (event.key === 'ArrowDown') {
    event.preventDefault()
    if (highlightIndex.value < filteredOptions.value.length - 1) {
      highlightIndex.value++
    }
  } else if (event.key === 'ArrowUp') {
    event.preventDefault()
    if (highlightIndex.value > 0) {
      highlightIndex.value--
    }
  } else if (event.key === 'Enter') {
    event.preventDefault()
    const highlighted = filteredOptions.value[highlightIndex.value]
    if (highlighted !== undefined) {
      selectOption(highlighted)
    } else if (props.allowCustomValue) {
      emit('update:modelValue', query.value)
      open.value = false
      detachReflowListeners()
      inputRef.value?.blur()
    }
  } else if (event.key === 'Escape') {
    open.value = false
    detachReflowListeners()
    query.value = selectedLabel.value
    inputRef.value?.blur()
  }
}

function selectOption(option: AutocompleteOption): void {
  emit('update:modelValue', option.value)
  query.value = option.label
  open.value = false
  detachReflowListeners()
}

function repositionDropdown(): void {
  const input = inputRef.value
  if (!input) {
    return
  }
  const rect = input.getBoundingClientRect()
  const spaceBelow = document.documentElement.clientHeight - rect.bottom
  const spaceAbove = rect.top
  const openUpward = spaceBelow < DROPDOWN_MAX_HEIGHT && spaceAbove > spaceBelow
  dropdownOpenUpward.value = openUpward
  dropdownBottom.value = Math.max(8, document.documentElement.clientHeight - rect.top)
  dropdownTop.value = rect.bottom
  dropdownLeft.value = rect.left
  dropdownWidth.value = rect.width
  const viewport = document.documentElement.clientWidth
  dropdownMaxWidth.value = Math.max(rect.width, viewport - rect.left - 8)
}

function attachReflowListeners(): void {
  window.addEventListener('scroll', repositionDropdown, true)
  window.addEventListener('resize', repositionDropdown)
}

function detachReflowListeners(): void {
  window.removeEventListener('scroll', repositionDropdown, true)
  window.removeEventListener('resize', repositionDropdown)
}

onBeforeUnmount(() => {
  detachReflowListeners()
  if (blurTimer !== null) {
    clearTimeout(blurTimer)
  }
})
</script>

<template>
  <div class="flex-grow-1" style="min-width: 0">
    <input
      :id="id || undefined"
      ref="inputRef"
      type="text"
      :data-testid="inputTestId || undefined"
      class="form-control"
      :class="inputClass"
      :placeholder="placeholder"
      :disabled="disabled"
      :value="query"
      :autocomplete="autocomplete"
      role="combobox"
      aria-autocomplete="list"
      :aria-label="widgetLabel || undefined"
      :aria-expanded="popupOpen ? 'true' : 'false'"
      :aria-controls="showListbox ? listboxId : undefined"
      :aria-activedescendant="activeOptionId"
      @focus="onInputFocus"
      @blur="onInputBlur"
      @input="onInputChange"
      @keydown="onKeydown"
    />
    <Teleport to="body">
      <ul
        v-if="showListbox"
        :id="listboxId"
        role="listbox"
        :aria-label="widgetLabel || undefined"
        class="list-group shadow-sm"
        :style="{
          position: 'fixed',
          ...(dropdownOpenUpward
            ? { bottom: dropdownBottom + 'px' }
            : { top: dropdownTop + 'px' }),
          left: dropdownLeft + 'px',
          minWidth: dropdownWidth + 'px',
          width: 'max-content',
          maxWidth: dropdownMaxWidth + 'px',
          zIndex: 1060,
          maxHeight: dropdownMaxHeightPx,
          overflowY: 'auto',
        }"
      >
        <li
          v-for="(option, index) in filteredOptions"
          :id="optionId(index)"
          :key="option.value"
          role="option"
          :aria-selected="index === highlightIndex ? 'true' : 'false'"
          class="list-group-item list-group-item-action"
          :class="{ active: index === highlightIndex }"
          style="cursor: pointer"
          @mousedown.prevent="selectOption(option)"
        >
          <template v-if="option.parts && option.parts.length">
            <span
              v-for="(part, partIndex) in option.parts"
              :key="partIndex"
              :class="{ 'fw-bold': part.bold, 'text-muted': part.muted }"
            >{{ part.text }}</span>
          </template>
          <span v-else v-html="highlightMatch(option.label, query)"></span>
        </li>
      </ul>
      <div
        v-if="open && filteredOptions.length === 0 && query"
        :id="statusId"
        role="status"
        aria-live="polite"
        class="list-group shadow-sm"
        :style="{
          position: 'fixed',
          ...(dropdownOpenUpward
            ? { bottom: dropdownBottom + 'px' }
            : { top: dropdownTop + 'px' }),
          left: dropdownLeft + 'px',
          minWidth: dropdownWidth + 'px',
          width: 'max-content',
          maxWidth: dropdownMaxWidth + 'px',
          zIndex: 1060,
        }"
      >
        <div class="list-group-item text-muted">{{ noResultsText }}</div>
      </div>
    </Teleport>
  </div>
</template>
