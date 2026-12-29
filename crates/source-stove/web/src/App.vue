<!-- SPDX-License-Identifier: MPL-2.0 -->
<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { api, errorMessage } from './api'
import AppFooter from './components/AppFooter.vue'
import MdIcon from './components/MdIcon.vue'
import { loadIcons } from './icons'
import { setTimeZone } from './datetime'
import { currentPath, navigate, parseProjectPath, parsePullRequestPath, parseRepositoryActionsPath, parseRepositoryItemsPath, projectPath } from './router'
import { connectRealtime, disconnectRealtime } from './realtime'
import ActionsView from './views/ActionsView.vue'
import ApprovalView from './views/ApprovalsView.vue'
import AuditView from './views/AuditView.vue'
import DismissedView from './views/DismissedView.vue'
import EmailView from './views/EmailView.vue'
import HomeView from './views/HomeView.vue'
import LoginView from './views/LoginView.vue'
import ProjectDetailView from './views/ProjectDetailView.vue'
import ProjectsView from './views/ProjectsView.vue'
import PullRequestDetailView from './views/PullRequestDetailView.vue'
import RepositoriesView from './views/RepositoriesView.vue'
import RepositoryItemsView from './views/RepositoryItemsView.vue'
import SettingsView from './views/SettingsView.vue'
import SourcesView from './views/SourcesView.vue'
import WorkflowsView from './views/WorkflowsView.vue'
import type { ProjectView } from './types'

const username = ref<string | null>(null)
const checked = ref(false)
const authError = ref('')
const projects = ref<ProjectView[]>([])

const links = [
  { path: '/', label: 'Home', icon: 'home' },
  { path: '/repositories', label: 'Discover', icon: 'discover' },
  { path: '/projects', label: 'Projects', icon: 'projects' },
  { path: '/workflows', label: 'Workflows', icon: 'workflows' },
  { path: '/approvals', label: 'Approvals', icon: 'approvals' },
  { path: '/dismissed', label: 'Dismissed', icon: 'dismissed' },
  { path: '/sources', label: 'Sources', icon: 'sources' },
  { path: '/email', label: 'Email', icon: 'email' },
  { path: '/settings', label: 'Settings', icon: 'settings' },
  { path: '/audit', label: 'Audit', icon: 'audit' },
]

const itemRoute = computed(() => parseRepositoryItemsPath(currentPath.value))
const actionsRoute = computed(() => parseRepositoryActionsPath(currentPath.value))
const pullRequestRoute = computed(() => parsePullRequestPath(currentPath.value))
const projectRoute = computed(() => parseProjectPath(currentPath.value))

async function loadProjects(): Promise<void> {
  if (!username.value) {
    projects.value = []
    return
  }
  try {
    projects.value = await api.projects()
  } catch {
    projects.value = []
  }
}

function reloadProjects(): void {
  void loadProjects()
}

onMounted(async () => {
  void loadIcons()
  window.addEventListener('stove:projects-changed', reloadProjects)
  try {
    const me = await api.me()
    username.value = me.username
    await Promise.all([applyUserSettings(), loadProjects()])
  } catch {
    username.value = null
    projects.value = []
  } finally {
    checked.value = true
  }
})

onBeforeUnmount(() => {
  window.removeEventListener('stove:projects-changed', reloadProjects)
  disconnectRealtime()
})

watch(username, (name) => {
  if (name) {
    connectRealtime(name)
  } else {
    disconnectRealtime()
  }
})

watch(currentPath, () => {
  if (username.value) {
    void loadProjects()
  }
})

async function applyUserSettings(): Promise<void> {
  try {
    const settings = await api.settings()
    setTimeZone(settings.timezone)
  } catch {
    setTimeZone('UTC')
  }
}

function signedIn(name: string): void {
  username.value = name
  void applyUserSettings()
  void loadProjects()
  navigate('/')
}

async function signOut(): Promise<void> {
  authError.value = ''
  try {
    await api.logout()
  } catch (caught) {
    authError.value = errorMessage(caught instanceof Error ? caught : String(caught))
  }
  username.value = null
  disconnectRealtime()
  projects.value = []
  setTimeZone('UTC')
  navigate('/')
}
</script>

