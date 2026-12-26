<!-- SPDX-License-Identifier: MPL-2.0 -->
<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { api, errorMessage } from '../api'
import { formatDate } from '../datetime'
import BackButton from '../components/BackButton.vue'
import LiveUpdateToast from '../components/LiveUpdateToast.vue'
import MdIcon from '../components/MdIcon.vue'
import { onRealtimeUpdate, type RealtimeUpdate } from '../realtime'
import { navigate, pullRequestPath } from '../router'
import type {
  IssueItem,
  LabelItem,
  Person,
  PullRequestItem,
  RepositoryView,
} from '../types'

const props = defineProps<{
  repositoryId: string
  kind: 'issues' | 'pull-requests'
}>()

const loading = ref(true)
const refreshing = ref(false)
const error = ref('')
const repository = ref<RepositoryView | null>(null)
const issues = ref<IssueItem[]>([])
const pullRequests = ref<PullRequestItem[]>([])
const pendingUpdate = ref<RealtimeUpdate | null>(null)
const prListContainer = ref<HTMLElement | null>(null)
const assigneeErrors = ref<Record<number, boolean>>({})
const assigneeRequests = new Set<number>()
let assigneeObserver: IntersectionObserver | null = null
let stopRealtimeUpdates: (() => void) | null = null

async function fetchListing(): Promise<void> {
  if (props.kind === 'issues') {
    const result = await api.repositoryIssues(props.repositoryId)
    repository.value = result.repository
    issues.value = result.issues
    pullRequests.value = []
  } else {
    const result = await api.repositoryPullRequests(props.repositoryId)
    repository.value = result.repository
    pullRequests.value = result.pull_requests
    assigneeErrors.value = {}
    issues.value = []
  }
}

async function load(): Promise<void> {
  loading.value = true
  error.value = ''
  try {
    await fetchListing()
  } catch (caught) {
    error.value = errorMessage(caught instanceof Error ? caught : String(caught))
  } finally {
    loading.value = false
  }
}

async function refreshAll(): Promise<void> {
  refreshing.value = true
  error.value = ''
  try {
    await api.refreshRepository(props.repositoryId)
    await fetchListing()
  } catch (caught) {
    error.value = errorMessage(caught instanceof Error ? caught : String(caught))
  } finally {
    refreshing.value = false
  }
}

async function refreshFromToast(): Promise<void> {
  pendingUpdate.value = null
  await refreshAll()
}

function onRouteChange(): void {
  pendingUpdate.value = null
  void load()
}

watch(() => [props.repositoryId, props.kind], onRouteChange)
onMounted(() => {
  stopRealtimeUpdates = onRealtimeUpdate((update) => {
    if (update.repositoryId !== props.repositoryId) {
      return
    }
    const expectedKind = props.kind === 'issues' ? 'issue' : 'pull_request'
    if (update.eventKind !== expectedKind) {
      return
    }
    pendingUpdate.value = update
  })
  void load()
})
function disconnectAssigneeObserver(): void {
  assigneeObserver?.disconnect()
  assigneeObserver = null
}

async function resolveAssignees(number: number): Promise<void> {
  const item = pullRequests.value.find((pullRequest) => pullRequest.number === number)
  if (
    !item ||
    item.assignees_known ||
    item.assignees.length > 0 ||
    assigneeRequests.has(number) ||
    assigneeErrors.value[number]
  ) {
    return
  }
  assigneeRequests.add(number)
  try {
    const response = await api.pullRequestAssignees(props.repositoryId, number)
    const target = pullRequests.value.find((pullRequest) => pullRequest.number === number)
    if (target) {
      target.assignees = response.assignees
      target.assignees_known = true
    }
  } catch {
    assigneeErrors.value = { ...assigneeErrors.value, [number]: true }
  } finally {
    assigneeRequests.delete(number)
  }
}

