<!-- SPDX-License-Identifier: MPL-2.0 -->
<script setup lang="ts">
import { onMounted, reactive, ref } from 'vue'
import { api, errorMessage } from '../api'
import { formatDateTime } from '../datetime'
import AutocompleteSelect from '../components/AutocompleteSelect.vue'
import FormError from '../components/FormError.vue'
import MdIcon from '../components/MdIcon.vue'
import type { ImapAccountView } from '../types'

const securityOptions = [
  { value: 'tls', label: 'TLS' },
  { value: 'starttls', label: 'STARTTLS' },
  { value: 'plain', label: 'Plain (local only)' },
]
const accounts = ref<ImapAccountView[]>([])
const loading = ref(true)
const error = ref('')
const formError = ref('')
const notice = ref('')
const busyId = ref('')
const selections = reactive<Record<string, string[]>>({})
const form = reactive({
  label: '',
  host: '',
  port: 993,
  security: 'tls',
  username: '',
  password: '',
})

function syncSelections(): void {
  for (const account of accounts.value) {
    selections[account.id] = account.folders
      .filter((folder) => folder.selected)
      .map((folder) => folder.path)
  }
}

function replaceAccount(updated: ImapAccountView): void {
  const index = accounts.value.findIndex((account) => account.id === updated.id)
  if (index >= 0) {
    accounts.value[index] = updated
  }
  selections[updated.id] = updated.folders
    .filter((folder) => folder.selected)
    .map((folder) => folder.path)
}

async function load(): Promise<void> {
  loading.value = true
  error.value = ''
  try {
    accounts.value = await api.imapAccounts()
    syncSelections()
  } catch (caught) {
    error.value = errorMessage(caught instanceof Error ? caught : String(caught))
  } finally {
    loading.value = false
  }
}

function isChecked(accountId: string, path: string): boolean {
  return (selections[accountId] ?? []).includes(path)
}

function toggle(accountId: string, path: string, checked: boolean): void {
  const current = new Set(selections[accountId] ?? [])
  if (checked) {
    current.add(path)
  } else {
    current.delete(path)
  }
  selections[accountId] = [...current]
}

async function createAccount(): Promise<void> {
  formError.value = ''
  notice.value = ''
  try {
    const created = await api.createImap({
      label: form.label.trim(),
      host: form.host.trim(),
      port: Number(form.port),
      security: form.security,
      username: form.username.trim(),
      password: form.password,
    })
    const label = form.label
    form.label = ''
    form.host = ''
    form.username = ''
    form.password = ''
    await load()
    if (created.last_error) {
      formError.value = `Account saved, but listing folders failed: ${created.last_error}`
    } else {
      notice.value = `IMAP account "${label}" connected. Tick the folders to watch and save.`
    }
  } catch (caught) {
    formError.value = errorMessage(caught instanceof Error ? caught : String(caught))
  }
}

async function pollAccount(account: ImapAccountView): Promise<void> {
  busyId.value = account.id
  error.value = ''
  notice.value = ''
  try {
    const updated = await api.pollImap(account.id)
    replaceAccount(updated)
    if (updated.last_error) {
      error.value = `Poll failed: ${updated.last_error}`
    } else {
      notice.value = `Polled "${updated.label}".`
    }
  } catch (caught) {
    error.value = errorMessage(caught instanceof Error ? caught : String(caught))
  } finally {
    busyId.value = ''
  }
}

async function refreshFolders(account: ImapAccountView): Promise<void> {
  busyId.value = account.id
  error.value = ''
  notice.value = ''
  let failure = ''
  try {
    const updated = await api.refreshImapFolders(account.id)
    replaceAccount(updated)
    notice.value = `Loaded ${updated.folders.length} folders for "${updated.label}".`
  } catch (caught) {
    failure = errorMessage(caught instanceof Error ? caught : String(caught))
    await load()
  } finally {
    busyId.value = ''
  }
  if (failure) {
    error.value = failure
  }
}

async function saveFolders(account: ImapAccountView): Promise<void> {
  busyId.value = account.id
  error.value = ''
  notice.value = ''
  try {
    const updated = await api.saveImapFolders(account.id, selections[account.id] ?? [])
    replaceAccount(updated)
    const count = updated.folders.filter((folder) => folder.selected).length
    notice.value = `Watching ${count} folder(s) on "${updated.label}".`
  } catch (caught) {
    error.value = errorMessage(caught instanceof Error ? caught : String(caught))
  } finally {
    busyId.value = ''
  }
}

