<!-- SPDX-License-Identifier: MPL-2.0 -->
<script setup lang="ts">
import { onMounted, ref } from 'vue'
import { api, errorMessage } from './api'
import { currentPath, navigate } from './router'
import DismissedView from './views/DismissedView.vue'
import EmailView from './views/EmailView.vue'
import HomeView from './views/HomeView.vue'
import LoginView from './views/LoginView.vue'
import ProjectsView from './views/ProjectsView.vue'
import RepositoriesView from './views/RepositoriesView.vue'
import SourcesView from './views/SourcesView.vue'
import WorkflowsView from './views/WorkflowsView.vue'

const username = ref<string | null>(null)
const checked = ref(false)
const authError = ref('')

const links = [
  { path: '/', label: 'Home' },
  { path: '/repositories', label: 'Discover' },
  { path: '/projects', label: 'Projects' },
  { path: '/workflows', label: 'Workflows' },
  { path: '/dismissed', label: 'Dismissed' },
  { path: '/sources', label: 'Sources' },
  { path: '/email', label: 'Email' },
]

onMounted(async () => {
  try {
    const me = await api.me()
    username.value = me.username
  } catch {
    username.value = null
  } finally {
    checked.value = true
  }
})

function signedIn(name: string): void {
  username.value = name
  navigate('/')
}

async function signOut(): Promise<void> {
  authError.value = ''
  try {
    await api.logout()
  } catch (caught) {
    authError.value = errorMessage(caught)
  }
  username.value = null
  navigate('/')
}
</script>

<template>
  <div v-if="!checked" class="container py-5 text-center text-muted">Loading...</div>

  <LoginView v-else-if="!username" @signed-in="signedIn" />

  <template v-else>
    <nav class="navbar navbar-expand-lg navbar-stove">
      <div class="container">
        <a class="navbar-brand d-flex align-items-center gap-2" href="/" @click.prevent="navigate('/')">
          <span class="brand-mark">S</span>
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
                :class="{ active: currentPath === link.path }"
                :href="link.path"
                @click.prevent="navigate(link.path)"
              >
                {{ link.label }}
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

    <main class="container py-4">
      <div v-if="authError" class="alert alert-warning">{{ authError }}</div>
      <HomeView v-if="currentPath === '/'" />
      <RepositoriesView v-else-if="currentPath === '/repositories'" />
      <ProjectsView v-else-if="currentPath === '/projects'" />
      <WorkflowsView v-else-if="currentPath === '/workflows'" />
      <DismissedView v-else-if="currentPath === '/dismissed'" />
      <SourcesView v-else-if="currentPath === '/sources'" />
      <EmailView v-else-if="currentPath === '/email'" />
    </main>
  </template>
</template>
