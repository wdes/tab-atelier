<!-- SPDX-License-Identifier: MPL-2.0 -->
<script setup lang="ts">
defineProps<{ message: string }>()
</script>

<template>
  <div v-if="message" class="alert alert-danger small py-2 mb-2" role="alert">{{ message }}</div>
</template>
