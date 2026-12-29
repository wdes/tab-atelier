<!-- SPDX-License-Identifier: MPL-2.0 -->
<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { api, errorMessage } from '../api'
import { formatDate } from '../datetime'
import BackButton from '../components/BackButton.vue'
import LabelEditor from '../components/LabelEditor.vue'
import LiveUpdateToast from '../components/LiveUpdateToast.vue'
import MilestoneEditor from '../components/MilestoneEditor.vue'
import SavedIndicator from '../components/SavedIndicator.vue'
import MdIcon from '../components/MdIcon.vue'
import TitleEditor from '../components/TitleEditor.vue'
import { onRealtimeUpdate, type RealtimeUpdate } from '../realtime'
import { pullRequestPath } from '../router'
import type {
  IssueItem,
  LabelItem,
  MilestoneItem,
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
const availableLabels = ref<LabelItem[]>([])
const labelEditorNumber = ref<number | null>(null)
const labelError = ref('')
const availableMilestones = ref<MilestoneItem[]>([])
const milestoneEditorNumber = ref<number | null>(null)
const milestoneError = ref('')
type ItemSaveField = 'labels' | 'milestone'
type ItemSaveState = 'idle' | 'saving' | 'saved'
const itemSaveStates = ref<Record<string, ItemSaveState>>({})

function itemSaveKey(field: ItemSaveField, number: number): string {
  return `${field}:${number}`
}

function setItemSaveState(field: ItemSaveField, number: number, state: ItemSaveState): void {
  const key = itemSaveKey(field, number)
  itemSaveStates.value = { ...itemSaveStates.value, [key]: state }
}

function itemSaving(field: ItemSaveField, number: number): boolean {
  return itemSaveStates.value[itemSaveKey(field, number)] === 'saving'
}

function itemSaved(field: ItemSaveField, number: number): boolean {
  return itemSaveStates.value[itemSaveKey(field, number)] === 'saved'
}

function pullRequestLabel(pullRequest: PullRequestItem): string {
  const heading = `#${pullRequest.number}`
  if (!pullRequest.author) {
    return heading
  }
  const displayName = pullRequest.author.name || pullRequest.author.username
  return `${heading} by @${pullRequest.author.username} - ${displayName}`
}
const titleError = ref('')
const prListContainer = ref<HTMLElement | null>(null)
const assigneeErrors = ref<Record<number, boolean>>({})
const assigneeRequests = new Set<number>()
const approvalErrors = ref<Record<number, boolean>>({})
const approvalRequests = new Set<number>()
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
    approvalErrors.value = {}
    issues.value = []
  }
}

async function loadAvailableLabels(): Promise<void> {
  try {
    const result = await api.repositoryLabels(props.repositoryId)
    availableLabels.value = result.labels
  } catch {
    availableLabels.value = []
  }
}

async function loadAvailableMilestones(): Promise<void> {
  try {
    const result = await api.repositoryMilestones(props.repositoryId)
    availableMilestones.value = result.milestones
  } catch {
    availableMilestones.value = []
  }
}

async function load(): Promise<void> {
  loading.value = true
  error.value = ''
  labelError.value = ''
  titleError.value = ''
  labelEditorNumber.value = null
  availableLabels.value = []
  milestoneError.value = ''
  milestoneEditorNumber.value = null
  itemSaveStates.value = {}
  availableMilestones.value = []
  try {
    await fetchListing()
    void loadAvailableLabels()
    void loadAvailableMilestones()
  } catch (caught) {
    error.value = errorMessage(caught instanceof Error ? caught : String(caught))
  } finally {
    loading.value = false
  }
}

