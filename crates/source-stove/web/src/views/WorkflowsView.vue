<!-- SPDX-License-Identifier: MPL-2.0 -->
<script setup lang="ts">
import { computed, onMounted, onUnmounted, reactive, ref, watch } from 'vue'
import { api, errorMessage } from '../api'
import { formatDateTime } from '../datetime'
import DiffBlock from '../components/asyncDiffBlock'
import FormError from '../components/FormError.vue'
import MdIcon from '../components/MdIcon.vue'
import { navigate, workflowSelection } from '../router'
import type { JsonValue, RepositoryView, WorkflowDescriptor, WorkflowRun } from '../types'

const actions = ref<WorkflowDescriptor[]>([])
const repositories = ref<RepositoryView[]>([])
const runs = ref<WorkflowRun[]>([])
const selectedActionId = ref('')
const selectedRepos = ref<string[]>([])
const inputs = reactive<Record<string, string>>({})
const loading = ref(true)
const error = ref('')
const formError = ref('')
const fieldErrors = reactive<Record<string, string>>({})
const notice = ref('')
const starting = ref(false)
let pollTimer: number | undefined

const selectedAction = computed(
  () => actions.value.find((action) => action.id === selectedActionId.value) ?? null,
)

function statusClass(status: string): string {
  switch (status) {
    case 'success':
      return 'text-bg-success'
    case 'failed':
      return 'text-bg-danger'
    case 'partial':
      return 'text-bg-warning'
    case 'skipped':
      return 'text-bg-secondary'
    case 'waiting':
      return 'text-bg-warning'
    case 'refused':
      return 'text-bg-dark'
    default:
      return 'text-bg-info'
  }
}

function stopPolling(): void {
  if (pollTimer !== undefined) {
    window.clearInterval(pollTimer)
    pollTimer = undefined
  }
}

function startPolling(): void {
  stopPolling()
  if (!runs.value.some((run) => run.status === 'running')) {
    return
  }
  pollTimer = window.setInterval(async () => {
    try {
      runs.value = await api.workflowRuns()
      if (!runs.value.some((run) => run.status === 'running')) {
        stopPolling()
      }
    } catch (caught) {
      error.value = errorMessage(caught instanceof Error ? caught : String(caught))
      stopPolling()
    }
  }, 1000)
}

async function load(): Promise<void> {
  loading.value = true
  error.value = ''
  try {
    const [actionList, repositoryList, runList] = await Promise.all([
      api.workflows(),
      api.repositories(),
      api.workflowRuns(),
    ])
    actions.value = actionList
    repositories.value = repositoryList
    runs.value = runList
    if (!selectedActionId.value && actionList.length > 0) {
      selectedActionId.value = actionList[0].id
    }
    selectedRepos.value = selectedRepos.value.filter((id) =>
      repositoryList.some((repository) => repository.id === id),
    )
    startPolling()
  } catch (caught) {
    error.value = errorMessage(caught instanceof Error ? caught : String(caught))
  } finally {
    loading.value = false
  }
}

watch(selectedAction, (action) => {
  formError.value = ''
  for (const key of Object.keys(fieldErrors)) {
    delete fieldErrors[key]
  }
  if (!action) {
    return
  }
  const names = new Set(action.inputs.map((input) => input.name))
  for (const key of Object.keys(inputs)) {
    if (!names.has(key)) {
      delete inputs[key]
    }
  }
  for (const input of action.inputs) {
    if (!(input.name in inputs)) {
      inputs[input.name] = ''
    }
  }
})

function clearFieldError(name: string): void {
  delete fieldErrors[name]
  formError.value = ''
}

function toggleRepo(id: string, checked: boolean): void {
  if (checked) {
    if (!selectedRepos.value.includes(id)) {
      selectedRepos.value = [...selectedRepos.value, id]
    }
  } else {
    selectedRepos.value = selectedRepos.value.filter((item) => item !== id)
  }
}

function selectAllRepos(): void {
  selectedRepos.value = repositories.value.map((repository) => repository.id)
}

function clearRepos(): void {
  selectedRepos.value = []
}

