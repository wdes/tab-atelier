<!-- SPDX-License-Identifier: MPL-2.0 -->
<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref } from 'vue'
import { api, errorMessage } from '../api'
import BackButton from '../components/BackButton.vue'
import MdIcon from '../components/MdIcon.vue'
import { formatDateTime } from '../datetime'
import { onActionsUpdate, type ActionsUpdate } from '../realtime'
import { navigate, pullRequestPath } from '../router'
import type { ActionJob, ActionRun, RepositoryView } from '../types'

const props = defineProps<{ repositoryId: string }>()

interface StageGroup {
  name: string
  status: string
  jobs: ActionJob[]
}

const repository = ref<RepositoryView | null>(null)
const runs = ref<ActionRun[]>([])
const jobsByRun = ref<Record<string, ActionJob[]>>({})
const jobsLoading = ref<Record<string, boolean>>({})
const jobsError = ref<Record<string, string>>({})
const loading = ref(true)
const loadingMore = ref(false)
const error = ref('')
const actionError = ref('')
const retryingRun = ref<string | null>(null)
const retryingStage = ref<string | null>(null)
const hasMore = ref(false)
const nowSec = ref(Math.floor(Date.now() / 1000))
const lastUpdatedAt = ref(Math.floor(Date.now() / 1000))
let stopActionsUpdates: (() => void) | null = null
let clockTimer: number | null = null
const jobQueue: ActionRun[] = []
let activeJobs = 0

function statusTone(status: string): string {
  switch (status) {
    case 'success':
      return 'success'
    case 'failure':
      return 'failure'
    case 'running':
      return 'running'
    case 'queued':
      return 'queued'
    case 'cancelled':
      return 'muted'
    case 'skipped':
      return 'skipped'
    default:
      return 'queued'
  }
}

function aggregateStatus(statuses: string[]): string {
  const priority = ['failure', 'running', 'queued', 'cancelled', 'skipped', 'success']
  for (const status of priority) {
    if (statuses.includes(status)) {
      return status
    }
  }
  return statuses[0] ?? 'queued'
}

function stagesFor(run: ActionRun): StageGroup[] {
  const jobs = jobsByRun.value[run.id] ?? []
  const groups = new Map<string, ActionJob[]>()
  for (const job of jobs) {
    const key = job.stage || job.name
    const existing = groups.get(key)
    if (existing) {
      existing.push(job)
    } else {
      groups.set(key, [job])
    }
  }
  return [...groups.entries()].map(([name, stageJobs]) => ({
    name,
    jobs: stageJobs,
    status: aggregateStatus(stageJobs.map((job) => job.status)),
  }))
}

function jobTitle(job: ActionJob): string {
  const steps = job.steps.map((step) => `${step.name}: ${step.status}`).join(', ')
  return steps ? `${job.name} (${job.status}) - ${steps}` : `${job.name} (${job.status})`
}

function stageTitle(stage: StageGroup): string {
  return stage.jobs.map(jobTitle).join(' | ')
}

function formatActionTime(value: string | null | undefined): string {
  if (!value) {
    return ''
  }
  const parsed = Date.parse(value)
  return Number.isNaN(parsed) ? value : formatDateTime(Math.floor(parsed / 1000))
}

function relativeSeconds(at: number): string {
  const seconds = Math.max(0, nowSec.value - at)
  if (seconds < 1) {
    return 'just now'
  }
  if (seconds === 1) {
    return '1 second ago'
  }
  return `${seconds} seconds ago`
}

const lastUpdatedLabel = computed(() => `Last updated ${relativeSeconds(lastUpdatedAt.value)}`)
const activeWatching = computed(() =>
  runs.value.some((run) => !['success', 'failure', 'cancelled', 'skipped'].includes(run.status)),
)

function applyActionsUpdate(update: ActionsUpdate): void {
  lastUpdatedAt.value = update.at
  nowSec.value = Math.floor(Date.now() / 1000)
  const incoming = new Map(update.runs.map((run) => [run.id, run]))
  const merged = runs.value.map((run) => incoming.get(run.id) ?? run)
  const known = new Set(merged.map((run) => run.id))
  for (const run of update.runs) {
    if (!known.has(run.id)) {
      merged.push(run)
    }
  }
  runs.value = merged
  if (Object.keys(update.jobs).length > 0) {
    jobsByRun.value = { ...jobsByRun.value, ...update.jobs }
  }
  for (const run of update.runs) {
    jobsLoading.value = { ...jobsLoading.value, [run.id]: false }
    jobsError.value = { ...jobsError.value, [run.id]: '' }
  }
}

function hasFailedAction(run: ActionRun): boolean {
  return run.status === 'failure' || stagesFor(run).some((stage) => stage.status === 'failure')
}

async function refreshCurrent(): Promise<void> {
  const limit = Math.min(100, Math.max(runs.value.length, 10))
  const page = await api.repositoryActionRuns(props.repositoryId, 0, limit)
  runs.value = page.runs
  hasMore.value = page.has_more
  jobsByRun.value = {}
  jobsError.value = {}
  lastUpdatedAt.value = Math.floor(Date.now() / 1000)
  nowSec.value = lastUpdatedAt.value
  queueRunJobs(page.runs)
}

