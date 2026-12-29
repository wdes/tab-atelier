<!-- SPDX-License-Identifier: MPL-2.0 -->
<script setup lang="ts">
import { computed, onMounted, reactive, ref } from 'vue'
import { api, errorMessage } from '../api'
import { formatDateTime } from '../datetime'
import AutocompleteSelect from '../components/AutocompleteSelect.vue'
import FormError from '../components/FormError.vue'
import MdIcon from '../components/MdIcon.vue'
import type { ProviderDescriptor, SourceView } from '../types'

const providers = ref<ProviderDescriptor[]>([])
const sources = ref<SourceView[]>([])
const loading = ref(true)
const error = ref('')
const formError = ref('')
const notice = ref('')
const busyId = ref('')
const scopesBusyId = ref('')
const tokenBusyId = ref('')
const tokenEditId = ref('')
const tokenDraft = ref('')
const form = reactive({
  provider: '',
  label: '',
  base_url: '',
  username: '',
  token: '',
})

const selectedProvider = computed(
  () => providers.value.find((provider) => provider.id === form.provider) ?? null,
)

const providerOptions = computed(() =>
  providers.value.map((provider) => ({ value: provider.id, label: provider.name })),
)

async function load(): Promise<void> {
  loading.value = true
  error.value = ''
  try {
    const [providerList, sourceList] = await Promise.all([api.providers(), api.sources()])
    providers.value = providerList
    sources.value = sourceList
    if (!form.provider && providerList.length > 0) {
      applyProviderDefaults(providerList[0].id)
    }
  } catch (caught) {
    error.value = errorMessage(caught instanceof Error ? caught : String(caught))
  } finally {
    loading.value = false
  }
}

function applyProviderDefaults(providerId?: string): void {
  if (providerId) {
    form.provider = providerId
  }
  const provider = providers.value.find((item) => item.id === form.provider)
  if (!provider) {
    return
  }
  const isDefaultOrEmpty =
    form.base_url.trim() === '' ||
    providers.value.some((item) => item.default_base_url === form.base_url.trim())
  if (isDefaultOrEmpty) {
    form.base_url = provider.default_base_url
  }
}

async function createSource(): Promise<void> {
  formError.value = ''
  notice.value = ''
  if (!selectedProvider.value) {
    formError.value = 'Choose a provider'
    return
  }
  try {
    const created = await api.createSource({
      provider: form.provider,
      label: form.label.trim(),
      base_url: form.base_url.trim(),
      username: form.username.trim(),
      token: form.token,
    })
    form.label = ''
    form.username = ''
    form.token = ''
    await load()
    if (created.last_error) {
      formError.value = `Source saved, but the initial sync failed: ${created.last_error}`
    } else {
      notice.value = `Source "${created.label}" enrolled with ${created.repository_count} repositories.`
    }
  } catch (caught) {
    formError.value = errorMessage(caught instanceof Error ? caught : String(caught))
  }
}

async function sync(source: SourceView): Promise<void> {
  busyId.value = source.id
  error.value = ''
  notice.value = ''
  let failure = ''
  let message = ''
  try {
    const updated = await api.syncSource(source.id)
    message = `Synced "${updated.label}" (${updated.repository_count} repositories).`
  } catch (caught) {
    failure = errorMessage(caught instanceof Error ? caught : String(caught))
  } finally {
    busyId.value = ''
    await load()
  }
  if (failure) {
    error.value = failure
  } else {
    notice.value = message
  }
}

async function refreshScopes(source: SourceView): Promise<void> {
  scopesBusyId.value = source.id
  error.value = ''
  notice.value = ''
  try {
    const updated = await api.refreshSourceScopes(source.id)
    const index = sources.value.findIndex((item) => item.id === source.id)
    if (index >= 0) {
      sources.value[index] = updated
    }
    notice.value = `Refreshed token scopes for "${updated.label}".`
  } catch (caught) {
    error.value = errorMessage(caught instanceof Error ? caught : String(caught))
    try {
      sources.value = await api.sources()
    } catch {
      // Keep the current list when the reload also fails.
    }
  } finally {
    scopesBusyId.value = ''
  }
}

function startTokenEdit(source: SourceView): void {
  error.value = ''
  notice.value = ''
  tokenDraft.value = ''
  tokenEditId.value = source.id
}

function cancelTokenEdit(): void {
  tokenEditId.value = ''
  tokenDraft.value = ''
}

