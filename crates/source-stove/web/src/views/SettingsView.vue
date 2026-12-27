<!-- SPDX-License-Identifier: MPL-2.0 -->
<script setup lang="ts">
import { onMounted, ref } from 'vue'
import { api, errorMessage } from '../api'
import AutocompleteSelect from '../components/AutocompleteSelect.vue'
import FormError from '../components/FormError.vue'
import MdIcon from '../components/MdIcon.vue'
import { formatDateTime, getTimeZone, setTimeZone } from '../datetime'
import type { AiConnectorView, CloneRootTestResponse, PromptBudget, ReviewPrompt } from '../types'

const timezone = ref(getTimeZone())
const loading = ref(true)
const saving = ref(false)
const timezoneError = ref('')
const timezoneNotice = ref('')

const connectorName = ref('Catbus')
const connectorKind = ref('catbus')
const connectorBinary = ref('catbus-agent')
const connectorRelayUrl = ref('')
const connectorRelayToken = ref('')
const connectorSystemPrompt = ref('')
const connectorAllowedTools = ref<string[]>([])
const aiToolOptions = ref<string[]>([])
const connectorTimeout = ref(180)
const connectorConfigured = ref(false)
const connectorTokenSet = ref(false)
const connectorUpdatedAt = ref<number | null>(null)
const aiSaving = ref(false)
const aiRemoving = ref(false)
const aiError = ref('')
const aiNotice = ref('')
const reviewPrompts = ref<ReviewPrompt[]>([])
const promptsSaving = ref(false)
const promptsError = ref('')
const promptsNotice = ref('')
const cloneRoot = ref('')
const cloneRootSaving = ref(false)
const cloneRootTesting = ref(false)
const cloneRootError = ref('')
const cloneRootNotice = ref('')
const cloneRootTest = ref<CloneRootTestResponse | null>(null)

const zones = [
  'UTC',
  'Africa/Cairo',
  'Africa/Johannesburg',
  'America/Chicago',
  'America/Los_Angeles',
  'America/New_York',
  'America/Sao_Paulo',
  'Asia/Dubai',
  'Asia/Hong_Kong',
  'Asia/Kolkata',
  'Asia/Shanghai',
  'Asia/Singapore',
  'Asia/Tokyo',
  'Australia/Sydney',
  'Europe/Berlin',
  'Europe/London',
  'Europe/Madrid',
  'Europe/Paris',
  'Europe/Rome',
  'Pacific/Auckland',
]

const timezoneOptions = zones.map((zone) => ({ value: zone, label: zone }))
const connectorKindOptions = [{ value: 'catbus', label: 'Catbus agent' }]

function applyConnector(connector: AiConnectorView | null | undefined): void {
  connectorRelayToken.value = ''
  if (!connector) {
    connectorConfigured.value = false
    connectorTokenSet.value = false
    connectorUpdatedAt.value = null
    connectorName.value = 'Catbus'
    connectorKind.value = 'catbus'
    connectorBinary.value = 'catbus-agent'
    connectorRelayUrl.value = ''
    connectorSystemPrompt.value = ''
    connectorAllowedTools.value = []
    connectorTimeout.value = 180
    return
  }
  connectorConfigured.value = true
  connectorTokenSet.value = connector.relay_token_set
  connectorUpdatedAt.value = connector.updated_at
  connectorName.value = connector.name
  connectorKind.value = connector.kind
  connectorBinary.value = connector.binary
  connectorRelayUrl.value = connector.relay_url
  connectorSystemPrompt.value = connector.system_prompt
  connectorAllowedTools.value = [...connector.allowed_tools]
  connectorTimeout.value = connector.timeout_secs
}

async function load(): Promise<void> {
  loading.value = true
  timezoneError.value = ''
  aiError.value = ''
  try {
    const settings = await api.settings()
    timezone.value = settings.timezone
    setTimeZone(settings.timezone)
    aiToolOptions.value = settings.ai_tool_options
    reviewPrompts.value = settings.review_prompts.map((prompt) => ({ ...prompt }))
    const workerSettings = await api.cloneRootSettings()
    cloneRoot.value = workerSettings.clone_root
    applyConnector(settings.ai_connector)
  } catch (caught) {
    timezoneError.value = errorMessage(caught instanceof Error ? caught : String(caught))
  } finally {
    loading.value = false
  }
}