async function retryRun(run: ActionRun): Promise<void> {
  if (retryingRun.value !== null) {
    return
  }
  retryingRun.value = run.id
  actionError.value = ''
  try {
    await api.retryRepositoryActionRun(props.repositoryId, run.id)
    await refreshCurrent()
  } catch (caught) {
    actionError.value = errorMessage(caught instanceof Error ? caught : String(caught))
  } finally {
    retryingRun.value = null
  }
}

async function retryStage(run: ActionRun, stage: StageGroup): Promise<void> {
  const failed = stage.jobs.filter((job) => job.status === 'failure')
  if (failed.length === 0 || retryingStage.value !== null) {
    return
  }
  const key = `${run.id}:${stage.name}`
  retryingStage.value = key
  actionError.value = ''
  try {
    for (const job of failed) {
      await api.retryRepositoryActionJob(props.repositoryId, run.id, job.id)
    }
    await refreshCurrent()
  } catch (caught) {
    actionError.value = errorMessage(caught instanceof Error ? caught : String(caught))
  } finally {
    retryingStage.value = null
  }
}

function openPr(run: ActionRun): void {
  if (typeof run.pull_request_number !== 'number') {
    return
  }
  navigate(pullRequestPath(props.repositoryId, run.pull_request_number))
}

async function loadRunJobs(run: ActionRun): Promise<void> {
  jobsLoading.value = { ...jobsLoading.value, [run.id]: true }
  try {
    const jobs = await api.repositoryActionJobs(props.repositoryId, run.id)
    jobsByRun.value = { ...jobsByRun.value, [run.id]: jobs }
    jobsError.value = { ...jobsError.value, [run.id]: '' }
  } catch (caught) {
    jobsError.value = {
      ...jobsError.value,
      [run.id]: errorMessage(caught instanceof Error ? caught : String(caught)),
    }
  } finally {
    jobsLoading.value = { ...jobsLoading.value, [run.id]: false }
  }
}

function drainJobQueue(): void {
  while (activeJobs < 6 && jobQueue.length > 0) {
    const run = jobQueue.shift()
    if (!run || jobsByRun.value[run.id] || jobsLoading.value[run.id]) {
      continue
    }
    activeJobs += 1
    void loadRunJobs(run).finally(() => {
      activeJobs -= 1
      drainJobQueue()
    })
  }
}

function queueRunJobs(newRuns: ActionRun[]): void {
  for (const run of newRuns) {
    if (!jobsByRun.value[run.id] && !jobsLoading.value[run.id]) {
      jobQueue.push(run)
    }
  }
  drainJobQueue()
}

async function loadRuns(reset: boolean): Promise<void> {
  if (reset) {
    loading.value = true
  } else {
    loadingMore.value = true
  }
  error.value = ''
  try {
    const offset = reset ? 0 : runs.value.length
    const limit = reset ? 10 : 50
    const page = await api.repositoryActionRuns(props.repositoryId, offset, limit)
    if (reset) {
      runs.value = page.runs
      jobsByRun.value = {}
      jobsError.value = {}
    } else {
      const known = new Set(runs.value.map((run) => run.id))
      runs.value = [...runs.value, ...page.runs.filter((run) => !known.has(run.id))]
    }
    hasMore.value = page.has_more
    lastUpdatedAt.value = Math.floor(Date.now() / 1000)
    nowSec.value = lastUpdatedAt.value
    queueRunJobs(page.runs)
  } catch (caught) {
    error.value = errorMessage(caught instanceof Error ? caught : String(caught))
  } finally {
    loading.value = false
    loadingMore.value = false
  }
}

onMounted(async () => {
  stopActionsUpdates = onActionsUpdate((update) => {
    if (update.repositoryId === props.repositoryId) {
      applyActionsUpdate(update)
    }
  })
  clockTimer = window.setInterval(() => {
    nowSec.value = Math.floor(Date.now() / 1000)
  }, 1000)
  try {
    const repositories = await api.repositories()
    repository.value = repositories.find((item) => item.id === props.repositoryId) ?? null
  } catch {
    repository.value = null
  }
  await loadRuns(true)
})

onBeforeUnmount(() => {
  stopActionsUpdates?.()
  stopActionsUpdates = null
  if (clockTimer !== null) {
    window.clearInterval(clockTimer)
    clockTimer = null
  }
})
</script>