function observePullRequests(): void {
  disconnectAssigneeObserver()
  if (props.kind !== 'pull-requests') {
    return
  }
  const unresolved = pullRequests.value.filter(
    (pullRequest) =>
      !pullRequest.assignees_known &&
      pullRequest.assignees.length === 0 &&
      !assigneeErrors.value[pullRequest.number],
  )
  if (unresolved.length === 0) {
    return
  }
  if (typeof IntersectionObserver === 'undefined') {
    for (const pullRequest of unresolved) {
      void resolveAssignees(pullRequest.number)
    }
    return
  }
  const root = prListContainer.value
  if (!root) {
    return
  }
  assigneeObserver = new IntersectionObserver(
    (entries) => {
      for (const entry of entries) {
        if (!entry.isIntersecting) {
          continue
        }
        const number = Number((entry.target as HTMLElement).dataset.prNumber)
        if (!Number.isNaN(number)) {
          assigneeObserver?.unobserve(entry.target)
          void resolveAssignees(number)
        }
      }
    },
    { rootMargin: '200px 0px' },
  )
  for (const element of root.querySelectorAll<HTMLElement>('[data-pr-number]')) {
    const number = Number(element.dataset.prNumber)
    const item = pullRequests.value.find((pullRequest) => pullRequest.number === number)
    if (item && !item.assignees_known && item.assignees.length === 0) {
      assigneeObserver.observe(element)
    }
  }
}

watch([pullRequests, loading, () => props.kind], () => {
  observePullRequests()
}, { flush: 'post' })

onBeforeUnmount(() => {
  disconnectAssigneeObserver()
  stopRealtimeUpdates?.()
  stopRealtimeUpdates = null
})

const pullRequestGroups = computed(() => {
  const groups = new Map<string, PullRequestItem[]>()
  for (const pullRequest of pullRequests.value) {
    const branch = pullRequest.target_branch || 'default'
    const items = groups.get(branch) ?? []
    items.push(pullRequest)
    groups.set(branch, items)
  }
  return [...groups.entries()]
    .sort(([left], [right]) => left.localeCompare(right))
    .map(([branch, items]) => ({
      branch,
      items: [...items].sort((left, right) => {
        if (left.is_draft !== right.is_draft) {
          return left.is_draft ? 1 : -1
        }
        return (right.created_at ?? '').localeCompare(left.created_at ?? '')
      }),
    }))
})

function labelStyle(label: LabelItem): Record<string, string> {
  if (!label.color) {
    return {}
  }
  const hex = label.color.startsWith('#') ? label.color : `#${label.color}`
  if (!/^#[0-9a-fA-F]{6}$/.test(hex)) {
    return {}
  }
  const red = Number.parseInt(hex.slice(1, 3), 16)
  const green = Number.parseInt(hex.slice(3, 5), 16)
  const blue = Number.parseInt(hex.slice(5, 7), 16)
  const luminance = 0.299 * red + 0.587 * green + 0.114 * blue
  return { backgroundColor: hex, color: luminance > 150 ? '#111111' : '#ffffff' }
}

function initials(person: Person): string {
  const source = person.name || person.username || '?'
  return source
    .split(/\s+/)
    .filter(Boolean)
    .slice(0, 2)
    .map((part) => part[0]?.toUpperCase() ?? '')
    .join('')
}


</script>

