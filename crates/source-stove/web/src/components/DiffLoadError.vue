<!-- SPDX-License-Identifier: MPL-2.0 -->
<script setup lang="ts">
function reload(): void {
  window.location.reload()
}
</script>

<template>
  <div class="alert alert-warning d-flex flex-wrap align-items-center justify-content-between gap-2 m-3 mb-0 small">
    <span>The diff viewer could not be loaded. A new version may have been deployed.</span>
    <button type="button" class="btn btn-sm btn-outline-dark" @click="reload">Reload</button>
  </div>
</template>