async function saveTimezone(): Promise<void> {
  saving.value = true
  timezoneError.value = ''
  timezoneNotice.value = ''
  try {
    const settings = await api.updateSettings(timezone.value.trim())
    timezone.value = settings.timezone
    setTimeZone(settings.timezone)
    timezoneNotice.value = `Saved timezone ${settings.timezone}. All interface dates now use it.`
  } catch (caught) {
    timezoneError.value = errorMessage(caught instanceof Error ? caught : String(caught))
  } finally {
    saving.value = false
  }
}

async function saveConnector(): Promise<void> {
  aiSaving.value = true
  aiError.value = ''
  aiNotice.value = ''
  try {
    const settings = await api.saveAiConnector({
      name: connectorName.value.trim(),
      kind: connectorKind.value,
      binary: connectorBinary.value.trim(),
      relay_url: connectorRelayUrl.value.trim(),
      relay_token: connectorRelayToken.value,
      system_prompt: connectorSystemPrompt.value,
      allowed_tools: [...connectorAllowedTools.value],
      timeout_secs: Number(connectorTimeout.value),
    })
    applyConnector(settings.ai_connector)
    aiNotice.value = 'Saved the AI connector. Catbus review actions can now run.'
  } catch (caught) {
    aiError.value = errorMessage(caught instanceof Error ? caught : String(caught))
  } finally {
    aiSaving.value = false
  }
}

async function removeConnector(): Promise<void> {
  if (!window.confirm('Remove the AI connector? Catbus review actions will be skipped until one is configured.')) {
    return
  }
  aiRemoving.value = true
  aiError.value = ''
  aiNotice.value = ''
  try {
    const settings = await api.deleteAiConnector()
    applyConnector(settings.ai_connector)
    aiNotice.value = 'Removed the AI connector.'
  } catch (caught) {
    aiError.value = errorMessage(caught instanceof Error ? caught : String(caught))
  } finally {
    aiRemoving.value = false
  }
}

function addReviewPrompt(): void {
  reviewPrompts.value.push({
    id: '',
    name: '',
    description: '',
    prompt: '',
    budgets: [
      { currency: 'EUR', max_micros: 5_000_000 },
      { currency: 'USD', max_micros: 5_000_000 },
    ],
    allowed_tools: [...connectorAllowedTools.value],
  })
}

function addPromptBudget(prompt: ReviewPrompt): void {
  const currencies = new Set(prompt.budgets.map((budget) => budget.currency.toUpperCase()))
  const currency = !currencies.has('EUR') ? 'EUR' : !currencies.has('USD') ? 'USD' : ''
  prompt.budgets.push({ currency, max_micros: 5_000_000 })
}

function removePromptBudget(prompt: ReviewPrompt, index: number): void {
  prompt.budgets.splice(index, 1)
}

function promptBudgetAmount(budget: PromptBudget): number {
  return budget.max_micros / 1_000_000
}

function setPromptBudgetCurrency(budget: PromptBudget, event: Event): void {
  budget.currency = (event.target as HTMLInputElement).value.toUpperCase()
}

function setPromptBudgetAmount(budget: PromptBudget, event: Event): void {
  const value = Number((event.target as HTMLInputElement).value)
  budget.max_micros = Number.isFinite(value) && value > 0 ? Math.round(value * 1_000_000) : 0
}

function removeReviewPrompt(index: number): void {
  reviewPrompts.value.splice(index, 1)
}

async function saveReviewPrompts(): Promise<void> {
  promptsSaving.value = true
  promptsError.value = ''
  promptsNotice.value = ''
  try {
    const response = await api.saveReviewPrompts(reviewPrompts.value)
    reviewPrompts.value = response.prompts.map((prompt) => ({ ...prompt }))
    promptsNotice.value = 'Saved internal review prompts.'
  } catch (caught) {
    promptsError.value = errorMessage(caught instanceof Error ? caught : String(caught))
  } finally {
    promptsSaving.value = false
  }
}

