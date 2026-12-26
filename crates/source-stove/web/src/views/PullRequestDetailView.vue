<!-- SPDX-License-Identifier: MPL-2.0 -->
<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch, defineAsyncComponent } from 'vue'
import { api, errorMessage } from '../api'
import { formatDateTime } from '../datetime'
const DiffBlock = defineAsyncComponent(() => import('../components/DiffBlock.vue'))
import BackButton from '../components/BackButton.vue'
import FormError from '../components/FormError.vue'
import MdIcon from '../components/MdIcon.vue'
import { repositoryItemsPath } from '../router'
import type { PullRequestDetailView, PullRequestFileView } from '../types'

const props = defineProps<{
  repositoryId: string
  number: number
}>()

const LARGE_DIFF_LINE_THRESHOLD = 500

const loading = ref(true)
const error = ref('')
const detail = ref<PullRequestDetailView | null>(null)
const expanded = ref<Record<string, boolean>>({})
const busy = ref<Record<string, boolean>>({})
const reviewText = ref({ approve: '', comment: '', reject: '' })
const reviewBusy = ref('')
const reviewNotice = ref('')
const filesContainer = ref<HTMLElement | null>(null)
let largeDiffObserver: IntersectionObserver | null = null

const reviewedCount = computed(
  () => detail.value?.files.filter((file) => file.reviewed).length ?? 0,
)

function isLargeDiff(file: PullRequestFileView): boolean {
  return file.additions + file.deletions > LARGE_DIFF_LINE_THRESHOLD
}

function disconnectLargeDiffObserver(): void {
  if (largeDiffObserver !== null) {
    largeDiffObserver.disconnect()
    largeDiffObserver = null
  }
}

async function observeLargeDiffs(): Promise<void> {
  disconnectLargeDiffObserver()
  await nextTick()
  const container = filesContainer.value
  if (!container) {
    return
  }
  const cards = Array.from(container.querySelectorAll<HTMLElement>('[data-large-diff="true"]'))
  if (cards.length === 0) {
    return
  }
  if (typeof IntersectionObserver === 'undefined') {
    const next = { ...expanded.value }
    for (const card of cards) {
      const path = card.dataset.filePath
      if (path) {
        next[path] = true
      }
    }
    expanded.value = next
    return
  }
  largeDiffObserver = new IntersectionObserver(
    (entries) => {
      const next = { ...expanded.value }
      let changed = false
      for (const entry of entries) {
        if (!entry.isIntersecting) {
          continue
        }
        const target = entry.target as HTMLElement
        const path = target.dataset.filePath
        if (path && next[path] !== true) {
          next[path] = true
          changed = true
        }
        largeDiffObserver?.unobserve(entry.target)
      }
      if (changed) {
        expanded.value = next
      }
    },
    { root: null, rootMargin: '400px 0px', threshold: 0 },
  )
  for (const card of cards) {
    largeDiffObserver.observe(card)
  }
}

async function load(): Promise<void> {
  loading.value = true
  error.value = ''
  disconnectLargeDiffObserver()
  try {
    const result = await api.repositoryPullRequest(props.repositoryId, props.number)
    detail.value = result
    const nextExpanded: Record<string, boolean> = {}
    for (const file of result.files) {
      nextExpanded[file.path] = !isLargeDiff(file)
    }
    expanded.value = nextExpanded
  } catch (caught) {
    error.value = errorMessage(caught instanceof Error ? caught : String(caught))
  } finally {
    loading.value = false
  }
  await observeLargeDiffs()
}

watch(() => [props.repositoryId, props.number], load)
onMounted(load)
onBeforeUnmount(disconnectLargeDiffObserver)

function toggleExpanded(file: PullRequestFileView): void {
  expanded.value = { ...expanded.value, [file.path]: !expanded.value[file.path] }
}

function onFileNameClick(file: PullRequestFileView, event: MouseEvent): void {
  if (!file.reviewed) {
    // Let the native label-for activation tick the checkbox once.
    return
  }
  // Approval is one-way from the file-name link: once approved it only folds.
  // Unticking the checkbox itself is the sole way to unapprove.
  event.preventDefault()
  toggleExpanded(file)
}