<template>
  <div class="app-shell d-flex flex-column min-vh-100">
    <div v-if="!checked" class="container stove-container py-5 text-center text-muted flex-grow-1">Loading...</div>

    <template v-else-if="!username">
      <div class="flex-grow-1">
        <LoginView @signed-in="signedIn" />
      </div>
    </template>

    <template v-else>
      <nav class="navbar navbar-expand-lg navbar-stove">
        <div class="container stove-container">
          <a class="navbar-brand d-flex align-items-center gap-2" href="/" @click.prevent="navigate('/')">
            <img
              src="/icons/source-stove-icon.svg"
              alt=""
              class="brand-mark"
              width="32"
              height="32"
            />
            Source Stove
          </a>
          <button
            class="navbar-toggler"
            type="button"
            data-bs-toggle="collapse"
            data-bs-target="#stove-nav"
            aria-controls="stove-nav"
            aria-expanded="false"
            aria-label="Toggle navigation"
          >
            <span class="navbar-toggler-icon"></span>
          </button>
          <div id="stove-nav" class="collapse navbar-collapse">
            <ul class="navbar-nav me-auto mb-2 mb-lg-0">
              <li
                v-for="link in links"
                :key="link.path"
                class="nav-item"
                :class="{ dropdown: link.path === '/projects' }"
              >
                <template v-if="link.path === '/projects'">
                  <a
                    class="nav-link dropdown-toggle"
                    :class="{ active: currentPath === '/projects' || projectRoute !== null }"
                    href="/projects"
                    role="button"
                    data-bs-toggle="dropdown"
                    aria-expanded="false"
                    @click.prevent
                  >
                    <MdIcon :name="link.icon" :size="16" class="me-1" />{{ link.label }}
                  </a>
                  <ul class="dropdown-menu">
                    <li>
                      <a
                        class="dropdown-item"
                        :class="{ active: currentPath === '/projects' }"
                        href="/projects"
                        @click.prevent="navigate('/projects')"
                      >All projects</a>
                    </li>
                    <li v-if="projects.length > 0"><hr class="dropdown-divider" /></li>
                    <li v-for="project in projects" :key="project.id">
                      <a
                        class="dropdown-item"
                        :class="{ active: projectRoute === project.id }"
                        :href="projectPath(project.id)"
                        @click.prevent="navigate(projectPath(project.id))"
                      >{{ project.name }}</a>
                    </li>
                    <li v-if="projects.length === 0">
                      <span class="dropdown-item-text small text-muted">No projects yet</span>
                    </li>
                  </ul>
                </template>
                <a
                  v-else
                  class="nav-link"
                  :class="{ active: currentPath === link.path }"
                  :href="link.path"
                  @click.prevent="navigate(link.path)"
                >
                  <MdIcon :name="link.icon" :size="16" class="me-1" />{{ link.label }}
                </a>
              </li>
            </ul>
            <div class="d-flex align-items-center gap-2">
              <span class="navbar-text small">{{ username }}</span>
              <button class="btn btn-sm btn-outline-light" @click="signOut">Sign out</button>
            </div>
          </div>
        </div>
      </nav>

      <main class="container stove-container py-4 flex-grow-1">
        <div v-if="authError" class="alert alert-warning">{{ authError }}</div>
        <HomeView v-if="currentPath === '/'" />
        <RepositoriesView v-else-if="currentPath === '/repositories'" />
        <ProjectsView v-else-if="currentPath === '/projects'" />
        <ProjectDetailView
          v-else-if="projectRoute"
          :key="projectRoute"
          :project-id="projectRoute"
        />
        <WorkflowsView v-else-if="currentPath === '/workflows'" />
        <ApprovalView v-else-if="currentPath === '/approvals'" />
        <DismissedView v-else-if="currentPath === '/dismissed'" />
        <SourcesView v-else-if="currentPath === '/sources'" />
        <EmailView v-else-if="currentPath === '/email'" />
        <SettingsView v-else-if="currentPath === '/settings'" />
        <AuditView v-else-if="currentPath === '/audit'" />
        <PullRequestDetailView
          v-else-if="pullRequestRoute"
          :key="`${pullRequestRoute.id}:${pullRequestRoute.number}`"
          :repository-id="pullRequestRoute.id"
          :number="pullRequestRoute.number"
        />
        <RepositoryItemsView
          v-else-if="itemRoute"
          :key="`${itemRoute.kind}:${itemRoute.id}`"
          :repository-id="itemRoute.id"
          :kind="itemRoute.kind"
        />
        <ActionsView
          v-else-if="actionsRoute"
          :key="actionsRoute"
          :repository-id="actionsRoute"
        />
      </main>
    </template>

    <AppFooter />
  </div>
</template>