async function saveCloneRoot(): Promise<void> {
  cloneRootSaving.value = true
  cloneRootError.value = ''
  cloneRootNotice.value = ''
  cloneRootTest.value = null
  try {
    const workerSettings = await api.setCloneRoot(cloneRoot.value)
    cloneRoot.value = workerSettings.clone_root
    cloneRootNotice.value = 'Saved the worker repository clone folder.'
  } catch (caught) {
    cloneRootError.value = errorMessage(caught instanceof Error ? caught : String(caught))
  } finally {
    cloneRootSaving.value = false
  }
}

async function testCloneRoot(): Promise<void> {
  cloneRootTesting.value = true
  cloneRootError.value = ''
  cloneRootNotice.value = ''
  cloneRootTest.value = null
  try {
    cloneRootTest.value = await api.testCloneRoot(cloneRoot.value)
  } catch (caught) {
    cloneRootError.value = errorMessage(caught instanceof Error ? caught : String(caught))
  } finally {
    cloneRootTesting.value = false
  }
}

onMounted(load)
</script>

<template>
  <div class="page-narrow">
    <div class="mb-4">
      <h1 class="h2 mb-1"><MdIcon name="settings" :size="24" class="me-1" />Settings</h1>
      <p class="text-muted mb-0">
        Choose the timezone used to render dates and configure the AI connector used by workflow review actions.
      </p>
    </div>

    <div v-if="loading" class="text-muted">Loading...</div>
    <template v-else>
      <div class="card repo-card mb-4">
        <div class="card-body">
          <h2 class="h5 mb-3">Timezone</h2>
          <FormError :message="timezoneError" />
          <div v-if="timezoneNotice" class="alert alert-success small py-2 mb-2" role="status">
            {{ timezoneNotice }}
          </div>
          <form @submit.prevent="saveTimezone">
            <label for="settings-timezone" class="form-label">Timezone</label>
            <AutocompleteSelect
              id="settings-timezone"
              v-model="timezone"
              :options="timezoneOptions"
              placeholder="UTC"
              aria-label="Timezone"
              allow-custom-value
            />
            <div class="form-text">
              Use an IANA timezone name, for example <code>Europe/Paris</code> or
              <code>America/New_York</code>. The browser timezone is never used when
              rendering dates.
            </div>
            <div class="small text-muted mt-3">
              Preview: {{ formatDateTime(new Date().toISOString()) }} ({{ getTimeZone() }})
            </div>
            <button class="btn btn-primary mt-3" type="submit" :disabled="saving">
              <MdIcon name="approved" :size="16" class="me-1" />
              {{ saving ? 'Saving...' : 'Save timezone' }}
            </button>
          </form>
        </div>
      </div>

      <div class="card repo-card">
        <div class="card-body">
          <div class="d-flex flex-wrap align-items-center gap-2 mb-1">
            <h2 class="h5 mb-0 d-flex align-items-center gap-2">
              <MdIcon name="ai" :size="20" />AI connector
            </h2>
            <span v-if="connectorConfigured" class="badge text-bg-success">Configured</span>
            <span v-else class="badge text-bg-secondary">Not configured</span>
            <span v-if="connectorConfigured && connectorTokenSet" class="badge text-bg-light">
              Token saved
            </span>
            <span v-if="connectorUpdatedAt" class="small text-muted ms-auto">
              Updated {{ formatDateTime(connectorUpdatedAt) }}
            </span>
          </div>
          <p class="text-muted small mb-3">
            The Catbus agent runs AI workflow actions, including <code>catbus-review</code>.
            When no connector is configured, AI actions are skipped with a notice.
          </p>

          <FormError :message="aiError" />
          <div v-if="aiNotice" class="alert alert-success small py-2 mb-2" role="status">
            {{ aiNotice }}
          </div>

          <form @submit.prevent="saveConnector">
            <div class="row g-3">
              <div class="col-md-6">
                <label for="ai-name" class="form-label">Connector name</label>
                <input id="ai-name" v-model="connectorName" class="form-control" placeholder="Catbus" />
              </div>
              <div class="col-md-6">
                <label for="ai-kind" class="form-label">Connector type</label>
                <AutocompleteSelect
                  id="ai-kind"
                  v-model="connectorKind"
                  :options="connectorKindOptions"
                  placeholder="Catbus agent"
                  aria-label="Connector type"
                />
              </div>
              <div class="col-md-6">
                <label for="ai-binary" class="form-label">Catbus agent binary</label>
                <input
                  id="ai-binary"
                  v-model="connectorBinary"
                  class="form-control font-monospace"
                  placeholder="catbus-agent"
                  required
                />
                <div class="form-text">Command name on PATH or an absolute path.</div>
              </div>
              <div class="col-md-6">
                <label for="ai-timeout" class="form-label">Timeout (seconds)</label>
                <input
                  id="ai-timeout"
                  v-model.number="connectorTimeout"
                  type="number"
                  class="form-control"
                  min="10"
                  max="600"
                  required
                />
              </div>
              <div class="col-12">
                <label for="ai-relay-url" class="form-label">Relay URL</label>
                <input
                  id="ai-relay-url"
                  v-model="connectorRelayUrl"
                  type="url"
                  class="form-control font-monospace"
                  placeholder="https://relay.example"
                  required
                />
                <div class="form-text">
                  Passed to catbus-agent as CATBUS_RELAY_URL. Credentials in the URL are rejected.
                </div>
              </div>
              <div class="col-12">
                <label for="ai-relay-token" class="form-label">Relay API token</label>
                <input
                  id="ai-relay-token"
                  v-model="connectorRelayToken"
                  type="password"
                  class="form-control font-monospace"
                  autocomplete="new-password"
                  :placeholder="connectorTokenSet ? 'Leave blank to keep the saved token' : 'Relay bearer token'"
                  :required="!connectorTokenSet"
                />
                <div class="form-text">
                  Passed to catbus-agent as CATBUS_RELAY_TOKEN. The saved token is never shown again.
                </div>
              </div>
              <div class="col-12">
                <label for="ai-system-prompt" class="form-label">System prompt</label>
                <textarea
                  id="ai-system-prompt"
                  v-model="connectorSystemPrompt"
                  class="form-control font-monospace"
                  rows="7"
                  placeholder="Optional system prompt section for the Catbus agent identity."
                ></textarea>
                <div class="form-text">
                  Replaces the Catbus agent's system prompt. Review instructions are configured on the
                  workflow action, not on the connector.
                </div>
              </div>
              <div class="col-12">
                <div class="form-label d-block">Allowed tools</div>
                <div class="d-flex flex-wrap gap-3">
                  <div v-for="tool in aiToolOptions" :key="tool" class="form-check">
                    <input
                      :id="`ai-tool-${tool}`"
                      v-model="connectorAllowedTools"
                      class="form-check-input"
                      type="checkbox"
                      :value="tool"
                    />
                    <label class="form-check-label font-monospace" :for="`ai-tool-${tool}`">
                      {{ tool }}
                    </label>
                  </div>
                </div>
                <div class="form-text">
                  Only checked tools are offered to the Catbus agent. Leave all unchecked to disable tools.
                  Checking <strong>Plouf</strong> also injects the Plouf code-graph skill instructions.
                </div>
              </div>
            </div>
            <div class="d-flex flex-wrap gap-2 mt-3">
              <button class="btn btn-primary" type="submit" :disabled="aiSaving || aiRemoving">
                <MdIcon name="approved" :size="16" class="me-1" />
                {{ aiSaving ? 'Saving...' : 'Save AI connector' }}
              </button>
              <button
                v-if="connectorConfigured"
                class="btn btn-outline-danger"
                type="button"
                :disabled="aiSaving || aiRemoving"
                @click="removeConnector"
              >
                {{ aiRemoving ? 'Removing...' : 'Remove connector' }}
              </button>
            </div>
          </form>
        </div>
      </div>
      <div class="card repo-card mb-4">
        <div class="card-body">
          <h2 class="h5 mb-1 d-flex align-items-center gap-2">
            <MdIcon name="projects" :size="20" />Worker repository clone folder
          </h2>
          <p class="text-muted small mb-3">
            Worker-level setting shared by all users and jobs, not a per-user preference. Workers
            keep local repository clones here and run Catbus with the analysed PR checkout as the
            repository root. Defaults to the service state directory under <code>repositories</code>.
          </p>
          <FormError :message="cloneRootError" />
          <div v-if="cloneRootNotice" class="alert alert-success small py-2 mb-2" role="status">
            {{ cloneRootNotice }}
          </div>
          <div class="d-flex flex-wrap gap-2 align-items-center">
            <input
              id="clone-root"
              v-model="cloneRoot"
              class="form-control font-monospace clone-root-input"
              placeholder="/path/to/repositories"
              aria-label="Repository clone folder"
            />
            <button
              type="button"
              class="btn btn-primary"
              :disabled="cloneRootSaving"
              @click="saveCloneRoot"
            >
              {{ cloneRootSaving ? 'Saving...' : 'Save folder' }}
            </button>
            <button
              type="button"
              class="btn btn-outline-dark"
              :disabled="cloneRootTesting"
              @click="testCloneRoot"
            >
              {{ cloneRootTesting ? 'Testing...' : 'Test worker access' }}
            </button>
          </div>
          <div v-if="cloneRootTest" class="alert small py-2 mt-2 mb-0" :class="cloneRootTest.ok ? 'alert-success' : 'alert-danger'">
            <strong>{{ cloneRootTest.ok ? 'Worker access OK' : 'Worker access failed' }}</strong>
            <span v-if="cloneRootTest.worker_id"> (worker {{ cloneRootTest.worker_id }})</span>:
            {{ cloneRootTest.message }}
          </div>
          <details class="small text-muted mt-2 mb-0">
            <summary>Custom path under systemd (override.conf)</summary>
            <p class="mb-1 mt-1">
              The default state-directory path is already writable. For another path, create it and
              give it to <code>source-stove</code>. Do not edit the packaged unit file; create a
              systemd override instead:
            </p>
            <pre class="mb-0 small">sudo systemctl edit source-stove-worker