function isRepoSelected(id: string): boolean {
  return selectedRepos.value.includes(id)
}

async function runWorkflow(): Promise<void> {
  formError.value = ''
  for (const key of Object.keys(fieldErrors)) {
    delete fieldErrors[key]
  }
  if (!selectedAction.value || selectedRepos.value.length === 0) {
    return
  }
  const payload: Record<string, string> = {}
  const missing: string[] = []
  for (const input of selectedAction.value.inputs) {
    const value = inputs[input.name] ?? ''
    payload[input.name] = value
    if (input.required && value.trim().length === 0) {
      fieldErrors[input.name] = `${input.label} is required`
      missing.push(input.label)
    }
  }
  if (missing.length > 0) {
    formError.value = `input \`${missing[0]}\` is required`
    return
  }
  starting.value = true
  error.value = ''
  notice.value = ''
  try {
    const run = await api.runWorkflow(
      selectedAction.value.id,
      selectedRepos.value,
      payload,
    )
    runs.value = [run, ...runs.value]
    notice.value = `Started ${run.workflow_name} on ${run.total} repository target(s).`
    startPolling()
  } catch (caught) {
    formError.value = errorMessage(caught instanceof Error ? caught : String(caught))
  } finally {
    starting.value = false
  }
}

function outputEntries(value: JsonValue): Array<[string, JsonValue]> {
  if (!value || typeof value !== 'object' || Array.isArray(value)) {
    return []
  }
  return Object.entries(value as { [key: string]: JsonValue })
}

function isDiffOutput(key: string, value: JsonValue): boolean {
  return key === 'diff' && typeof value === 'string'
}

function isWideOutput(key: string, value: JsonValue): boolean {
  if (typeof value !== 'string') {
    return false
  }
  return key === 'diff' || value.includes('\n') || value.length > 120
}

function inlineOutput(value: JsonValue): string {
  if (value === null) {
    return 'null'
  }
  if (typeof value === 'string') {
    return value
  }
  return JSON.stringify(value) ?? ''
}

function wideOutput(value: JsonValue): string {
  if (typeof value === 'string') {
    return value
  }
  return JSON.stringify(value, null, 2) ?? ''
}

onMounted(async () => {
  await load()
  if (workflowSelection.value.length > 0) {
    const requested = workflowSelection.value
    workflowSelection.value = []
    selectedRepos.value = requested.filter((id) =>
      repositories.value.some((repository) => repository.id === id),
    )
  }
})

onUnmounted(stopPolling)
</script>

