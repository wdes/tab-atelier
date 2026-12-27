<!-- SPDX-License-Identifier: MPL-2.0 -->
<script setup lang="ts">
import { computed } from 'vue'
import { highlightSource } from '../syntax'

const props = defineProps<{
  source: string
  path: string
}>()

const highlighted = computed(() => highlightSource(props.source, props.path))
</script>

<template>
  <pre class="pr-file-source"><code class="hljs" v-html="highlighted"></code></pre>
</template>
