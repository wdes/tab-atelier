<!-- SPDX-License-Identifier: MPL-2.0 -->
<script setup lang="ts">
import { reactive, onMounted, ref } from 'vue'
import { api, errorMessage } from '../api'
import AutocompleteSelect from '../components/AutocompleteSelect.vue'
import FormError from '../components/FormError.vue'
import MdIcon from '../components/MdIcon.vue'
import { navigate, projectPath } from '../router'
import type { ProjectView, RepositoryView } from '../types'

const projects = ref<ProjectView[]>([])
const repositories = ref<RepositoryView[]>([])
const loading = ref(true)
const error = ref('')
const createError = ref('')
const projectError = ref<{ id: string; message: string } | null>(null)
const newName = ref('')
const busyId = ref('')
const editingId = ref<string | null>(null)
const renameDraft = ref('')
const assignDraft = reactive<Record<string, string>>({})

async function load(showLoading = true): Promise<void> {
  if (showLoading) {
    loading.value = true
  }
  error.value = ''
  try {
    const [projectList, repositoryList] = await Promise.all([
      api.projects(),
      api.repositories(),
    ])
    projects.value = projectList
    repositories.value = repositoryList
  } catch (caught) {
    error.value = errorMessage(caught instanceof Error ? caught : String(caught))
  } finally {
    if (showLoading) {
      loading.value = false
    }
  }
}

function notifyProjectsChanged(): void {
  window.dispatchEvent(new Event('stove:projects-changed'))
}

async function createProject(): Promise<void> {
  createError.value = ''
  if (!newName.value.trim()) {
    createError.value = 'Project name is required'
    return
  }
  try {
    await api.createProject(newName.value.trim())
    newName.value = ''
    await load(false)
    notifyProjectsChanged()
  } catch (caught) {
    createError.value = errorMessage(caught instanceof Error ? caught : String(caught))
  }
}

function startRename(project: ProjectView): void {
  projectError.value = null
  editingId.value = project.id
  renameDraft.value = project.name
}

async function saveRename(project: ProjectView): Promise<void> {
  projectError.value = null
  if (!renameDraft.value.trim()) {
    projectError.value = { id: project.id, message: 'Project name is required' }
    return
  }
  busyId.value = project.id
  try {
    await api.renameProject(project.id, renameDraft.value.trim())
    editingId.value = null
    await load(false)
    notifyProjectsChanged()
  } catch (caught) {
    projectError.value = { id: project.id, message: errorMessage(caught instanceof Error ? caught : String(caught)) }
  } finally {
    busyId.value = ''
  }
}

async function deleteProject(project: ProjectView): Promise<void> {
  projectError.value = null
  if (!window.confirm(`Delete project "${project.name}"? Repositories stay enrolled and unassigned.`)) {
    return
  }
  busyId.value = project.id
  try {
    await api.deleteProject(project.id)
    await load(false)
    notifyProjectsChanged()
  } catch (caught) {
    projectError.value = { id: project.id, message: errorMessage(caught instanceof Error ? caught : String(caught)) }
  } finally {
    busyId.value = ''
  }
}

async function assign(project: ProjectView): Promise<void> {
  projectError.value = null
  const repositoryId = assignDraft[project.id]
  if (!repositoryId) {
    projectError.value = { id: project.id, message: 'Choose a repository' }
    return
  }
  busyId.value = project.id
  try {
    if (repositoryId.startsWith(ORG_OPTION_PREFIX)) {
      const organization = repositoryId.slice(ORG_OPTION_PREFIX.length)
      const targets = repositories.value.filter(
        (repository) =>
          repository.project_id !== project.id &&
          !repository.archived &&
          !repository.dismissed &&
          organizationOf(repository) === organization,
      )
      if (targets.length === 0) {
        projectError.value = {
          id: project.id,
          message: `No assignable repositories found for $${organization}`,
        }
        return
      }
      for (const repository of targets) {
        await api.assignRepository(project.id, repository.id)
      }
    } else {
      await api.assignRepository(project.id, repositoryId)
    }
    assignDraft[project.id] = ''
    await load(false)
  } catch (caught) {
    projectError.value = { id: project.id, message: errorMessage(caught instanceof Error ? caught : String(caught)) }
    await load(false)
  } finally {
    busyId.value = ''
  }
}

async function unassign(project: ProjectView, repository: RepositoryView): Promise<void> {
  projectError.value = null
  busyId.value = repository.id
  try {
    await api.unassignRepository(project.id, repository.id)
    await load(false)
  } catch (caught) {
    projectError.value = { id: project.id, message: errorMessage(caught instanceof Error ? caught : String(caught)) }
  } finally {
    busyId.value = ''
  }
}

function assigned(project: ProjectView): RepositoryView[] {
  return repositories.value.filter((repository) => repository.project_id === project.id)
}

const ORG_OPTION_PREFIX = '__stove_org__:'

function organizationOf(repository: RepositoryView): string {
  const slash = repository.path.indexOf('/')
  return slash > 0 ? repository.path.slice(0, slash) : ''
}

