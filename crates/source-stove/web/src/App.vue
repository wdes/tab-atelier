<!-- SPDX-License-Identifier: MPL-2.0 -->
<script setup lang="ts">
import { computed, onMounted, ref } from 'vue'
import { api, errorMessage } from './api'
import AppFooter from './components/AppFooter.vue'
import MdIcon from './components/MdIcon.vue'
import { loadIcons } from './icons'
import { setTimeZone } from './datetime'
import { currentPath, navigate, parseProjectPath, parsePullRequestPath, parseRepositoryItemsPath } from './router'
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

const username = ref<string | null>(null)
const checked = ref(false)
const authError = ref('')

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
const pullRequestRoute = computed(() => parsePullRequestPath(currentPath.value))
const projectRoute = computed(() => parseProjectPath(currentPath.value))

onMounted(async () => {
  void loadIcons()
  try {
    const me = await api.me()
    username.value = me.username
    await applyUserSettings()
  } catch {
    username.value = null
  } finally {
    checked.value = true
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
  setTimeZone('UTC')
  navigate('/')
}
</script>

<template>
  <div class="app-shell d-flex flex-column min-vh-100">
    <div v-if="!checked" class="container py-5 text-center text-muted flex-grow-1">Loading...</div>

    <template v-else-if="!username">
      <div class="flex-grow-1">
        <LoginView @signed-in="signedIn" />
      </div>
    </template>

    <template v-else>
      <nav class="navbar navbar-expand-lg navbar-stove">
        <div class="container">
          <a class="navbar-brand d-flex align-items-center gap-2" href="/" @click.prevent="navigate('/')">
            <span class="brand-mark"><MdIcon name="workflows" :size="16" /></span>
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
              <li v-for="link in links" :key="link.path" class="nav-item">
                <a
                  class="nav-link"
                  :class="{
                    active:
                      link.path === '/projects'
                        ? currentPath === '/projects' || projectRoute !== null
                        : currentPath === link.path,
                  }"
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

      <main class="container py-4 flex-grow-1">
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
      </main>
    </template>

    <AppFooter />
  </div>
</template>