async function refreshAll(): Promise<void> {
  refreshing.value = true
  error.value = ''
  labelError.value = ''
  titleError.value = ''
  labelEditorNumber.value = null
  milestoneError.value = ''
  milestoneEditorNumber.value = null
  itemSaveStates.value = {}
  try {
    await api.refreshRepository(props.repositoryId)
    await fetchListing()
    void loadAvailableLabels()
    void loadAvailableMilestones()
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

async function resolveApprovals(number: number): Promise<void> {
  const item = pullRequests.value.find((pullRequest) => pullRequest.number === number)
  if (
    !item ||
    item.approvals_known ||
    item.approvals.length > 0 ||
    approvalRequests.has(number) ||
    approvalErrors.value[number]
  ) {
    return
  }
  approvalRequests.add(number)
  try {
    const response = await api.pullRequestApprovals(props.repositoryId, number)
    const target = pullRequests.value.find((pullRequest) => pullRequest.number === number)
    if (target) {
      target.approvals = response.approvals
      target.approvals_known = true
    }
  } catch {
    approvalErrors.value = { ...approvalErrors.value, [number]: true }
  } finally {
    approvalRequests.delete(number)
  }
}

function needsAssigneeResolution(pullRequest: PullRequestItem): boolean {
  return (
    !pullRequest.assignees_known &&
    pullRequest.assignees.length === 0 &&
    !assigneeErrors.value[pullRequest.number]
  )
}

function needsApprovalResolution(pullRequest: PullRequestItem): boolean {
  return (
    !pullRequest.approvals_known &&
    pullRequest.approvals.length === 0 &&
    !approvalErrors.value[pullRequest.number]
  )
}

function observePullRequests(): void {
  disconnectAssigneeObserver()
  if (props.kind !== 'pull-requests') {
    return
  }
  const unresolved = pullRequests.value.filter(
    (pullRequest) => needsAssigneeResolution(pullRequest) || needsApprovalResolution(pullRequest),
  )
  if (unresolved.length === 0) {
    return
  }
  if (typeof IntersectionObserver === 'undefined') {
    for (const pullRequest of unresolved) {
      if (needsAssigneeResolution(pullRequest)) {
        void resolveAssignees(pullRequest.number)
      }
      if (needsApprovalResolution(pullRequest)) {
        void resolveApprovals(pullRequest.number)
      }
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
          const pullRequest = pullRequests.value.find((item) => item.number === number)
          if (pullRequest && needsAssigneeResolution(pullRequest)) {
            void resolveAssignees(number)
          }
          if (pullRequest && needsApprovalResolution(pullRequest)) {
            void resolveApprovals(number)
          }
        }
      }
    },
    { rootMargin: '200px 0px' },
  )
  for (const element of root.querySelectorAll<HTMLElement>('[data-pr-number]')) {
    const number = Number(element.dataset.prNumber)
    const item = pullRequests.value.find((pullRequest) => pullRequest.number === number)
    if (item && (needsAssigneeResolution(item) || needsApprovalResolution(item))) {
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

const labelOptions = computed(() => {
  const map = new Map<string, LabelItem>()
  for (const label of availableLabels.value) {
    if (!map.has(label.name)) {
      map.set(label.name, label)
    }
  }
  for (const item of [...issues.value, ...pullRequests.value]) {
    for (const label of item.labels) {
      if (!map.has(label.name)) {
        map.set(label.name, label)
      }
    }
  }
  return [...map.values()]
})

function setLabelEditorOpen(number: number, open: boolean): void {
  if (open) {
    labelError.value = ''
    labelEditorNumber.value = number
  } else if (labelEditorNumber.value === number) {
    labelEditorNumber.value = null
  }
}

const milestoneOptions = computed(() => {
  const map = new Map<number, MilestoneItem>()
  for (const milestone of availableMilestones.value) {
    if (!map.has(milestone.id)) {
      map.set(milestone.id, milestone)
    }
  }
  for (const item of [...issues.value, ...pullRequests.value]) {
    if (item.milestone && !map.has(item.milestone.id)) {
      map.set(item.milestone.id, item.milestone)
    }
  }
  return [...map.values()]
})

function setMilestoneEditorOpen(number: number, open: boolean): void {
  if (open) {
    milestoneError.value = ''
    milestoneEditorNumber.value = number
  } else if (milestoneEditorNumber.value === number) {
    milestoneEditorNumber.value = null
  }
}

function labelMetadata(names: string[]): LabelItem[] {
  const map = new Map(labelOptions.value.map((label) => [label.name, label]))
  return names.map(
    (name) =>
      map.get(name) ?? {
        name,
        color: null,
        description: null,
      },
  )
}

async function saveLabels(number: number, names: string[]): Promise<void> {
  labelError.value = ''
  const target =
    props.kind === 'issues'
      ? issues.value.find((issue) => issue.number === number)
      : pullRequests.value.find((pullRequest) => pullRequest.number === number)
  const previous = target ? target.labels : []
  if (target) {
    target.labels = labelMetadata(names)
  }
  setItemSaveState('labels', number, 'saving')
  try {
    const response =
      props.kind === 'issues'
        ? await api.setIssueLabels(props.repositoryId, number, names)
        : await api.setPullRequestLabels(props.repositoryId, number, names)
    if (target) {
      target.labels = response.labels
    }
    setItemSaveState('labels', number, 'saved')
  } catch (caught) {
    if (target) {
      target.labels = previous
    }
    labelError.value = errorMessage(caught instanceof Error ? caught : String(caught))
    setItemSaveState('labels', number, 'idle')
  }
}

async function saveMilestone(number: number, milestoneId: number | null): Promise<void> {
  milestoneError.value = ''
  const target =
    props.kind === 'issues'
      ? issues.value.find((issue) => issue.number === number)
      : pullRequests.value.find((pullRequest) => pullRequest.number === number)
  const previous = target?.milestone ?? null
  const optimistic =
    milestoneId === null
      ? null
      : (milestoneOptions.value.find((milestone) => milestone.id === milestoneId) ?? null)
  if (target) {
    target.milestone = optimistic
  }
  setItemSaveState('milestone', number, 'saving')
  try {
    const response =
      props.kind === 'issues'
        ? await api.setIssueMilestone(props.repositoryId, number, milestoneId)
        : await api.setPullRequestMilestone(props.repositoryId, number, milestoneId)
    if (target) {
      target.milestone = response.milestone ?? null
    }
    setItemSaveState('milestone', number, 'saved')
  } catch (caught) {
    if (target) {
      target.milestone = previous
    }
    milestoneError.value = errorMessage(caught instanceof Error ? caught : String(caught))
    setItemSaveState('milestone', number, 'idle')
  }
}

async function saveTitle(number: number, title: string): Promise<void> {
  titleError.value = ''
  const target =
    props.kind === 'issues'
      ? issues.value.find((issue) => issue.number === number)
      : pullRequests.value.find((pullRequest) => pullRequest.number === number)
  const previous = target?.title ?? ''
  if (target) {
    target.title = title
  }
  try {
    const response =
      props.kind === 'issues'
        ? await api.setIssueTitle(props.repositoryId, number, title)
        : await api.setPullRequestTitle(props.repositoryId, number, title)
    if (target) {
      target.title = response.title
    }
  } catch (caught) {
    if (target) {
      target.title = previous
    }
    titleError.value = errorMessage(caught instanceof Error ? caught : String(caught))
  }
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
    <div v-if="labelError" class="alert alert-danger py-2 small">{{ labelError }}</div>
    <div v-if="milestoneError" class="alert alert-danger py-2 small">{{ milestoneError }}</div>
    <div v-if="titleError" class="alert alert-danger py-2 small">{{ titleError }}</div>
    <div v-if="loading" class="text-center py-5 text-muted">Loading...</div>

    <template v-else-if="kind === 'issues'">
      <div v-if="issues.length === 0" class="card repo-card">
        <div class="card-body text-center py-5 text-muted">No open issues.</div>
      </div>
      <div v-else class="d-flex flex-column gap-2">
        <div v-for="issue in issues" :key="issue.number" class="card repo-card">
          <div class="card-body">
            <div class="d-flex flex-wrap justify-content-between align-items-start gap-2">
              <div class="d-flex flex-wrap align-items-center gap-1">
                <TitleEditor
                  :title="issue.title"
                  :href="issue.web_url"
                  external
                  @save="saveTitle(issue.number, $event)"
                >
                  <template #leading>
                    <MdIcon name="bugOutline" :size="16" class="me-1 text-muted" />
                  </template>
                </TitleEditor>
                <span class="text-muted small ms-2">#{{ issue.number }}</span>
              </div>
              <span class="small text-muted d-inline-flex align-items-center gap-1">
                <MdIcon name="calendar" :size="14" />
                {{ formatDate(issue.created_at) }}
              </span>
            </div>

            <div class="mt-2 d-flex flex-wrap align-items-center gap-2">
              <LabelEditor
                :labels="issue.labels"
                :available-labels="labelOptions"
                :open="labelEditorNumber === issue.number"
                show-prefix
                title="Apply labels to this issue"
                @update:open="setLabelEditorOpen(issue.number, $event)"
                @save="saveLabels(issue.number, $event)"
              />
              <SavedIndicator
                :saving="itemSaving('labels', issue.number)"
                :saved="itemSaved('labels', issue.number)"
                title="Labels saved"
                saving-title="Saving labels..."
              />
            </div>

            <div class="mt-2 d-flex flex-wrap align-items-center gap-2">
              <MilestoneEditor
                :milestone="issue.milestone"
                :available-milestones="milestoneOptions"
                :open="milestoneEditorNumber === issue.number"
                show-prefix
                title="Set milestone for this issue"
                @update:open="setMilestoneEditorOpen(issue.number, $event)"
                @save="saveMilestone(issue.number, $event)"
              />
              <SavedIndicator
                :saving="itemSaving('milestone', issue.number)"
                :saved="itemSaved('milestone', issue.number)"
                title="Milestone saved"
                saving-title="Saving milestone..."
              />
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
                  <div class="d-flex flex-wrap align-items-center gap-1">
                    <TitleEditor
                      route
                      :title="pullRequest.title"
                      :href="pullRequestPath(props.repositoryId, pullRequest.number)"
                      @save="saveTitle(pullRequest.number, $event)"
                    >
                      <template #leading>
                        <MdIcon name="pullRequest" :size="16" class="me-1 text-muted" />
                      </template>
                    </TitleEditor>
                    <a
                      class="small text-muted ms-1"
                      :href="pullRequest.web_url"
                      target="_blank"
                      rel="noopener noreferrer"
                      title="Open on provider"
                    >
                      <MdIcon name="openNew" :size="13" />
                    </a>
                    <span class="text-muted small ms-2">{{ pullRequestLabel(pullRequest) }}</span>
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

                <div class="mt-2 d-flex flex-wrap align-items-center gap-2">
                  <LabelEditor
                    :labels="pullRequest.labels"
                    :available-labels="labelOptions"
                    :open="labelEditorNumber === pullRequest.number"
                    show-prefix
                    @update:open="setLabelEditorOpen(pullRequest.number, $event)"
                    @save="saveLabels(pullRequest.number, $event)"
                  />
                  <SavedIndicator
                    :saving="itemSaving('labels', pullRequest.number)"
                    :saved="itemSaved('labels', pullRequest.number)"
                    title="Labels saved"
                    saving-title="Saving labels..."
                  />
                </div>

                <div class="mt-2 d-flex flex-wrap align-items-center gap-2">
                  <MilestoneEditor
                    :milestone="pullRequest.milestone"
                    :available-milestones="milestoneOptions"
                    :open="milestoneEditorNumber === pullRequest.number"
                    show-prefix
                    title="Set milestone for this pull request"
                    @update:open="setMilestoneEditorOpen(pullRequest.number, $event)"
                    @save="saveMilestone(pullRequest.number, $event)"
                  />
                  <SavedIndicator
                    :saving="itemSaving('milestone', pullRequest.number)"
                    :saved="itemSaved('milestone', pullRequest.number)"
                    title="Milestone saved"
                    saving-title="Saving milestone..."
                  />
                </div>

                <div class="mt-2 d-flex flex-wrap align-items-center gap-3">
                  <div class="d-flex flex-wrap align-items-center gap-2">
                    <span class="small approval-label d-inline-flex align-items-center gap-1">
                      <MdIcon name="approved" :size="14" />Approved by:
                    </span>
                    <span
                      v-if="!pullRequest.approvals_known && approvalErrors[pullRequest.number]"
                      class="small text-muted"
                    >
                      Approvals unavailable
                    </span>
                    <span
                      v-else-if="!pullRequest.approvals_known && pullRequest.approvals.length === 0"
                      class="small text-muted"
                    >
                      Resolving approvals...
                    </span>
                    <span v-else-if="pullRequest.approvals.length === 0" class="small text-muted">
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
