<!-- SPDX-License-Identifier: MPL-2.0 -->
<script setup lang="ts">
import { computed, onMounted, ref } from 'vue'
import { api, errorMessage } from '../api'
import MdIcon from '../components/MdIcon.vue'
import { navigate, repositoryActionsPath, repositoryItemsPath, startWorkflowFor } from '../router'
import type { RepositoryView } from '../types'

const repositories = ref<RepositoryView[]>([])
const loading = ref(true)
const error = ref('')
const search = ref('')
const busyId = ref('')
const favoriteBusyId = ref('')

const filtered = computed(() => {
  const needle = search.value.trim().toLowerCase()
  const matching = !needle
    ? repositories.value
    : repositories.value.filter(
        (repository) =>
          repository.path.toLowerCase().includes(needle) ||
          repository.name.toLowerCase().includes(needle) ||
          repository.provider_name.toLowerCase().includes(needle),
      )
  return [...matching].sort(
    (a, b) => Number(b.favorite) - Number(a.favorite) || a.path.localeCompare(b.path),
  )
})

async function load(): Promise<void> {
  loading.value = true
  error.value = ''
  try {
    repositories.value = await api.repositories()
  } catch (caught) {
    error.value = errorMessage(caught instanceof Error ? caught : String(caught))
  } finally {
    loading.value = false
  }
}

function replaceRepository(updated: RepositoryView): void {
  const index = repositories.value.findIndex((repository) => repository.id === updated.id)
  if (index >= 0) {
    repositories.value[index] = updated
  }
}

function openItems(repository: RepositoryView, kind: 'issues' | 'pull-requests'): void {
  navigate(repositoryItemsPath(repository.id, kind))
}

async function setup(repository: RepositoryView): Promise<void> {
  busyId.value = repository.id
  error.value = ''
  try {
    replaceRepository(await api.setupRepository(repository.id))
  } catch (caught) {
    error.value = errorMessage(caught instanceof Error ? caught : String(caught))
  } finally {
    busyId.value = ''
  }
}

async function toggleFavorite(repository: RepositoryView): Promise<void> {
  favoriteBusyId.value = repository.id
  error.value = ''
  try {
    replaceRepository(await api.toggleFavoriteRepository(repository.id))
  } catch (caught) {
    error.value = errorMessage(caught instanceof Error ? caught : String(caught))
  } finally {
    favoriteBusyId.value = ''
  }
}

async function refreshCounts(repository: RepositoryView): Promise<void> {
  busyId.value = repository.id
  error.value = ''
  try {
    replaceRepository(await api.refreshRepository(repository.id))
  } catch (caught) {
    error.value = errorMessage(caught instanceof Error ? caught : String(caught))
  } finally {
    busyId.value = ''
  }
}

async function dismiss(repository: RepositoryView): Promise<void> {
  busyId.value = repository.id
  error.value = ''
  try {
    await api.dismissRepository(repository.id)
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
        <h1 class="h2 mb-1">Discover repositories</h1>
        <p class="text-muted mb-0">
          Repositories discovered from your sources. Set up the ones you want on the home page.
        </p>
      </div>
      <button class="btn btn-outline-secondary" @click="navigate('/sources')">
        <MdIcon name="sources" :size="16" class="me-1" />Manage sources
      </button>
    </div>

    <div v-if="error" class="alert alert-danger">{{ error }}</div>

    <div class="mb-3">
      <input
        v-model="search"
        class="form-control"
        placeholder="Filter by name, path or provider"
        aria-label="Filter repositories"
      />
    </div>

    <div v-if="loading" class="text-center py-5 text-muted">Loading...</div>

    <div v-else-if="filtered.length === 0" class="card repo-card">
      <div class="card-body text-center py-5 text-muted">
        <template v-if="repositories.length === 0">
          No repositories discovered yet. Add a source and sync it first.
        </template>
        <template v-else>No repository matches this filter.</template>
      </div>
    </div>

    <div v-else class="row row-cols-1 row-cols-md-2 g-3">
      <div v-for="repository in filtered" :key="repository.id" class="col">
        <div class="card repo-card h-100">
          <div class="card-body">
            <div class="d-flex justify-content-between align-items-start gap-2 mb-2">
              <div class="d-flex align-items-start gap-2">
                <button
                  type="button"
                  class="btn btn-link p-0 favorite-star"
                  :class="{ active: repository.favorite }"
                  :disabled="favoriteBusyId === repository.id"
                  :aria-label="repository.favorite ? 'Remove from favorites' : 'Add to favorites'"
                  :title="repository.favorite ? 'Remove from favorites' : 'Add to favorites'"
                  @click="toggleFavorite(repository)"
                >
                  <MdIcon :name="repository.favorite ? 'star' : 'starOutline'" :size="20" />
                </button>
                <div>
                  <h2 class="h6 mb-0">{{ repository.name }}</h2>
                  <span class="repo-path text-muted">{{ repository.path }}</span>
                </div>
              </div>
              <div class="d-flex gap-1">
                <span class="badge text-bg-dark">{{ repository.provider_name }}</span>
                <span v-if="repository.setup" class="badge text-bg-success">Set up</span>
                <span v-else class="badge text-bg-secondary">Not set up</span>
              </div>
            </div>
            <p v-if="repository.description" class="small text-muted mb-2">
              {{ repository.description }}
            </p>
            <div
              v-if="
                repository.setup &&
                (repository.counts.issues !== null || repository.counts.open_prs !== null)
              "
              class="d-flex flex-wrap gap-2"
            >
              <button
                v-if="repository.has_issues !== false && repository.counts.issues !== null"
                type="button"
                class="badge stat-pill stat-link"
                @click="openItems(repository, 'issues')"
              >
                <MdIcon name="bugOutline" :size="14" class="me-1" />Issues:
                {{ repository.counts.issues }}
              </button>
              <button
                v-if="
                  repository.has_pull_requests !== false && repository.counts.open_prs !== null
                "
                type="button"
                class="badge stat-pill stat-link"
                @click="openItems(repository, 'pull-requests')"
              >
                <MdIcon name="pullRequest" :size="14" class="me-1" />Open PRs:
                {{ repository.counts.open_prs }}
              </button>
            </div>
            <div v-if="repository.counts.error" class="small text-danger mt-2">
              {{ repository.counts.error }}
            </div>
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
              v-if="!repository.setup"
              class="btn btn-sm btn-primary"
              :disabled="busyId === repository.id"
              @click="setup(repository)"
            >
              <MdIcon name="plus" :size="14" class="me-1" />Set up
            </button>
            <button
              v-if="repository.setup"
              class="btn btn-sm btn-outline-secondary"
              :disabled="busyId === repository.id"
              @click="refreshCounts(repository)"
            >
              <MdIcon name="refresh" :size="14" class="me-1" />Refresh counts
            </button>
            <button
              v-if="repository.has_actions !== false"
              class="btn btn-sm btn-outline-primary"
              @click="navigate(repositoryActionsPath(repository.id))"
            >
              <MdIcon name="workflows" :size="14" class="me-1" />Actions
            </button>
            <button class="btn btn-sm btn-outline-primary" @click="startWorkflowFor([repository.id])">
              <MdIcon name="play" :size="14" class="me-1" />Run workflow
            </button>
            <button
              class="btn btn-sm btn-outline-danger"
              :disabled="busyId === repository.id"
              @click="dismiss(repository)"
            >
              <MdIcon name="dismissed" :size="14" class="me-1" />Dismiss
            </button>
          </div>
        </div>
      </div>
    </div>
  </div>
</template>