<template>
  <div>
    <div class="d-flex flex-wrap align-items-center justify-content-between gap-2 mb-4">
      <div class="d-flex align-items-center gap-3">
        <BackButton fallback="/" />
        <div>
          <h1 class="h2 mb-1 d-flex align-items-center gap-2">
            <MdIcon name="workflows" :size="24" />Actions
          </h1>
          <div class="small text-muted">
            <span class="repo-path">{{ repository?.path ?? props.repositoryId }}</span>
            <span v-if="repository" class="badge text-bg-dark ms-2">
              {{ repository.provider_name }}
            </span>
          </div>
        </div>
      </div>
      <div class="d-flex flex-wrap align-items-center gap-2">
        <span v-if="activeWatching" class="badge text-bg-primary d-inline-flex align-items-center">
          <span class="spinner-border spinner-border-sm me-1" aria-hidden="true"></span>
          watching
        </span>
        <span class="small text-muted">{{ lastUpdatedLabel }}</span>
        <button class="btn btn-outline-secondary" :disabled="loading" @click="loadRuns(true)">
          <MdIcon name="refresh" :size="16" class="me-1" />Refresh
        </button>
      </div>
    </div>

    <div v-if="error" class="alert alert-danger">{{ error }}</div>
    <div v-if="actionError" class="alert alert-danger">{{ actionError }}</div>

    <div v-if="loading" class="text-center text-muted py-5">Loading workflow runs...</div>

    <template v-else>
      <div v-if="runs.length === 0" class="alert alert-secondary">
        No workflow runs found for this repository.
      </div>

      <div v-else class="action-list">
        <article
          v-for="run in runs"
          :key="run.id"
          class="action-row"
          :class="`tone-${statusTone(run.status)}`"
        >
          <div class="action-main">
            <div class="action-title">
              <a
                v-if="run.pull_request_number !== null && run.pull_request_number !== undefined"
                :href="pullRequestPath(props.repositoryId, run.pull_request_number)"
                class="fw-semibold"
                @click.prevent="openPr(run)"
              >#{{ run.pull_request_number }}</a>
              <a
                v-else
                :href="run.web_url"
                target="_blank"
                rel="noopener noreferrer"
                class="fw-semibold"
              >#{{ run.number }}</a>
              <span class="ms-1">{{ run.title }}</span>
            </div>
            <div class="action-meta small text-muted">
              <span>{{ run.workflow_name }}</span>
              <span v-if="run.branch">branch <code>{{ run.branch }}</code></span>
              <span v-if="run.commit_sha">commit <code>{{ (run.commit_sha ?? '').slice(0, 8) }}</code></span>
              <span v-if="run.event">{{ run.event }}</span>
              <span>{{ formatActionTime(run.created_at ?? null) }}</span>
            </div>
          </div>

          <div v-if="run.actor" class="action-actor small text-muted">
            <img
              v-if="run.actor.avatar_url"
              :src="run.actor.avatar_url"
              :alt="run.actor.username"
              class="action-avatar"
              loading="lazy"
            />
            <span>{{ run.actor.name || run.actor.username }}</span>
          </div>

          <div class="action-stages">
            <span v-if="jobsLoading[run.id]" class="text-muted small">
              <span class="spinner-border spinner-border-sm me-1" aria-hidden="true"></span>stages
            </span>
            <span v-else-if="jobsError[run.id]" class="small text-danger">
              {{ jobsError[run.id] }}
            </span>
            <template v-else>
              <span
                v-for="stage in stagesFor(run)"
                :key="stage.name"
                class="action-stage"
                :class="`tone-${statusTone(stage.status)}`"
                :title="stageTitle(stage)"
              >
                <span class="action-stage-name">{{ stage.name }}</span>
                <span
                  v-for="job in stage.jobs"
                  :key="job.id"
                  class="action-pip"
                  :class="`tone-${statusTone(job.status)}`"
                  :title="jobTitle(job)"
                ></span>
                <button
                  v-if="stage.status === 'failure'"
                  type="button"
                  class="action-stage-retry"
                  :disabled="retryingStage === `${run.id}:${stage.name}`"
                  title="Re-run failed action(s)"
                  aria-label="Re-run failed action(s)"
                  @click.stop="retryStage(run, stage)"
                >
                  <span
                    v-if="retryingStage === `${run.id}:${stage.name}`"
                    class="spinner-border spinner-border-sm"
                    aria-hidden="true"
                  ></span>
                  <MdIcon v-else name="refresh" :size="11" />
                </button>
              </span>
              <span v-if="stagesFor(run).length === 0" class="small text-muted">no stages</span>
            </template>
          </div>

          <div class="action-actions">
            <button
              v-if="hasFailedAction(run)"
              type="button"
              class="btn btn-sm btn-outline-warning"
              :disabled="retryingRun === run.id"
              title="Re-run all failed actions"
              aria-label="Re-run all failed actions"
              @click="retryRun(run)"
            >
              <span
                v-if="retryingRun === run.id"
                class="spinner-border spinner-border-sm"
                aria-hidden="true"
              ></span>
              <MdIcon v-else name="refresh" :size="14" />
            </button>
            <a
              :href="run.web_url"
              target="_blank"
              rel="noopener noreferrer"
              class="btn btn-sm btn-outline-secondary"
              title="Open in provider"
              aria-label="Open in provider"
            >
              <MdIcon name="openNew" :size="14" />
            </a>
          </div>
        </article>

        <div v-if="hasMore" class="text-center mt-3">
          <button class="btn btn-outline-secondary" :disabled="loadingMore" @click="loadRuns(false)">
            <span
              v-if="loadingMore"
              class="spinner-border spinner-border-sm me-1"
              aria-hidden="true"
            ></span>
            Load more (next 50)
          </button>
        </div>
      </div>
    </template>
  </div>
</template>