async function removeAccount(account: ImapAccountView): Promise<void> {
  if (!window.confirm(`Remove IMAP account "${account.label}"?`)) {
    return
  }
  busyId.value = account.id
  error.value = ''
  notice.value = ''
  try {
    await api.deleteImap(account.id)
    delete selections[account.id]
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
    <div class="mb-4">
      <h1 class="h2 mb-1"><MdIcon name="email" :size="24" class="me-1" />Email (IMAP)</h1>
      <p class="text-muted mb-0">
        Watch selected mail folders for new repository activity and refresh matching repository
        counts.
      </p>
    </div>

    <div class="alert alert-info small">
      Source Stove fetches only message headers (never bodies) from ticked folders. Each new mail
      is matched against providers' repository headers (for example GitHub List-ID, GitLab
      X-GitLab-Project-Path and Gitea X-Gitea-Repository-Path); recognised events refresh issue
      and open PR counts for the matching repositories.
    </div>

    <div v-if="error" class="alert alert-danger">{{ error }}</div>
    <div v-if="notice" class="alert alert-success">{{ notice }}</div>

    <div class="card repo-card mb-4">
      <div class="card-header bg-transparent fw-semibold">Add an IMAP account</div>
      <div class="card-body">
        <form class="row g-3" @submit.prevent="createAccount">
          <FormError :message="formError" class="col-12" />
          <div class="col-md-4">
            <label for="imap-label" class="form-label">Label</label>
            <input id="imap-label" v-model="form.label" class="form-control" required />
          </div>
          <div class="col-md-4">
            <label for="imap-host" class="form-label">Host</label>
            <input
              id="imap-host"
              v-model="form.host"
              class="form-control"
              placeholder="imap.example.com"
              required
            />
          </div>
          <div class="col-md-2">
            <label for="imap-port" class="form-label">Port</label>
            <input id="imap-port" v-model.number="form.port" type="number" class="form-control" required />
          </div>
          <div class="col-md-2">
            <label for="imap-security" class="form-label">Security</label>
            <AutocompleteSelect
              id="imap-security"
              v-model="form.security"
              :options="securityOptions"
              placeholder="TLS"
              aria-label="IMAP security"
            />
          </div>
          <div class="col-md-6">
            <label for="imap-username" class="form-label">Username</label>
            <input
              id="imap-username"
              v-model="form.username"
              class="form-control"
              autocomplete="username"
              required
            />
          </div>
          <div class="col-md-6">
            <label for="imap-password" class="form-label">Password / app password</label>
            <input
              id="imap-password"
              v-model="form.password"
              type="password"
              class="form-control"
              autocomplete="new-password"
              required
            />
          </div>
          <div class="col-12">
            <button class="btn btn-primary" type="submit"><MdIcon name="plus" :size="16" class="me-1" />Connect account</button>
          </div>
        </form>
      </div>
    </div>

    <div v-if="loading" class="text-center py-5 text-muted">Loading...</div>

    <div v-else-if="accounts.length === 0" class="card repo-card">
      <div class="card-body text-center py-5 text-muted">
        No IMAP accounts yet. Add one above to list its folders.
      </div>
    </div>

    <div v-else class="row row-cols-1 row-cols-lg-2 g-3">
      <div v-for="account in accounts" :key="account.id" class="col">
        <div class="card repo-card h-100">
          <div class="card-body">
            <div class="d-flex justify-content-between align-items-start gap-2 mb-2">
              <div>
                <h2 class="h6 mb-0">{{ account.label }}</h2>
                <span class="small text-muted">
                  {{ account.username }} @ {{ account.host }}:{{ account.port }} ({{ account.security }})
                </span>
              </div>
              <span class="badge text-bg-dark">IMAP</span>
            </div>
            <div class="small text-muted mb-2">
              Last poll: {{ formatDateTime(account.last_polled_at) }}
            </div>
            <div v-if="account.last_error" class="alert alert-warning py-2 small">
              {{ account.last_error }}
            </div>
            <div class="fw-semibold small mb-1">Folders to watch</div>
            <div v-if="account.folders.length === 0" class="small text-muted mb-2">
              No folders loaded yet. Use "Reload folders".
            </div>
            <div v-else class="folder-list mb-2">
              <div
                v-for="(folder, folderIndex) in account.folders"
                :key="folder.path"
                class="form-check"
              >
                <input
                  :id="`folder-${account.id}-${folderIndex}`"
                  class="form-check-input"
                  type="checkbox"
                  :checked="isChecked(account.id, folder.path)"
                  @change="toggle(account.id, folder.path, ($event.target as HTMLInputElement).checked)"
                />
                <label
                  class="form-check-label small"
                  :for="`folder-${account.id}-${folderIndex}`"
                >
                  {{ folder.path }}
                </label>
              </div>
            </div>
          </div>
          <div class="card-footer bg-transparent d-flex flex-wrap gap-2">
            <button
              class="btn btn-sm btn-outline-primary"
              :disabled="busyId === account.id"
              @click="pollAccount(account)"
            >
              <MdIcon name="play" :size="14" class="me-1" />{{ busyId === account.id ? 'Polling...' : 'Poll now' }}
            </button>
            <button
              class="btn btn-sm btn-outline-secondary"
              :disabled="busyId === account.id"
              @click="refreshFolders(account)"
            >
              <MdIcon name="refresh" :size="14" class="me-1" />Reload folders
            </button>
            <button
              class="btn btn-sm btn-primary"
              :disabled="busyId === account.id"
              @click="saveFolders(account)"
            >
              <MdIcon name="approved" :size="14" class="me-1" />Save folders
            </button>
            <button
              class="btn btn-sm btn-outline-danger"
              :disabled="busyId === account.id"
              @click="removeAccount(account)"
            >
              <MdIcon name="close" :size="14" class="me-1" />Remove
            </button>
          </div>
        </div>
      </div>
    </div>
  </div>
</template>