function repositoryOptions(project: ProjectView): { value: string; label: string }[] {
  const unassigned = repositories.value.filter((repository) => repository.project_id !== project.id)
  const organizations = [
    ...new Set(
      unassigned
        .filter((repository) => !repository.archived && !repository.dismissed)
        .map(organizationOf)
        .filter((organization) => organization !== ''),
    ),
  ].sort((left, right) => left.localeCompare(right))
  return [
    ...organizations.map((organization) => ({
      value: `${ORG_OPTION_PREFIX}${organization}`,
      label: `$${organization} (all repositories)`,
    })),
    ...unassigned.map((repository) => ({
      value: repository.id,
      label: `${repository.path} (${repository.provider_name})`,
    })),
  ]
}

onMounted(load)
</script>

<template>
  <div>
    <div class="d-flex flex-wrap align-items-center justify-content-between gap-2 mb-4">
      <div>
        <h1 class="h2 mb-1"><MdIcon name="projects" :size="24" class="me-1" />Projects</h1>
        <p class="text-muted mb-0">Group repositories into projects for your home page.</p>
      </div>
    </div>

    <div v-if="error" class="alert alert-danger">{{ error }}</div>

    <div class="card repo-card mb-4">
      <div class="card-body">
        <FormError :message="createError" />
        <form class="row g-2 align-items-end" @submit.prevent="createProject">
          <div class="col-sm">
            <label for="project-name" class="form-label">New project name</label>
            <input
              id="project-name"
              v-model="newName"
              class="form-control"
              placeholder="Website"
              required
            />
          </div>
          <div class="col-auto">
            <button class="btn btn-primary" type="submit"><MdIcon name="plus" :size="16" class="me-1" />Create project</button>
          </div>
        </form>
      </div>
    </div>

    <div v-if="loading" class="text-center py-5 text-muted">Loading...</div>

    <div v-else-if="projects.length === 0" class="card repo-card">
      <div class="card-body text-center py-5 text-muted">
        No projects yet. Create one above, then assign repositories to it.
      </div>
    </div>

    <div v-else class="row row-cols-1 row-cols-lg-2 g-3">
      <div v-for="project in projects" :key="project.id" class="col">
        <div class="card repo-card h-100">
          <div class="card-header bg-transparent d-flex align-items-center justify-content-between gap-2">
            <template v-if="editingId === project.id">
              <input
                v-model="renameDraft"
                class="form-control form-control-sm"
                aria-label="Project name"
                @keyup.enter="saveRename(project)"
              />
              <div class="d-flex gap-1">
                <button class="btn btn-sm btn-primary" @click="saveRename(project)">Save</button>
                <button class="btn btn-sm btn-outline-secondary" @click="editingId = null">
                  Cancel
                </button>
              </div>
            </template>
            <template v-else>
              <div>
                <a
                  class="fw-semibold text-decoration-none project-link"
                  :href="projectPath(project.id)"
                  @click.prevent="navigate(projectPath(project.id))"
                >{{ project.name }}</a>
                <span class="badge text-bg-light ms-2">{{ project.repository_count }}</span>
              </div>
              <div class="d-flex gap-1">
                <button class="btn btn-sm btn-outline-secondary" @click="startRename(project)">
                  <MdIcon name="draft" :size="14" class="me-1" />Rename
                </button>
                <button
                  class="btn btn-sm btn-outline-danger"
                  :disabled="busyId === project.id"
                  @click="deleteProject(project)"
                >
                  <MdIcon name="close" :size="14" class="me-1" />Delete
                </button>
              </div>
            </template>
          </div>
          <div class="card-body">
            <FormError :message="projectError?.id === project.id ? projectError.message : ''" />
            <div v-if="assigned(project).length === 0" class="small text-muted mb-3">
              No repositories in this project.
            </div>
            <ul v-else class="list-group list-group-flush mb-3">
              <li
                v-for="repository in assigned(project)"
                :key="repository.id"
                class="list-group-item px-0 d-flex align-items-center justify-content-between gap-2"
              >
                <div>
                  <span class="repo-path">{{ repository.path }}</span>
                  <span class="badge text-bg-dark ms-1">{{ repository.provider_name }}</span>
                  <span v-if="!repository.setup" class="badge text-bg-secondary ms-1">
                    Not set up
                  </span>
                </div>
                <button
                  class="btn btn-sm btn-outline-danger"
                  :disabled="busyId === repository.id"
                  @click="unassign(project, repository)"
                >
                  <MdIcon name="close" :size="14" class="me-1" />Remove
                </button>
              </li>
            </ul>
            <form class="d-flex gap-2" @submit.prevent="assign(project)">
              <AutocompleteSelect
                v-model="assignDraft[project.id]"
                :options="repositoryOptions(project)"
                placeholder="Choose a repository..."
                aria-label="Repository to assign"
                input-class="form-control-sm"
              />
              <button class="btn btn-sm btn-primary" type="submit" :disabled="!assignDraft[project.id]">
                <MdIcon name="plus" :size="14" class="me-1" />Add
              </button>
            </form>
          </div>
        </div>
      </div>
    </div>
  </div>
</template>