<template>
  <div>
    <div class="d-flex flex-wrap align-items-center justify-content-between gap-2 mb-4">
      <div class="d-flex align-items-center gap-3">
        <BackButton fallback="/" />
        <div>
          <h1 class="h2 mb-1 d-flex align-items-center gap-2">
            <MdIcon :name="kind === 'issues' ? 'bugOutline' : 'pullRequest'" :size="24" />
            {{ kind === 'issues' ? 'Issues' : 'Pull requests' }}
          </h1>
          <div v-if="repository" class="small text-muted">
            <span class="repo-path">{{ repository.path }}</span>
            <span class="badge text-bg-dark ms-2">{{ repository.provider_name }}</span>
            <span v-if="repository.source_label" class="badge text-bg-light ms-1">
              {{ repository.source_label }}
            </span>
          </div>
        </div>
      </div>
      <div v-if="repository" class="d-flex flex-wrap align-items-center gap-2">
        <button
          type="button"
          class="btn btn-outline-secondary"
          :disabled="refreshing || loading"
          @click="refreshAll"
        >
          <MdIcon name="refresh" :size="16" class="me-1" />{{ refreshing ? 'Refreshing...' : 'Refresh' }}
        </button>
        <a
          v-if="kind === 'pull-requests' && repository.pull_requests_url"
          class="btn btn-outline-dark"
          :href="repository.pull_requests_url"
          target="_blank"
          rel="noopener noreferrer"
        >
          <MdIcon name="openNew" :size="16" class="me-1" />See pull-requests
        </a>
        <a
          v-else
          class="btn btn-outline-dark"
          :href="repository.web_url"
          target="_blank"
          rel="noopener noreferrer"
        >
          <MdIcon name="openNew" :size="16" class="me-1" />Open repository
        </a>
      </div>
    </div>

    <div v-if="error" class="alert alert-danger">{{ error }}</div>
    <div v-if="loading" class="text-center py-5 text-muted">Loading...</div>

    <template v-else-if="kind === 'issues'">
      <div v-if="issues.length === 0" class="card repo-card">
        <div class="card-body text-center py-5 text-muted">No open issues.</div>
      </div>
      <div v-else class="d-flex flex-column gap-2">
        <div v-for="issue in issues" :key="issue.number" class="card repo-card">
          <div class="card-body">
            <div class="d-flex flex-wrap justify-content-between align-items-start gap-2">
              <div>
                <a
                  class="fw-semibold text-decoration-none"
                  :href="issue.web_url"
                  target="_blank"
                  rel="noopener noreferrer"
                >
                  <MdIcon name="bugOutline" :size="16" class="me-1 text-muted" />
                  {{ issue.title }}
                </a>
                <span class="text-muted small ms-2">#{{ issue.number }}</span>
              </div>
              <span class="small text-muted d-inline-flex align-items-center gap-1">
                <MdIcon name="calendar" :size="14" />
                {{ formatDate(issue.created_at) }}
              </span>
            </div>

            <div v-if="issue.labels.length > 0" class="mt-2 d-flex flex-wrap align-items-center gap-1">
              <span class="small text-muted d-inline-flex align-items-center gap-1 me-1">
                <MdIcon name="label" :size="14" />Labels:
              </span>
              <span
                v-for="label in issue.labels"
                :key="label.name"
                class="badge rounded-pill"
                :class="label.color ? '' : 'text-bg-secondary'"
                :style="labelStyle(label)"
              >
                {{ label.name }}
              </span>
            </div>

            <div
              v-if="issue.assignees.length > 0"
              class="mt-2 d-flex flex-wrap align-items-center gap-2"
            >
              <span class="small assignee-label d-inline-flex align-items-center gap-1">
                <MdIcon name="assignee" :size="14" />Assignees:
              </span>
              <span
                v-for="person in issue.assignees"
                :key="person.username"
                class="d-inline-flex align-items-center gap-1"
                :title="`Assignee: ${person.name} (@${person.username})`"
              >
                <img
                  v-if="person.avatar_url"
                  class="avatar-bubble avatar-assignee"
                  :src="person.avatar_url"
                  :alt="`Assignee ${person.name}`"
                />
                <span v-else class="avatar-bubble avatar-assignee">{{ initials(person) }}</span>
                <span class="small">{{ person.name }}</span>
              </span>
            </div>
          </div>
        </div>
      </div>
    </template>

    <template v-else>
      <div v-if="pullRequests.length === 0" class="card repo-card">
        <div class="card-body text-center py-5 text-muted">No open pull requests.</div>
      </div>
      <div v-else ref="prListContainer">
        <section v-for="group in pullRequestGroups" :key="group.branch" class="mb-4">
          <h2 class="h5 d-flex align-items-center gap-2 mb-2">
            <MdIcon name="branch" :size="18" />
            Target branch: <code>{{ group.branch }}</code>
            <span class="badge text-bg-light">{{ group.items.length }}</span>
          </h2>
          <div class="d-flex flex-column gap-2">
            <div
              v-for="pullRequest in group.items"
              :key="pullRequest.number"
              class="card repo-card"
              :class="{ 'pr-card-all-reviewed': pullRequest.all_files_reviewed }"
              :data-pr-number="pullRequest.number"
              :title="pullRequest.all_files_reviewed ? 'All files approved' : undefined"
            >
              <div class="card-body">
                <div class="d-flex flex-wrap justify-content-between align-items-start gap-2">
                  <div>
                    <a
                      class="fw-semibold text-decoration-none"
                      :href="pullRequestPath(props.repositoryId, pullRequest.number)"
                      @click.prevent="navigate(pullRequestPath(props.repositoryId, pullRequest.number))"
                    >
                      <MdIcon name="pullRequest" :size="16" class="me-1 text-muted" />
                      {{ pullRequest.title }}
                    </a>
                    <a
                      class="small text-muted ms-1"
                      :href="pullRequest.web_url"
                      target="_blank"
                      rel="noopener noreferrer"
                      title="Open on provider"
                    >
                      <MdIcon name="openNew" :size="13" />
                    </a>
                    <span class="text-muted small ms-2">#{{ pullRequest.number }}</span>
                    <span v-if="pullRequest.viewed" class="small text-muted ms-1">viewed</span>
                    <span v-if="pullRequest.is_draft" class="badge text-bg-secondary ms-2">
                      <MdIcon name="draft" :size="12" class="me-1" />Draft
                    </span>
                  </div>
                  <span class="small text-muted d-inline-flex align-items-center gap-1">
                    <MdIcon name="calendar" :size="14" />
                    {{ formatDate(pullRequest.created_at) }}
                  </span>
                </div>

                <div
                  v-if="pullRequest.labels.length > 0"
                  class="mt-2 d-flex flex-wrap align-items-center gap-1"
                >
                  <span class="small text-muted d-inline-flex align-items-center gap-1 me-1">
                    <MdIcon name="label" :size="14" />Labels:
                  </span>
                  <span
                    v-for="label in pullRequest.labels"
                    :key="label.name"
                    class="badge rounded-pill"
                    :class="label.color ? '' : 'text-bg-secondary'"
                    :style="labelStyle(label)"
                  >
                    {{ label.name }}
                  </span>
                </div>

                <div class="mt-2 d-flex flex-wrap align-items-center gap-3">
                  <div class="d-flex flex-wrap align-items-center gap-2">
                    <span class="small approval-label d-inline-flex align-items-center gap-1">
                      <MdIcon name="approved" :size="14" />Approved by:
                    </span>
                    <span v-if="pullRequest.approvals.length === 0" class="small text-muted">
                      No approvals
                    </span>
                    <span
                      v-for="person in pullRequest.approvals"
                      :key="person.username"
                      class="d-inline-flex align-items-center gap-1"
                      :title="`Approved by ${person.name} (@${person.username})`"
                    >
                      <img
                        v-if="person.avatar_url"
                        class="avatar-bubble avatar-approval"
                        :src="person.avatar_url"
                        :alt="`Approved by ${person.name}`"
                      />
                      <span v-else class="avatar-bubble avatar-approval">
                        {{ initials(person) }}
                      </span>
                    </span>
                  </div>

                  <div class="d-flex flex-wrap align-items-center gap-2">
                    <span class="small assignee-label d-inline-flex align-items-center gap-1">
                      <MdIcon name="assignee" :size="14" />Assignees:
                    </span>
                    <span
                      v-if="!pullRequest.assignees_known && assigneeErrors[pullRequest.number]"
                      class="small text-muted"
                    >
                      Assignees unavailable
                    </span>
                    <span
                      v-else-if="!pullRequest.assignees_known && pullRequest.assignees.length === 0"
                      class="small text-muted"
                    >
                      Resolving assignees...
                    </span>
                    <span v-else-if="pullRequest.assignees.length === 0" class="small text-muted">
                      Unassigned
                    </span>
                    <span
                      v-for="person in pullRequest.assignees"
                      :key="person.username"
                      class="d-inline-flex align-items-center gap-1"
                      :title="`Assignee: ${person.name} (@${person.username})`"
                    >
                      <img
                        v-if="person.avatar_url"
                        class="avatar-bubble avatar-assignee"
                        :src="person.avatar_url"
                        :alt="`Assignee ${person.name}`"
                      />
                      <span v-else class="avatar-bubble avatar-assignee">
                        {{ initials(person) }}
                      </span>
                      <span class="small">{{ person.name }}</span>
                    </span>
                  </div>
                </div>
              </div>
            </div>
          </div>
        </section>
      </div>
    </template>
    <LiveUpdateToast
      :update="pendingUpdate"
      :busy="refreshing"
      @refresh="refreshFromToast"
      @dismiss="pendingUpdate = null"
    />
  </div>
</template>