# /etc/systemd/system/source-stove-worker.service.d/override.conf
[Service]
BindPaths=/path/to/clones
ReadWritePaths=/path/to/clones</pre>
            <p class="mb-0 mt-1">
              Apply it with <code>sudo systemctl daemon-reload</code> and
              <code>sudo systemctl restart source-stove-worker</code>, then use Test worker access.
            </p>
          </details>
        </div>
      </div>

      <div class="card repo-card mb-4">
        <div class="card-body">
          <div class="d-flex flex-wrap align-items-center gap-2 mb-1">
            <h2 class="h5 mb-0 d-flex align-items-center gap-2">
              <MdIcon name="label" :size="20" />Internal review prompts
            </h2>
            <span class="badge text-bg-secondary">{{ reviewPrompts.length }}</span>
          </div>
          <p class="text-muted small mb-3">
            These prompts are selectable when requesting an internal review on a pull request.
            The Mounch-style findings, COVERAGE manifest and verdict contract is appended automatically.
            Each prompt carries its own tool selection; prompt tools override the AI connector tools.
          </p>
          <FormError :message="promptsError" />
          <div v-if="promptsNotice" class="alert alert-success small py-2 mb-2" role="status">
            {{ promptsNotice }}
          </div>
          <div v-if="reviewPrompts.length === 0" class="text-muted small mb-2">
            No review prompts configured.
          </div>
          <div v-for="(prompt, index) in reviewPrompts" :key="`prompt-${index}`" class="border rounded p-2 mb-2">
            <div class="d-flex flex-wrap align-items-center gap-2 mb-2">
              <strong class="small">Prompt {{ index + 1 }}</strong>
              <button
                type="button"
                class="btn btn-link btn-sm text-danger p-0 ms-auto"
                @click="removeReviewPrompt(index)"
              >
                Remove
              </button>
            </div>
            <div class="row g-2">
              <div class="col-md-5">
                <label :for="`review-prompt-name-${index}`" class="form-label small mb-1">Name</label>
                <input
                  :id="`review-prompt-name-${index}`"
                  v-model="prompt.name"
                  class="form-control form-control-sm"
                  placeholder="Security review"
                  required
                />
              </div>
              <div class="col-md-7">
                <label :for="`review-prompt-description-${index}`" class="form-label small mb-1">
                  Description
                </label>
                <input
                  :id="`review-prompt-description-${index}`"
                  v-model="prompt.description"
                  class="form-control form-control-sm"
                  placeholder="Short description shown under the selector"
                />
              </div>
              <div class="col-12">
                <label :for="`review-prompt-text-${index}`" class="form-label small mb-1">
                  Prompt
                </label>
                <textarea
                  :id="`review-prompt-text-${index}`"
                  v-model="prompt.prompt"
                  class="form-control form-control-sm font-monospace"
                  rows="5"
                  placeholder="Instructions for the Catbus review agent"
                  required
                ></textarea>
              </div>
              <div class="col-12">
                <div class="d-flex flex-wrap align-items-center gap-2 mb-1">
                  <span class="small fw-semibold">Maximum budgets</span>
                  <button
                    type="button"
                    class="btn btn-link btn-sm p-0 ms-auto"
                    @click="addPromptBudget(prompt)"
                  >
                    Add currency
                  </button>
                </div>
                <p class="small text-muted mb-1">
                  One limit per currency. The prompt cannot spend past these limits.
                </p>
                <div
                  v-for="(budget, budgetIndex) in prompt.budgets"
                  :key="`prompt-${index}-budget-${budgetIndex}`"
                  class="d-flex flex-wrap align-items-center gap-2 mb-1"
                >
                  <input
                    class="form-control form-control-sm budget-currency-input"
                    list="budget-currencies"
                    maxlength="3"
                    placeholder="EUR"
                    aria-label="Budget currency"
                    :value="budget.currency"
                    @input="setPromptBudgetCurrency(budget, $event)"
                  />
                  <input
                    type="number"
                    class="form-control form-control-sm budget-amount-input"
                    min="0.01"
                    step="0.01"
                    aria-label="Maximum budget"
                    :value="promptBudgetAmount(budget)"
                    @input="setPromptBudgetAmount(budget, $event)"
                  />
                  <button
                    type="button"
                    class="btn btn-link btn-sm text-danger p-0"
                    @click="removePromptBudget(prompt, budgetIndex)"
                  >
                    Remove
                  </button>
                </div>
                <datalist id="budget-currencies">
                  <option value="EUR"></option>
                  <option value="USD"></option>
                </datalist>
              </div>
              <div class="col-12">
                <div class="form-label d-block small fw-semibold">Allowed tools for this prompt</div>
                <div class="d-flex flex-wrap gap-3">
                  <div
                    v-for="tool in aiToolOptions"
                    :key="`prompt-${index}-tool-${tool}`"
                    class="form-check"
                  >
                    <input
                      :id="`review-prompt-tool-${index}-${tool}`"
                      v-model="prompt.allowed_tools"
                      class="form-check-input"
                      type="checkbox"
                      :value="tool"
                    />
                    <label
                      class="form-check-label font-monospace"
                      :for="`review-prompt-tool-${index}-${tool}`"
                    >
                      {{ tool }}
                    </label>
                  </div>
                </div>
                <div class="form-text">
                  Prompt tools override the AI connector tools for internal reviews. New prompts
                  copy the connector's current tool selection.
                </div>
              </div>
            </div>
          </div>
          <div class="d-flex flex-wrap gap-2 mt-3">
            <button type="button" class="btn btn-outline-dark" @click="addReviewPrompt">
              Add prompt
            </button>
            <button
              type="button"
              class="btn btn-primary"
              :disabled="promptsSaving"
              @click="saveReviewPrompts"
            >
              <MdIcon name="approved" :size="16" class="me-1" />
              {{ promptsSaving ? 'Saving...' : 'Save review prompts' }}
            </button>
          </div>
        </div>
      </div>
    </template>
  </div>
</template>