async function toggleReviewed(file: PullRequestFileView, event: Event): Promise<void> {
  const target = event.target
  if (!(target instanceof HTMLInputElement)) {
    return
  }
  const checked = target.checked
  const previous = file.reviewed
  file.reviewed = checked
  busy.value = { ...busy.value, [file.path]: true }
  error.value = ''
  try {
    const response = await api.setPullRequestFileReview(
      props.repositoryId,
      props.number,
      file.path,
      file.content_hash,
      checked,
    )
    file.reviewed = response.reviewed
    file.changed_since_review = response.changed_since_review
    if (response.reviewed) {
      expanded.value = { ...expanded.value, [file.path]: false }
    }
  } catch (caught) {
    file.reviewed = previous
    target.checked = previous
    error.value = errorMessage(caught instanceof Error ? caught : String(caught))
  } finally {
    const next = { ...busy.value }
    delete next[file.path]
    busy.value = next
  }
}

async function submitReviewAction(action: 'approve' | 'comment' | 'reject'): Promise<void> {
  error.value = ''
  reviewNotice.value = ''
  const comment = reviewText.value[action].trim()
  if (action !== 'approve' && !comment) {
    error.value = `A comment is required to ${action} this pull request.`
    return
  }
  reviewBusy.value = action
  try {
    await api.submitPullRequestReviewAction(props.repositoryId, props.number, action, comment)
    reviewText.value[action] = ''
    reviewNotice.value =
      action === 'approve'
        ? 'Review approved.'
        : action === 'comment'
          ? 'Comment submitted.'
          : 'Review rejected.'
  } catch (caught) {
    error.value = errorMessage(caught instanceof Error ? caught : String(caught))
  } finally {
    reviewBusy.value = ''
  }
}

function statusClass(status: string): string {
  switch (status) {
    case 'added':
      return 'text-bg-success'
    case 'deleted':
      return 'text-bg-danger'
    case 'renamed':
      return 'text-bg-info'
    default:
      return 'text-bg-secondary'
  }
}

function fileTitle(file: PullRequestFileView): string {
  return file.old_path && file.old_path !== file.path
    ? `${file.old_path} -> ${file.path}`
    : file.path
}
</script>