async function replaceToken(source: SourceView): Promise<void> {
  if (!tokenDraft.value.trim()) {
    error.value = 'New token is required.'
    return
  }
  tokenBusyId.value = source.id
  error.value = ''
  notice.value = ''
  try {
    const updated = await api.changeSourceToken(source.id, tokenDraft.value.trim())
    tokenEditId.value = ''
    tokenDraft.value = ''
    const index = sources.value.findIndex((item) => item.id === source.id)
    if (index >= 0) {
      sources.value[index] = updated
    }
    if (updated.last_error) {
      error.value = `Token saved for "${updated.label}", but refresh/sync failed: ${updated.last_error}`
    } else if (updated.token_scopes.error) {
      error.value = `Token saved for "${updated.label}" and repositories synced, but scopes failed: ${updated.token_scopes.error}`
    } else {
      notice.value = `Token updated for "${updated.label}" (${updated.repository_count} repositories synced).`
    }
  } catch (caught) {
    error.value = errorMessage(caught instanceof Error ? caught : String(caught))
    try {
      sources.value = await api.sources()
    } catch {
      // Keep the current list when the reload also fails.
    }
  } finally {
    tokenBusyId.value = ''
  }
}

async function removeSource(source: SourceView): Promise<void> {
  if (!window.confirm(`Remove source "${source.label}" and its discovered repositories?`)) {
    return
  }
  busyId.value = source.id
  error.value = ''
  notice.value = ''
  try {
    await api.deleteSource(source.id)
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
      <h1 class="h2 mb-1"><MdIcon name="sources" :size="24" class="me-1" />Sources</h1>
      <p class="text-muted mb-0">
        Enroll API keys per provider host and account. Each source is one host/user pair.
      </p>
    </div>

    <div v-if="error" class="alert alert-danger">{{ error }}</div>
    <div v-if="notice" class="alert alert-success">{{ notice }}</div>

    <div class="card repo-card mb-4">
      <div class="card-header bg-transparent fw-semibold">Add a source</div>
      <div class="card-body">
        <form class="row g-3" autocomplete="off" @submit.prevent="createSource">
          <FormError :message="formError" class="col-12" />
          <div class="col-md-4">
            <label for="source-provider" class="form-label">Provider</label>
            <AutocompleteSelect
              id="source-provider"
              v-model="form.provider"
              :options="providerOptions"
              placeholder="Choose a provider"
              aria-label="Provider"
              autocomplete="off"
              @update:modelValue="applyProviderDefaults"
            />
          </div>
          <div class="col-md-4">
            <label for="source-label" class="form-label">Label</label>
            <input
              id="source-label"
              v-model="form.label"
              class="form-control"
              autocomplete="off"
              placeholder="Work GitHub"
              required
            />
          </div>
          <div class="col-md-4">
            <label for="source-username" class="form-label">Account username</label>
            <input
              id="source-username"
              v-model="form.username"
              class="form-control"
              autocomplete="off"
              placeholder="Optional display label or login"
            />
          </div>
          <div class="col-md-6">
            <label for="source-url" class="form-label">Host / base URL</label>
            <input
              id="source-url"
              v-model="form.base_url"
              class="form-control"
              autocomplete="off"
              :placeholder="selectedProvider?.default_base_url ?? 'https://host'"
              required
            />
          </div>
          <div class="col-md-6">
            <label for="source-token" class="form-label">
              {{ selectedProvider?.token_label ?? 'API key' }}
            </label>
            <input
              id="source-token"
              v-model="form.token"
              type="password"
              class="form-control"
              autocomplete="off"
              required
            />
          </div>
          <div class="col-12">
            <button class="btn btn-primary" type="submit"><MdIcon name="plus" :size="16" class="me-1" />Enroll source</button>
          </div>
        </form>
      </div>
    </div>

    <div v-if="loading" class="text-center py-5 text-muted">Loading...</div>

    <div v-else-if="sources.length === 0" class="card repo-card">
      <div class="card-body text-center py-5 text-muted">
        No sources enrolled yet. Add one above to discover repositories.
      </div>
    </div>

    <div v-else class="row row-cols-1 row-cols-lg-2 g-3">
      <div v-for="source in sources" :key="source.id" class="col">
        <div class="card repo-card h-100">
          <div class="card-body">
            <div class="d-flex justify-content-between align-items-start gap-2 mb-2">
              <div>
                <h2 class="h6 mb-0">{{ source.label }}</h2>
                <span class="small text-muted">{{ source.base_url }}</span>
              </div>
              <span class="badge text-bg-dark">{{ source.provider_name }}</span>
            </div>
            <div class="small text-muted mb-2">
              Account: {{ source.username || 'not specified' }} | Repositories: {{ source.repository_count }}
            </div>
            <div class="small text-muted mb-2">
              Last sync: {{ formatDateTime(source.last_sync_at) }} | API key enrolled:
              {{ source.token_set ? 'yes' : 'no' }}
            </div>
            <div v-if="source.quota_remaining !== null" class="small text-muted mb-2">
              Quota left: {{ source.quota_remaining }} (at
              {{ formatDateTime(source.quota_remaining_at) }})
            </div>
            <div class="d-flex flex-wrap align-items-center gap-1 mb-2">
              <span class="small text-muted me-1">Token scopes:</span>
              <template v-if="source.token_scopes.checked_at">
                <span v-if="source.token_scopes.kind" class="badge text-bg-secondary">
                  {{ source.token_scopes.kind }}
                </span>
                <span
                  v-for="scope in source.token_scopes.scopes"
                  :key="scope"
                  class="badge text-bg-info"
                >
                  {{ scope }}
                </span>
                <span
                  v-if="source.token_scopes.scopes.length === 0 && !source.token_scopes.error"
                  class="badge text-bg-warning"
                >
                  no scopes reported
                </span>
              </template>
              <span v-else class="badge text-bg-secondary">not checked</span>
            </div>
            <div
              v-if="source.token_scopes.checked_at"
              class="small text-muted mb-2"
            >
              Scopes checked: {{ formatDateTime(source.token_scopes.checked_at) }}
            </div>
            <div
              v-if="source.token_scopes.error"
              class="alert alert-warning py-2 mb-2 small"
            >
              {{ source.token_scopes.error }}
            </div>
            <div v-if="source.last_error" class="alert alert-warning py-2 mb-0 small">
              {{ source.last_error }}
            </div>
            <div v-if="tokenEditId === source.id" class="border-top pt-3 mt-3">
              <label :for="`source-token-${source.id}`" class="form-label small mb-1">New token</label>
              <input
                :id="`source-token-${source.id}`"
                v-model="tokenDraft"
                type="password"
                class="form-control form-control-sm mb-2"
                autocomplete="off"
                :disabled="tokenBusyId === source.id"
              />
              <div class="d-flex gap-2">
                <button
                  class="btn btn-sm btn-primary"
                  :disabled="tokenBusyId === source.id || !tokenDraft.trim()"
                  @click="replaceToken(source)"
                >
                  {{ tokenBusyId === source.id ? 'Saving...' : 'Save token' }}
                </button>
                <button
                  class="btn btn-sm btn-outline-secondary"
                  :disabled="tokenBusyId === source.id"
                  @click="cancelTokenEdit"
                >
                  Cancel
                </button>
              </div>
              <div class="form-text">Saving refreshes token scopes first, then syncs repositories.</div>
            </div>
          </div>
          <div class="card-footer bg-transparent d-flex flex-wrap gap-2">
            <button
              class="btn btn-sm btn-outline-secondary"
              :disabled="busyId === source.id || tokenBusyId === source.id"
              @click="sync(source)"
            >
              <MdIcon name="refresh" :size="14" class="me-1" />{{
                busyId === source.id ? 'Syncing...' : 'Sync now'
              }}
            </button>
            <button
              class="btn btn-sm btn-outline-secondary"
              :disabled="scopesBusyId === source.id || tokenBusyId === source.id"
              @click="refreshScopes(source)"
            >
              <MdIcon name="refresh" :size="14" class="me-1" />{{
                scopesBusyId === source.id ? 'Refreshing...' : 'Refresh scopes'
              }}
            </button>
            <button
              class="btn btn-sm btn-outline-secondary"
              :disabled="busyId === source.id || scopesBusyId === source.id || tokenBusyId === source.id"
              @click="startTokenEdit(source)"
            >
              <MdIcon name="key" :size="14" class="me-1" />Change token
            </button>
            <button
              class="btn btn-sm btn-outline-danger"
              :disabled="busyId === source.id || scopesBusyId === source.id || tokenBusyId === source.id"
              @click="removeSource(source)"
            >
              <MdIcon name="close" :size="14" class="me-1" />Remove
            </button>
          </div>
        </div>
      </div>
    </div>
  </div>
</template>
