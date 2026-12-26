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
const reviewAction = ref<'approve' | 'comment' | 'reject'>('comment')
const reviewComment = ref('')
const reviewModalOpen = ref(false)
const reviewModalError = ref('')
const reviewBusy = ref('')
const reviewNotice = ref('')
const reviewCommentInput = ref<HTMLTextAreaElement | null>(null)
const filesContainer = ref<HTMLElement | null>(null)
let largeDiffObserver: IntersectionObserver | null = null

const reviewedCount = computed(
  () => detail.value?.files.filter((file) => file.reviewed).length ?? 0,
)

const reviewSubmitDisabled = computed(
  () =>
    reviewBusy.value !== '' ||
    (reviewAction.value !== 'approve' && reviewComment.value.trim() === ''),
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
        const file = detail.value?.files.find((item) => item.path === path)
        if (path && file && !file.reviewed && next[path] !== true) {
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
      // Approved files start folded; small unapproved files expand immediately.
      nextExpanded[file.path] = !file.reviewed && !isLargeDiff(file)
    }
    expanded.value = nextExpanded
  } catch (caught) {
    error.value = errorMessage(caught instanceof Error ? caught : String(caught))
  } finally {
    loading.value = false
  }
  await observeLargeDiffs()
}

function onReviewModalKeydown(event: KeyboardEvent): void {
  if (!reviewModalOpen.value || event.key !== 'Escape') {
    return
  }
  event.preventDefault()
  attemptCloseReviewModal()
}

watch(() => [props.repositoryId, props.number], load)
onMounted(() => {
  window.addEventListener('keydown', onReviewModalKeydown)
  void load()
})
onBeforeUnmount(() => {
  disconnectLargeDiffObserver()
  window.removeEventListener('keydown', onReviewModalKeydown)
})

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

async function openReviewModal(action: 'approve' | 'comment' | 'reject'): Promise<void> {
  reviewAction.value = action
  reviewComment.value = ''
  reviewModalError.value = ''
  reviewModalOpen.value = true
  await nextTick()
  reviewCommentInput.value?.focus()
}

function attemptCloseReviewModal(): void {
  if (reviewBusy.value !== '') {
    return
  }
  if (reviewComment.value !== '') {
    // A draft comment must not be lost by backdrop click or Escape.
    return
  }
  reviewModalOpen.value = false
  reviewModalError.value = ''
}

function closeReviewModal(): void {
  if (reviewBusy.value !== '') {
    return
  }
  reviewModalOpen.value = false
  reviewComment.value = ''
  reviewModalError.value = ''
}

async function submitReviewAction(): Promise<void> {
  const action = reviewAction.value
  const comment = reviewComment.value.trim()
  reviewModalError.value = ''
  reviewNotice.value = ''
  if (action !== 'approve' && !comment) {
    reviewModalError.value = `A comment is required to ${action} this pull request.`
    return
  }
  reviewBusy.value = action
  try {
    await api.submitPullRequestReviewAction(props.repositoryId, props.number, action, comment)
    reviewModalOpen.value = false
    reviewComment.value = ''
    reviewNotice.value =
      action === 'approve'
        ? 'Review approved.'
        : action === 'comment'
          ? 'Comment submitted.'
          : 'Review rejected.'
  } catch (caught) {
    reviewModalError.value = errorMessage(caught instanceof Error ? caught : String(caught))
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
            aria-expanded="false"
          >
            <MdIcon name="actions" :size="16" class="me-1" />Actions
          </button>
          <ul class="dropdown-menu dropdown-menu-end" aria-labelledby="pr-actions-toggle">
            <li>
              <button type="button" class="dropdown-item" @click="openReviewModal('approve')">
                Approve
              </button>
            </li>
            <li>
              <button type="button" class="dropdown-item" @click="openReviewModal('comment')">
                Comment
              </button>
            </li>
            <li>
              <button type="button" class="dropdown-item" @click="openReviewModal('reject')">
                Reject
              </button>
            </li>
          </ul>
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
          :data-large-diff="!file.reviewed && isLargeDiff(file) ? 'true' : undefined"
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

    <Teleport to="body">
      <div
        v-if="reviewModalOpen"
        class="review-modal-backdrop"
        role="presentation"
        @click.self="attemptCloseReviewModal"
      >
        <div
          class="review-modal"
          role="dialog"
          aria-modal="true"
          aria-labelledby="review-modal-title"
        >
          <div class="d-flex align-items-center justify-content-between p-3 border-bottom">
            <h2 id="review-modal-title" class="h4 mb-0">Finish your review</h2>
            <button
              type="button"
              class="btn-close"
              aria-label="Close"
              :disabled="reviewBusy !== ''"
              @click="closeReviewModal"
            ></button>
          </div>
          <div class="review-modal-body">
            <label for="review-modal-comment" class="form-label">Leave a comment</label>
            <textarea
              id="review-modal-comment"
              ref="reviewCommentInput"
              v-model="reviewComment"
              class="form-control review-modal-comment"
              rows="8"
              placeholder="Leave a comment"
              :disabled="reviewBusy !== ''"
            ></textarea>
            <div class="mt-3">
              <div class="form-check mb-2">
                <input
                  id="review-modal-action-comment"
                  v-model="reviewAction"
                  class="form-check-input"
                  type="radio"
                  value="comment"
                  :disabled="reviewBusy !== ''"
                />
                <label class="form-check-label" for="review-modal-action-comment">
                  <span class="fw-semibold">Comment</span>
                  <span class="d-block small text-muted">
                    Submit general feedback without explicit approval.
                  </span>
                </label>
              </div>
              <div class="form-check mb-2">
                <input
                  id="review-modal-action-approve"
                  v-model="reviewAction"
                  class="form-check-input"
                  type="radio"
                  value="approve"
                  :disabled="reviewBusy !== ''"
                />
                <label class="form-check-label" for="review-modal-action-approve">
                  <span class="fw-semibold">Approve</span>
                  <span class="d-block small text-muted">
                    Submit feedback and approve merging these changes.
                  </span>
                </label>
              </div>
              <div class="form-check">
                <input
                  id="review-modal-action-reject"
                  v-model="reviewAction"
                  class="form-check-input"
                  type="radio"
                  value="reject"
                  :disabled="reviewBusy !== ''"
                />
                <label class="form-check-label" for="review-modal-action-reject">
                  <span class="fw-semibold">Reject</span>
                  <span class="d-block small text-muted">
                    Submit feedback that must be addressed before merging.
                  </span>
                </label>
              </div>
            </div>
            <div v-if="reviewModalError" class="alert alert-danger py-2 small mt-3 mb-0">
              {{ reviewModalError }}
            </div>
          </div>
          <div class="d-flex justify-content-end gap-2 p-3 border-top">
            <button
              type="button"
              class="btn btn-outline-secondary"
              :disabled="reviewBusy !== ''"
              @click="closeReviewModal"
            >
              Cancel
            </button>
            <button
              type="button"
              class="btn btn-primary"
              :disabled="reviewSubmitDisabled"
              @click="submitReviewAction"
            >
              {{ reviewBusy !== '' ? 'Submitting...' : 'Submit review' }}
            </button>
          </div>
        </div>
      </div>
    </Teleport>
  </div>
</template>
