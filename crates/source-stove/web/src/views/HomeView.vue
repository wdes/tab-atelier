<!-- SPDX-License-Identifier: MPL-2.0 -->
<script setup lang="ts">
import { onMounted, ref } from 'vue'
import { api, errorMessage } from '../api'
import { formatDateTime } from '../datetime'
import MdIcon from '../components/MdIcon.vue'
import { navigate, projectPath, repositoryActionsPath, repositoryItemsPath, startWorkflowFor } from '../router'
import type { Overview, RepositoryView } from '../types'

const overview = ref<Overview | null>(null)
const loading = ref(true)
const error = ref('')
const busyId = ref('')
const favoriteBusyId = ref('')

async function load(): Promise<void> {
  loading.value = true
  error.value = ''
  try {
    overview.value = await api.overview()
  } catch (caught) {
    error.value = errorMessage(caught instanceof Error ? caught : String(caught))
  } finally {
    loading.value = false
  }
}

async function toggleFavorite(repository: RepositoryView): Promise<void> {
  favoriteBusyId.value = repository.id
  error.value = ''
  try {
    const updated = await api.toggleFavoriteRepository(repository.id)
    if (overview.value) {
      const index = overview.value.repositories.findIndex((item) => item.id === updated.id)
      if (index >= 0) {
        overview.value.repositories[index] = updated
        overview.value.repositories.sort(
          (a, b) => Number(b.favorite) - Number(a.favorite) || a.path.localeCompare(b.path),
        )
      }
    }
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
    const updated = await api.refreshRepository(repository.id)
    if (overview.value) {
      const index = overview.value.repositories.findIndex((item) => item.id === updated.id)
      if (index >= 0) {
        overview.value.repositories[index] = updated
      }
    }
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
    await load()
  } catch (caught) {
    error.value = errorMessage(caught instanceof Error ? caught : String(caught))
  } finally {
    busyId.value = ''
  }
}

function openItems(repository: RepositoryView, kind: 'issues' | 'pull-requests'): void {
  navigate(repositoryItemsPath(repository.id, kind))
}

function projectName(projectId: string | null): string {
  if (!projectId || !overview.value) {
    return ''
  }
  return overview.value.projects.find((project) => project.id === projectId)?.name ?? ''
}

onMounted(load)
</script>

<template>
  <div>
    <div class="d-flex flex-wrap align-items-center justify-content-between gap-2 mb-4">
      <div>
        <h1 class="h2 mb-1">Home</h1>
        <p class="text-muted mb-0">Repositories set up in Source Stove, grouped by project.</p>
      </div>
      <div class="d-flex gap-2">
        <button class="btn btn-outline-secondary" @click="navigate('/repositories')">
          <MdIcon name="discover" :size="16" class="me-1" />Discover repositories
        </button>
        <button class="btn btn-primary" @click="navigate('/sources')">
          <MdIcon name="plus" :size="16" class="me-1" />Add source
        </button>
      </div>
    </div>

    <div v-if="error" class="alert alert-danger">{{ error }}</div>

    <div v-if="loading" class="text-center py-5 text-muted">Loading...</div>

    <template v-else-if="overview">
      <section v-if="overview.projects.length > 0" class="mb-4">
        <div class="d-flex align-items-center justify-content-between mb-3">
          <h2 class="h5 mb-0">Projects</h2>
          <button class="btn btn-sm btn-outline-secondary" @click="navigate('/projects')">
            <MdIcon name="projects" :size="14" class="me-1" />Manage projects
          </button>
        </div>
        <div class="row row-cols-1 row-cols-md-2 row-cols-xl-3 g-3">
          <div v-for="project in overview.projects" :key="project.id" class="col">
            <div class="card repo-card h-100">
              <div class="card-body d-flex align-items-center justify-content-between">
                <div>
                  <div class="fw-semibold">{{ project.name }}</div>
                  <a
                    class="small text-muted d-inline-flex align-items-center gap-1 text-decoration-none"
                    :href="projectPath(project.id)"
                    @click.prevent="navigate(projectPath(project.id))"
                  >
                    <MdIcon name="projects" :size="14" />
                    {{ project.repository_count }} repositories
                  </a>
                </div>
                <button
                  class="btn btn-sm btn-outline-secondary"
                  @click="navigate(projectPath(project.id))"
                >
                  <MdIcon name="openNew" :size="14" class="me-1" />Open
                </button>
              </div>
            </div>
          </div>
        </div>
      </section>

      <section v-if="overview.repositories.length > 0">
        <div class="d-flex align-items-center justify-content-between mb-3">
          <h2 class="h5 mb-0">Repositories</h2>
          <span class="badge text-bg-light">{{ overview.repositories.length }}</span>
        </div>
        <div class="row row-cols-1 row-cols-md-2 row-cols-xl-3 g-3">
          <div v-for="repository in overview.repositories" :key="repository.id" class="col">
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
                      <h3 class="h6 mb-0">{{ repository.name }}</h3>
                      <span class="repo-path text-muted">{{ repository.path }}</span>
                    </div>
                  </div>
                  <span class="badge text-bg-dark">{{ repository.provider_name }}</span>
                </div>
                <p v-if="repository.description" class="small text-muted mb-2">
                  {{ repository.description }}
                </p>
                <div class="d-flex flex-wrap gap-1 mb-2">
                  <span v-if="repository.source_label" class="badge text-bg-light">
                    {{ repository.source_label }}
                  </span>
                  <span v-if="repository.project_id" class="badge text-bg-info">
                    {{ projectName(repository.project_id) }}
                  </span>
                </div>
                <div v-if="repository.setup" class="d-flex flex-wrap align-items-center gap-2 mb-2">
                  <template v-if="repository.counts.issues !== null || repository.counts.open_prs !== null">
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
                        repository.has_pull_requests !== false &&
                        repository.counts.open_prs !== null
                      "
                      type="button"
                      class="badge stat-pill stat-link"
                      @click="openItems(repository, 'pull-requests')"
                    >
                      <MdIcon name="pullRequest" :size="14" class="me-1" />Open PRs:
                      {{ repository.counts.open_prs }}
                    </button>
                  </template>
                  <span v-else-if="!repository.counts.error" class="small text-muted">
                    Counts not loaded yet
                  </span>
                  <span v-if="repository.counts.error" class="small text-danger">
                    {{ repository.counts.error }}
                  </span>
                </div>
                <div class="small text-muted mt-2">
                  Counts refreshed: {{ formatDateTime(repository.counts.refreshed_at) }}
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
                <button
                  class="btn btn-sm btn-outline-primary"
                  @click="startWorkflowFor([repository.id])"
                >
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
      </section>

      <div
        v-if="overview.projects.length === 0 && overview.repositories.length === 0"
        class="card repo-card"
      >
        <div class="card-body text-center py-5">
          <h2 class="h4">No projects or repositories yet</h2>
          <p class="text-muted mb-3">
            Enroll an API key in Sources, then set up repositories from the Discover page. Nothing
            is listed here until you set a repository up.
          </p>
          <div class="d-flex justify-content-center gap-2">
            <button class="btn btn-primary" @click="navigate('/sources')">
              <MdIcon name="plus" :size="16" class="me-1" />Add a source
            </button>
            <button class="btn btn-outline-secondary" @click="navigate('/projects')">
              <MdIcon name="projects" :size="16" class="me-1" />Create a project
            </button>
          </div>
        </div>
      </div>
    </template>
  </div>
</template>