<template>
  <div>
    <div class="d-flex flex-wrap align-items-center justify-content-between gap-2 mb-4">
      <div>
        <h1 class="h2 mb-1"><MdIcon name="workflows" :size="24" class="me-1" />Workflows</h1>
        <p class="text-muted mb-0">
          Run system-defined PHP actions on one repository or a list of repositories.
        </p>
      </div>
    </div>

    <div v-if="error" class="alert alert-danger">{{ error }}</div>
    <div v-if="notice" class="alert alert-success">{{ notice }}</div>

    <div v-if="loading" class="text-center py-5 text-muted">Loading...</div>

    <template v-else>
      <div class="card repo-card mb-4">
        <div class="card-header bg-transparent fw-semibold">1. Choose an action</div>
        <div class="card-body">
          <div class="row row-cols-1 row-cols-md-2 g-3">
            <div v-for="action in actions" :key="action.id" class="col">
              <button
                type="button"
                class="action-choice card h-100 w-100 text-start"
                :class="{ selected: action.id === selectedActionId }"
                @click="selectedActionId = action.id"
              >
                <div class="card-body">
                  <div class="d-flex justify-content-between align-items-start gap-2 mb-1">
                    <span class="fw-semibold">{{ action.name }}</span>
                    <span class="badge text-bg-dark">
                      <MdIcon
                        :name="
                          action.kind === 'workflow'
                            ? 'branch'
                            : action.kind === 'approval'
                              ? 'approvals'
                              : action.kind === 'ai'
                                ? 'ai'
                                : 'script'
                        "
                        :size="12"
                        class="me-1"
                      />
                      {{ action.language }}
                    </span>
                  </div>
                  <p class="small text-muted mb-2">{{ action.description }}</p>
                  <div class="d-flex flex-wrap gap-1">
                    <span
                      v-for="provider in action.providers"
                      :key="provider"
                      class="badge text-bg-light"
                    >
                      {{ provider }}
                    </span>
                    <span v-if="action.script_name" class="badge text-bg-light">
                      {{ action.script_name }}
                    </span>
                    <span v-if="action.kind === 'workflow'" class="badge text-bg-info">
                      {{ action.steps.length }} step(s)
                    </span>
                    <span v-if="action.kind === 'approval'" class="badge text-bg-warning">
                      pauses for approval
                    </span>
                    <span v-if="action.kind === 'ai'" class="badge text-bg-info">
                      AI connector
                    </span>
                    <span
                      v-for="output in action.outputs"
                      :key="output.name"
                      class="badge text-bg-secondary"
                      :title="output.description"
                    >
                      out: {{ output.name }}
                    </span>
                  </div>
                  <div v-if="action.steps.length > 0" class="small text-muted mt-2">
                    Calls:
                    <span v-for="(step, index) in action.steps" :key="step.id">
                      {{ index > 0 ? ', ' : '' }}{{ step.workflow_id }} ({{ step.id }})
                    </span>
                  </div>
                </div>
              </button>
            </div>
          </div>

          <div v-if="selectedAction && selectedAction.inputs.length > 0" class="mt-4">
            <h3 class="h6">Action inputs</h3>
            <div v-for="input in selectedAction.inputs" :key="input.name" class="mb-3">
              <label :for="`workflow-input-${input.name}`" class="form-label">
                {{ input.label }}
                <span v-if="input.required" class="text-danger">*</span>
              </label>
              <textarea
                v-if="input.kind === 'textarea'"
                :id="`workflow-input-${input.name}`"
                v-model="inputs[input.name]"
                class="form-control font-monospace"
                :class="{ 'is-invalid': fieldErrors[input.name] }"
                rows="7"
                :placeholder="input.placeholder"
                @input="clearFieldError(input.name)"
              ></textarea>
              <input
                v-else
                :id="`workflow-input-${input.name}`"
                v-model="inputs[input.name]"
                class="form-control font-monospace"
                :class="{ 'is-invalid': fieldErrors[input.name] }"
                :placeholder="input.placeholder"
                @input="clearFieldError(input.name)"
              />
              <div v-if="fieldErrors[input.name]" class="invalid-feedback">
                {{ fieldErrors[input.name] }}
              </div>
              <div class="form-text">{{ input.help }}</div>
            </div>
          </div>
        </div>
      </div>

      <div class="card repo-card mb-4">
        <div class="card-header bg-transparent d-flex justify-content-between align-items-center">
          <span class="fw-semibold">2. Choose repositories</span>
          <div class="d-flex gap-2">
            <button class="btn btn-sm btn-outline-secondary" @click="selectAllRepos">
              Select all
            </button>
            <button class="btn btn-sm btn-outline-secondary" @click="clearRepos">Clear</button>
          </div>
        </div>
        <div class="card-body">
          <div v-if="repositories.length === 0" class="text-muted">
            No active repositories. Enroll a source and sync it first.
            <button class="btn btn-sm btn-link p-0" @click="navigate('/sources')">
              Go to sources
            </button>
          </div>
          <div v-else class="row row-cols-1 row-cols-md-2 row-cols-xl-3 g-2">
            <div v-for="repository in repositories" :key="repository.id" class="col">
              <div class="form-check border rounded p-2 ps-5">
                <input
                  :id="`workflow-repo-${repository.id}`"
                  class="form-check-input"
                  type="checkbox"
                  :checked="isRepoSelected(repository.id)"
                  @change="
                    toggleRepo(
                      repository.id,
                      ($event.target as HTMLInputElement).checked,
                    )
                  "
                />
                <label class="form-check-label small" :for="`workflow-repo-${repository.id}`">
                  <span class="repo-path">{{ repository.path }}</span>
                  <span class="badge text-bg-dark ms-1">{{ repository.provider_name }}</span>
                  <span v-if="repository.setup" class="badge text-bg-success ms-1">Set up</span>
                </label>
              </div>
            </div>
          </div>
          <div class="mt-3">
            <FormError :message="formError" />
            <button
              class="btn btn-primary"
              :disabled="starting || !selectedAction || selectedRepos.length === 0"
              @click="runWorkflow"
            >
              <MdIcon name="play" :size="14" class="me-1" />
              {{
                starting
                  ? 'Starting...'
                  : `Run on ${selectedRepos.length} selected repository target(s)`
              }}
            </button>
          </div>
        </div>
      </div>

      <div class="card repo-card">
        <div class="card-header bg-transparent d-flex justify-content-between align-items-center">
          <span class="fw-semibold">Runs</span>
          <button class="btn btn-sm btn-outline-secondary" @click="load">
            <MdIcon name="refresh" :size="14" class="me-1" />Refresh
          </button>
        </div>
        <div class="card-body">
          <div v-if="runs.length === 0" class="text-muted">No workflow runs yet.</div>
          <div v-for="run in runs" :key="run.id" class="mb-3 border rounded p-3">
            <div class="d-flex flex-wrap align-items-center justify-content-between gap-2 mb-2">
              <div>
                <span class="fw-semibold">{{ run.workflow_name }}</span>
                <span class="badge ms-2" :class="statusClass(run.status)">{{ run.status }}</span>
                <span class="small text-muted ms-2">
                  {{ run.results.length }} / {{ run.total }} repository target(s)
                </span>
              </div>
              <span class="small text-muted">
                Started {{ formatDateTime(run.created_at) }}
                <template v-if="run.finished_at">
                  | finished {{ formatDateTime(run.finished_at) }}
                </template>
              </span>
            </div>
            <template v-for="(progress, repoId) in run.progress" :key="`${run.id}-progress-${repoId}`">
              <div
                v-if="run.status === 'running' || run.status === 'waiting'"
                class="alert alert-info py-2 small mb-2"
              >
                <div class="d-flex align-items-center gap-2">
                  <span class="spinner-border spinner-border-sm" aria-hidden="true"></span>
                  <span class="flex-grow-1">{{ progress.message }}</span>
                  <span class="badge text-bg-info">{{ progress.percent }}%</span>
                </div>
                <div class="progress mt-2" style="height: 0.35rem" role="progressbar">
                  <div
                    class="progress-bar progress-bar-striped progress-bar-animated"
                    :style="{ width: `${progress.percent}%` }"
                  ></div>
                </div>
                <textarea
                  v-if="(progress.lines?.length ?? 0) > 0"
                  class="internal-review-log mt-2"
                  readonly
                  rows="8"
                  spellcheck="false"
                  aria-label="Catbus agent activity log"
                  :value="progress.lines.map((line) => `${line.kind.toUpperCase()} ${line.message}`).join('\n')"
                ></textarea>
              </div>
            </template>
            <div v-if="run.results.length === 0" class="small text-muted">Waiting for results...</div>
            <div
              v-for="result in run.results"
              :key="`${run.id}-${result.repository_id}`"
              class="border-top pt-2 mt-2"
            >
              <div class="d-flex flex-wrap align-items-center gap-2">
                <span class="badge" :class="statusClass(result.status)">{{ result.status }}</span>
                <span class="repo-path">{{ result.repository_path }}</span>
                <span v-if="result.provider" class="badge text-bg-light">
                  {{ result.provider }}
                </span>
                <span class="small">{{ result.summary }}</span>
              </div>
              <div
                v-if="result.approval"
                class="alert small py-2 mt-2 mb-0 d-flex flex-wrap align-items-center gap-2"
                :class="result.status === 'waiting' ? 'alert-warning' : 'alert-secondary'"
              >
                <span>
                  <strong>{{ result.approval.title }}</strong>
                  <template v-if="result.approval.decision === 'approve'">
                    - approved by {{ result.approval.decided_by }}
                  </template>
                  <template v-else-if="result.approval.decision === 'refuse'">
                    - refused by {{ result.approval.decided_by }}
                  </template>
                  <template v-else> - waiting for user approval</template>
                </span>
                <button
                  v-if="result.status === 'waiting'"
                  class="btn btn-sm btn-primary ms-auto"
                  @click="navigate('/approvals')"
                >
                  Review diff
                </button>
              </div>
              <div v-if="result.runtime || result.exit_code !== null" class="small text-muted mt-1">
                <span v-if="result.runtime">runtime: {{ result.runtime }}</span>
                <span v-if="result.exit_code !== null" class="ms-2">
                  exit: {{ result.exit_code }}
                </span>
              </div>
              <div v-if="outputEntries(result.outputs).length > 0" class="mt-2">
                <div class="small fw-semibold">Outputs</div>
                <div
                  v-for="[key, value] in outputEntries(result.outputs)"
                  :key="key"
                  class="mt-1"
                >
                  <span class="badge text-bg-light">{{ key }}</span>
                  <DiffBlock v-if="isDiffOutput(key, value)" :diff="wideOutput(value)" />
                  <pre
                    v-else-if="isWideOutput(key, value)"
                    class="small bg-dark text-light rounded p-2 mt-1 mb-0 workflow-output"
                  >{{ wideOutput(value) }}</pre>
                  <code v-else class="small ms-1">{{ inlineOutput(value) }}</code>
                </div>
              </div>
              <details v-if="result.steps.length > 0" class="mt-2" open>
                <summary class="small fw-semibold">
                  Steps ({{ result.steps.length }})
                </summary>
                <div
                  v-for="step in result.steps"
                  :key="step.step_id"
                  class="border rounded p-2 mt-1"
                >
                  <div class="d-flex flex-wrap align-items-center gap-2">
                    <span class="badge" :class="statusClass(step.status)">{{ step.status }}</span>
                    <span class="fw-semibold small">{{ step.step_id }}</span>
                    <span class="small text-muted">-> {{ step.workflow_id }}</span>
                    <span class="small">{{ step.summary }}</span>
                  </div>
                  <div v-if="outputEntries(step.outputs).length > 0" class="mt-2">
                    <div class="small fw-semibold">Step outputs</div>
                    <div
                      v-for="[key, value] in outputEntries(step.outputs)"
                      :key="key"
                      class="mt-1"
                    >
                      <span class="badge text-bg-light">{{ key }}</span>
                      <DiffBlock v-if="isDiffOutput(key, value)" :diff="wideOutput(value)" />
                      <pre
                        v-else-if="isWideOutput(key, value)"
                        class="small bg-dark text-light rounded p-2 mt-1 mb-0 workflow-output"
                      >{{ wideOutput(value) }}</pre>
                      <code v-else class="small ms-1">{{ inlineOutput(value) }}</code>
                    </div>
                  </div>
                  <details v-if="step.stdout || step.stderr" class="mt-2">
                    <summary class="small">Step output</summary>
                    <pre
                      v-if="step.stdout"
                      class="small bg-dark text-light rounded p-2 mt-2 mb-2 workflow-output"
                    >{{ step.stdout }}</pre>
                    <pre
                      v-if="step.stderr"
                      class="small bg-danger-subtle text-danger-emphasis rounded p-2 mb-0 workflow-output"
                    >{{ step.stderr }}</pre>
                  </details>
                </div>
              </details>
              <details
                v-if="result.stdout || result.stderr"
                class="mt-2"
              >
                <summary class="small">Output</summary>
                <pre
                  v-if="result.stdout"
                  class="small bg-dark text-light rounded p-2 mt-2 mb-2 workflow-output"
                >{{ result.stdout }}</pre>
                <pre
                  v-if="result.stderr"
                  class="small bg-danger-subtle text-danger-emphasis rounded p-2 mb-0 workflow-output"
                >{{ result.stderr }}</pre>
              </details>
            </div>
          </div>
        </div>
      </div>
    </template>
  </div>
</template>