<template>
  <div>
    <div class="d-flex flex-wrap align-items-center justify-content-between gap-2 mb-4">
      <div class="d-flex align-items-center gap-3">
        <BackButton :fallback="repositoryItemsPath(props.repositoryId, 'pull-requests')" />
        <div>
          <h1 class="h2 mb-1 d-flex align-items-center gap-2">
            <MdIcon name="pullRequest" :size="24" />
            {{ detail ? detail.title : `Pull request #${props.number}` }}
          </h1>
          <div v-if="detail" class="small text-muted d-flex flex-wrap align-items-center gap-2">
            <span class="repo-path">{{ detail.repository.path }}</span>
            <span class="badge text-bg-dark">{{ detail.repository.provider_name }}</span>
            <span class="badge" :class="detail.state === 'open' ? 'text-bg-success' : 'text-bg-secondary'">
              {{ detail.state }}
            </span>
            <span v-if="detail.draft" class="badge text-bg-secondary">Draft</span>
            <span>#{{ detail.number }}</span>
            <span>{{ detail.source_branch }} -> {{ detail.target_branch }}</span>
            <span v-if="detail.author">by {{ detail.author.name || detail.author.username }}</span>
            <span v-if="detail.created_at">{{ formatDateTime(detail.created_at) }}</span>
          </div>
        </div>
      </div>
      <div v-if="detail" class="d-flex flex-wrap align-items-center gap-2">
        <div class="dropdown">
          <button
            id="pr-actions-toggle"
            class="btn btn-primary dropdown-toggle"
            type="button"
            data-bs-toggle="dropdown"
            data-bs-auto-close="outside"
            aria-expanded="false"
          >
            <MdIcon name="actions" :size="16" class="me-1" />Actions
          </button>
          <div
            class="dropdown-menu dropdown-menu-end review-actions-menu p-3"
            aria-labelledby="pr-actions-toggle"
          >
            <div class="mb-3">
              <label class="form-label small fw-semibold" for="review-action-approve">Approve</label>
              <textarea
                id="review-action-approve"
                v-model="reviewText.approve"
                class="form-control form-control-sm"
                rows="2"
                placeholder="Approval comment (optional)"
                :disabled="reviewBusy !== ''"
              ></textarea>
              <button
                type="button"
                class="btn btn-sm btn-success mt-2 w-100"
                :disabled="reviewBusy !== ''"
                @click="submitReviewAction('approve')"
              >
                {{ reviewBusy === 'approve' ? 'Approving...' : 'Approve' }}
              </button>
            </div>
            <div class="mb-3">
              <label class="form-label small fw-semibold" for="review-action-comment">Comment</label>
              <textarea
                id="review-action-comment"
                v-model="reviewText.comment"
                class="form-control form-control-sm"
                rows="2"
                placeholder="Comment (required)"
                :disabled="reviewBusy !== ''"
              ></textarea>
              <button
                type="button"
                class="btn btn-sm btn-outline-primary mt-2 w-100"
                :disabled="reviewBusy !== ''"
                @click="submitReviewAction('comment')"
              >
                {{ reviewBusy === 'comment' ? 'Sending...' : 'Comment' }}
              </button>
            </div>
            <div>
              <label class="form-label small fw-semibold" for="review-action-reject">Reject</label>
              <textarea
                id="review-action-reject"
                v-model="reviewText.reject"
                class="form-control form-control-sm"
                rows="2"
                placeholder="Rejection reason (required)"
                :disabled="reviewBusy !== ''"
              ></textarea>
              <button
                type="button"
                class="btn btn-sm btn-danger mt-2 w-100"
                :disabled="reviewBusy !== ''"
                @click="submitReviewAction('reject')"
              >
                {{ reviewBusy === 'reject' ? 'Rejecting...' : 'Reject' }}
              </button>
            </div>
          </div>
        </div>
        <a
          class="btn btn-outline-dark"
          :href="detail.web_url"
          target="_blank"
          rel="noopener noreferrer"
        >
          <MdIcon name="openNew" :size="16" class="me-1" />Open on provider
        </a>
      </div>
    </div>

    <FormError :message="error" />
    <div v-if="reviewNotice" class="alert alert-success py-2 small">{{ reviewNotice }}</div>
    <div v-if="loading" class="text-center py-5 text-muted">Loading pull request...</div>

    <template v-else-if="detail">
      <div class="d-flex flex-wrap align-items-center gap-2 mb-3">
        <span class="badge text-bg-light">{{ detail.total_count }} file(s)</span>
        <span class="badge text-bg-success">{{ reviewedCount }} approved</span>
        <span class="small text-muted">
          Each approval is stored with the file diff hash; changing the file resets its approval.
        </span>
      </div>

      <div ref="filesContainer">
        <div v-if="detail.files.length === 0" class="card repo-card">
          <div class="card-body text-center text-muted py-5">No changed files.</div>
        </div>

        <article
          v-for="(file, fileIndex) in detail.files"
          :key="file.path"
          class="card repo-card mb-2"
          :data-large-diff="isLargeDiff(file) ? 'true' : undefined"
          :data-file-path="file.path"
        >
        <div class="card-header bg-transparent d-flex flex-wrap align-items-center gap-2">
          <input
            :id="`review-file-${fileIndex}`"
            class="form-check-input m-0"
            type="checkbox"
            :checked="file.reviewed"
            :disabled="busy[file.path] === true"
            :aria-label="`Approve ${file.path}`"
            @change="toggleReviewed(file, $event)"
          />
          <button
            type="button"
            class="btn btn-link p-1 text-start text-decoration-none file-toggle"
            :aria-label="expanded[file.path] ? 'Collapse diff' : 'Expand diff'"
            @click="toggleExpanded(file)"
          >
            <MdIcon :name="expanded[file.path] ? 'expandLess' : 'expandMore'" :size="16" />
          </button>
          <label
            :for="`review-file-${fileIndex}`"
            class="flex-grow-1 mb-0 file-name-label"
            @click="onFileNameClick(file, $event)"
          >
            <code>{{ fileTitle(file) }}</code>
          </label>
          <span class="badge" :class="statusClass(file.status)">{{ file.status }}</span>
          <span class="small text-success">+{{ file.additions }}</span>
          <span class="small text-danger">-{{ file.deletions }}</span>
          <span v-if="file.reviewed" class="badge text-bg-success">
            <MdIcon name="approved" :size="12" class="me-1" />Approved
          </span>
          <span v-if="file.changed_since_review" class="badge text-bg-warning">
            Changed since approval
          </span>
        </div>
          <div v-if="expanded[file.path]" class="card-body">
            <div v-if="file.changed_since_review" class="alert alert-warning small py-2">
              This file changed since it was approved; tick the box again to approve the new diff.
            </div>
            <p v-if="file.binary" class="text-muted small mb-0">
              No text diff was provided for this file (binary, rename-only or too large).
            </p>
            <DiffBlock v-else :diff="file.diff" :path="file.path" />
          </div>
        </article>
      </div>
    </template>
  </div>
</template>
