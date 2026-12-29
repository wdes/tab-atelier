<!-- SPDX-License-Identifier: MPL-2.0 -->
<script setup lang="ts">
import { onMounted, ref } from 'vue'
import { api, errorMessage } from '../api'
import { formatDateTime } from '../datetime'
import BackButton from '../components/BackButton.vue'
import MdIcon from '../components/MdIcon.vue'
import { navigate, repositoryActionsPath, repositoryItemsPath, startWorkflowFor } from '../router'
import type { ProjectView, RepositoryView } from '../types'

const props = defineProps<{ projectId: string }>()

const loading = ref(true)
const error = ref('')
const project = ref<ProjectView | null>(null)
const repositories = ref<RepositoryView[]>([])
const busyId = ref('')

async function load(): Promise<void> {
  loading.value = true
  error.value = ''
  try {
    const [projectList, repositoryList] = await Promise.all([api.projects(), api.repositories()])
    const found = projectList.find((item) => item.id === props.projectId)
    if (!found) {
      error.value = 'Project not found.'
      project.value = null
      repositories.value = []
      return
    }
    project.value = found
    repositories.value = repositoryList.filter(
      (repository) => repository.project_id === found.id,
    )
  } catch (caught) {
    error.value = errorMessage(caught instanceof Error ? caught : String(caught))
  } finally {
    loading.value = false
  }
}

function openItems(repository: RepositoryView, kind: 'issues' | 'pull-requests'): void {
  navigate(repositoryItemsPath(repository.id, kind))
}

async function setup(repository: RepositoryView): Promise<void> {
  busyId.value = repository.id
  error.value = ''
  try {
    const updated = await api.setupRepository(repository.id)
    const index = repositories.value.findIndex((item) => item.id === updated.id)
    if (index >= 0) {
      repositories.value[index] = updated
    }
  } catch (caught) {
    error.value = errorMessage(caught instanceof Error ? caught : String(caught))
  } finally {
    busyId.value = ''
  }
}

async function refreshCounts(repository: RepositoryView): Promise<void> {
  busyId.value = repository.id
  error.value = ''
  try {
    const updated = await api.refreshRepository(repository.id)
    const index = repositories.value.findIndex((item) => item.id === updated.id)
    if (index >= 0) {
      repositories.value[index] = updated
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

onMounted(load)
</script>

<template>
  <div>
    <div class="d-flex flex-wrap align-items-center justify-content-between gap-2 mb-4">
      <div class="d-flex align-items-center gap-3">
        <BackButton fallback="/" />
        <div>
          <h1 class="h2 mb-1">
            <MdIcon name="projects" :size="24" class="me-1" />
            {{ project?.name ?? 'Project' }}
          </h1>
          <div v-if="project" class="small text-muted">
            {{ project.repository_count }} repositories
          </div>
        </div>
      </div>
      <button class="btn btn-outline-secondary" @click="navigate('/projects')">
        <MdIcon name="draft" :size="16" class="me-1" />Manage project
      </button>
    </div>

    <div v-if="error" class="alert alert-danger">{{ error }}</div>
    <div v-if="loading" class="text-center py-5 text-muted">Loading...</div>

    <template v-else-if="project">
      <div v-if="repositories.length === 0" class="card repo-card">
        <div class="card-body text-center py-5 text-muted">
          No repositories in this project yet. Assign repositories on the
          <button class="btn btn-link p-0 align-baseline" @click="navigate('/projects')">
            Projects page
          </button>.
        </div>
      </div>

      <div v-else class="row row-cols-1 row-cols-md-2 row-cols-xl-3 g-3">
        <div v-for="repository in repositories" :key="repository.id" class="col">
          <div class="card repo-card h-100">
            <div class="card-body">
              <div class="d-flex justify-content-between align-items-start gap-2 mb-2">
                <div>
                  <h2 class="h6 mb-0">{{ repository.name }}</h2>
                  <span class="repo-path text-muted">{{ repository.path }}</span>
                </div>
                <div class="d-flex flex-wrap gap-1 justify-content-end">
                  <span class="badge text-bg-dark">{{ repository.provider_name }}</span>
                  <span v-if="!repository.setup" class="badge text-bg-secondary">Not set up</span>
                </div>
              </div>
              <p v-if="repository.description" class="small text-muted mb-2">
                {{ repository.description }}
              </p>
              <div class="d-flex flex-wrap gap-1 mb-2">
                <span v-if="repository.source_label" class="badge text-bg-light">
                  {{ repository.source_label }}
                </span>
                <span class="badge text-bg-info">{{ project.name }}</span>
              </div>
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
              <div v-if="repository.setup && repository.counts.error" class="small text-danger mt-2">
                {{ repository.counts.error }}
              </div>
              <div v-if="repository.setup" class="small text-muted mt-2">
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
                v-if="!repository.setup"
                class="btn btn-sm btn-outline-success"
                :disabled="busyId === repository.id"
                @click="setup(repository)"
              >
                <MdIcon name="play" :size="14" class="me-1" />Set up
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
              <button
                v-if="repository.setup"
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
    </template>
  </div>
</template>
