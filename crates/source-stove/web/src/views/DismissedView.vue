<!-- SPDX-License-Identifier: MPL-2.0 -->
<script setup lang="ts">
import { onMounted, ref } from 'vue'
import { api, errorMessage } from '../api'
import MdIcon from '../components/MdIcon.vue'
import { navigate } from '../router'
import type { RepositoryView } from '../types'

const repositories = ref<RepositoryView[]>([])
const loading = ref(true)
const error = ref('')
const busyId = ref('')

async function load(): Promise<void> {
  loading.value = true
  error.value = ''
  try {
    repositories.value = await api.dismissedRepositories()
  } catch (caught) {
    error.value = errorMessage(caught instanceof Error ? caught : String(caught))
  } finally {
    loading.value = false
  }
}

async function restore(repository: RepositoryView): Promise<void> {
  busyId.value = repository.id
  error.value = ''
  try {
    await api.restoreRepository(repository.id)
    repositories.value = repositories.value.filter((item) => item.id !== repository.id)
  } catch (caught) {
    error.value = errorMessage(caught instanceof Error ? caught : String(caught))
  } finally {
    busyId.value = ''
  }
}

onMounted(load)
</script>

<template>
  <div>
    <div class="d-flex flex-wrap align-items-center justify-content-between gap-2 mb-4">
      <div>
        <h1 class="h2 mb-1"><MdIcon name="dismissed" :size="24" class="me-1" />Dismissed repositories</h1>
        <p class="text-muted mb-0">
          Repositories hidden from the home and discovery pages. Un-dismiss one to bring it back.
        </p>
      </div>
      <button class="btn btn-outline-secondary" @click="navigate('/repositories')">
        <MdIcon name="back" :size="16" class="me-1" />Back to discover
      </button>
    </div>

    <div v-if="error" class="alert alert-danger">{{ error }}</div>
    <div v-if="loading" class="text-center py-5 text-muted">Loading...</div>

    <div v-else-if="repositories.length === 0" class="card repo-card">
      <div class="card-body text-center py-5 text-muted">
        No dismissed repositories.
      </div>
    </div>

    <div v-else class="row row-cols-1 row-cols-md-2 g-3">
      <div v-for="repository in repositories" :key="repository.id" class="col">
        <div class="card repo-card h-100">
          <div class="card-body">
            <div class="d-flex justify-content-between align-items-start gap-2 mb-2">
              <div>
                <h2 class="h6 mb-0">{{ repository.name }}</h2>
                <span class="repo-path text-muted">{{ repository.path }}</span>
              </div>
              <div class="d-flex gap-1">
                <span class="badge text-bg-dark">{{ repository.provider_name }}</span>
                <span v-if="repository.setup" class="badge text-bg-success">Set up</span>
              </div>
            </div>
            <p v-if="repository.description" class="small text-muted mb-2">
              {{ repository.description }}
            </p>
          </div>
          <div class="card-footer bg-transparent d-flex flex-wrap gap-2">
            <a
              class="btn btn-sm btn-outline-dark"
              :href="repository.web_url"
              target="_blank"
              rel="noopener noreferrer"
            >
              <MdIcon name="openNew" :size="14" class="me-1" />Open
            </a>
            <button
              class="btn btn-sm btn-warning"
              :disabled="busyId === repository.id"
              @click="restore(repository)"
            >
              <MdIcon name="restore" :size="14" class="me-1" />Un-dismiss
            </button>
          </div>
        </div>
      </div>
    </div>
  </div>
</template>
