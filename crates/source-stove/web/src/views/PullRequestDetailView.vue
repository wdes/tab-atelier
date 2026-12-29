<!-- SPDX-License-Identifier: MPL-2.0 -->
<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { api, errorMessage } from '../api'
import { formatDateTime } from '../datetime'
import AsyncDiffBlock from '../components/asyncDiffBlock'
const DiffBlock = AsyncDiffBlock
import BackButton from '../components/BackButton.vue'
import FormError from '../components/FormError.vue'
import LabelEditor from '../components/LabelEditor.vue'
import LiveUpdateToast from '../components/LiveUpdateToast.vue'
import MdIcon from '../components/MdIcon.vue'
import MilestoneEditor from '../components/MilestoneEditor.vue'
import ReviewThread from '../components/ReviewThread.vue'
import SavedIndicator from '../components/SavedIndicator.vue'
import SourceCodeBlock from '../components/SourceCodeBlock.vue'
import TitleEditor from '../components/TitleEditor.vue'
import { onRealtimeUpdate, type RealtimeUpdate } from '../realtime'
import { navigate, repositoryItemsPath } from '../router'
import type {
  InternalReviewBudgetUsage,
  InternalReviewView,
  LabelItem,
  PromptBudget,
  PullRequestDetailView,
  PullRequestFileView,
  PullRequestThread,
  ReviewPrompt,
} from '../types'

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
const reviewSaved = ref(false)
const reviewSaving = computed(() => reviewBusy.value !== '')
const assignSelf = ref(false)
const labelEditorOpen = ref(false)
const labelSaveError = ref('')
const labelSaving = ref(false)
const labelSaveSuccess = ref(false)
const milestoneEditorOpen = ref(false)
const milestoneSaveError = ref('')
const milestoneSaving = ref(false)
const milestoneSaveSuccess = ref(false)
const titleError = ref('')
const reviewPrompts = ref<ReviewPrompt[]>([])
const selectedReviewPromptId = ref('')
const internalReviews = ref<InternalReviewView[]>([])
const internalReviewBusy = ref(false)
const internalReviewError = ref('')
const internalReviewNow = ref(Date.now())
let internalReviewTimer: number | undefined
const reviewCommentInput = ref<HTMLTextAreaElement | null>(null)
const filesContainer = ref<HTMLElement | null>(null)
let largeDiffObserver: IntersectionObserver | null = null
const pendingUpdate = ref<RealtimeUpdate | null>(null)
let stopRealtimeUpdates: (() => void) | null = null

type ImageViewMode = 'preview' | 'source'
type FileViewMode = 'diff' | 'context' | 'document' | 'source'

interface FileViewData {
  loading: boolean
  error: string
  html: string
  source: string
  truncated: boolean
  lineCount: number
}

const EMPTY_FILE_VIEW: FileViewData = {
  loading: true,
  error: '',
  html: '',
  source: '',
  truncated: false,
  lineCount: 0,
}

interface ImageSide {
  key: string
  label: string
  path: string
  sha: string
  url: string
}

const IMAGE_EXTENSIONS: ReadonlySet<string> = new Set([
  'svg',
  'png',
  'apng',
  'jpg',
  'jpeg',
  'jpe',
  'jfif',
  'gif',
  'webp',
  'bmp',
  'ico',
  'cur',
  'avif',
  'jxl',
  'jpxl',
  'jpx',
  'jp2',
  'j2k',
  'j2c',
  'tif',
  'tiff',
  'heic',
  'heif',
  'psd',
  'xbm',
  'pbm',
  'pgm',
  'ppm',
  'xpm',
  'qoi',
  'exr',
  'tga',
])

const imageViewModes = ref<Record<string, ImageViewMode>>({})
const imageErrors = ref<Record<string, boolean>>({})
const imageAttempts = ref<Record<string, number>>({})
const fileViewModes = ref<Record<string, FileViewMode>>({})
const fileViews = ref<Record<string, FileViewData>>({})

const selectedReviewPrompt = computed(
  () => reviewPrompts.value.find((prompt) => prompt.id === selectedReviewPromptId.value) ?? null,
)

const selectedReviewPromptBudgets = computed(() =>
  (selectedReviewPrompt.value?.budgets ?? [])
    .map((budget) => formatPromptBudget(budget))
    .join(' | '),
)

function formatPromptBudget(budget: PromptBudget): string {
  return `${budget.currency} ${(budget.max_micros / 1_000_000).toFixed(2)}`
}

const internalReviewRunning = computed(() =>
  internalReviews.value.some(
    (review) => review.status === 'running' || review.status === 'waiting',
  ),
)

const reviewedCount = computed(
  () => detail.value?.files.filter((file) => file.reviewed).length ?? 0,
)

const isOwnPullRequest = computed(() => {
  const author = detail.value?.author
  const viewer = detail.value?.viewer
  if (!author || !viewer) {
    return false
  }
  const authorName = (author.username || author.name || '').toLowerCase()
  const viewerName = (viewer.username || viewer.name || '').toLowerCase()
  return authorName !== '' && authorName === viewerName
})

const reviewRestrictedReason = computed(() => {
  const current = detail.value
  if (!current) {
    return ''
  }
  if (current.repository.provider === 'gitea' && current.state !== 'open') {
    return 'Gitea only accepts comment reviews on a closed or merged pull request.'
  }
  if (current.repository.provider === 'github' && isOwnPullRequest.value) {
    return 'GitHub does not allow approving or requesting changes on your own pull request.'
  }
  return ''
})

const reviewRestrictedToComments = computed(() => reviewRestrictedReason.value !== '')

const reviewSubmitDisabled = computed(
  () =>
    reviewBusy.value !== '' ||
    (reviewRestrictedToComments.value && reviewAction.value !== 'comment') ||
    (reviewAction.value !== 'approve' && reviewComment.value.trim() === ''),
)

const reviewSubmitLabel = computed(() => {
  if (reviewBusy.value !== '') {
    return 'Submitting...'
  }
  if (reviewAction.value === 'approve') {
    return 'Submit Approval'
  }
  if (reviewAction.value === 'reject') {
    return 'Submit Rejection'
  }
  return 'Submit Comment'
})

const viewerAlreadyAssigned = computed(() => {
  const viewer = detail.value?.viewer
  if (!viewer || !viewer.username) {
    return false
  }
  const username = viewer.username.toLowerCase()
  return (detail.value?.assignees ?? []).some(
    (assignee) => assignee.username.toLowerCase() === username,
  )
})

const assignSelfDisabled = computed(() => reviewBusy.value !== '' || viewerAlreadyAssigned.value)

function isLargeDiff(file: PullRequestFileView): boolean {
  return file.additions + file.deletions > LARGE_DIFF_LINE_THRESHOLD
}

function fileExtension(path: string): string {
  const name = path.slice(path.lastIndexOf('/') + 1)
  const dot = name.lastIndexOf('.')
  return dot >= 0 ? name.slice(dot + 1).toLowerCase() : ''
}

function isImageFile(file: PullRequestFileView): boolean {
  return IMAGE_EXTENSIONS.has(fileExtension(file.path))
}

function isSvgFile(file: PullRequestFileView): boolean {
  return fileExtension(file.path) === 'svg'
}

function imageMode(file: PullRequestFileView): ImageViewMode {
  return imageViewModes.value[file.path] ?? 'preview'
}

function setImageView(file: PullRequestFileView, mode: ImageViewMode): void {
  imageViewModes.value = { ...imageViewModes.value, [file.path]: mode }
}

function pullRequestImageUrl(path: string, gitRef: string): string {
  const query = new URLSearchParams({ path, git_ref: gitRef })
  return `/api/repositories/${encodeURIComponent(props.repositoryId)}/pull-requests/${props.number}/image?${query.toString()}`
}

function isMarkdownFile(path: string): boolean {
  const extension = fileExtension(path)
  return extension === 'md' || extension === 'markdown'
}

function canRenderMarkdownDiff(file: PullRequestFileView): boolean {
  return (
    isMarkdownFile(file.path) &&
    (file.old_path === null || file.old_path === undefined || isMarkdownFile(file.old_path))
  )
}

function showTextModeToolbar(file: PullRequestFileView): boolean {
  return !isImageFile(file) && !file.binary
}

function fileMode(file: PullRequestFileView): FileViewMode {
  const explicit = fileViewModes.value[file.path]
  if (explicit !== undefined) {
    return explicit
  }
  if (showTextModeToolbar(file) && file.diff.trim() === '') {
    return isMarkdownFile(file.path) ? 'document' : 'source'
  }
  return 'diff'
}

function fileViewKey(file: PullRequestFileView, mode: FileViewMode): string {
  return `${file.path}:${file.content_hash}:${mode}`
}

function fileView(file: PullRequestFileView, mode: FileViewMode): FileViewData {
  return fileViews.value[fileViewKey(file, mode)] ?? EMPTY_FILE_VIEW
}

function setFileViewData(
  file: PullRequestFileView,
  mode: FileViewMode,
  patch: Partial<FileViewData>,
): void {
  const key = fileViewKey(file, mode)
  fileViews.value = {
    ...fileViews.value,
    [key]: { ...(fileViews.value[key] ?? EMPTY_FILE_VIEW), ...patch },
  }
}

function setFileMode(file: PullRequestFileView, mode: FileViewMode): void {
  fileViewModes.value = { ...fileViewModes.value, [file.path]: mode }
  if (mode !== 'diff') {
    void loadFileView(file, mode)
  }
}

async function loadFileView(file: PullRequestFileView, mode: FileViewMode): Promise<void> {
  if (mode === 'diff' || !detail.value) {
    return
  }
  const key = fileViewKey(file, mode)
  const cached = fileViews.value[key]
  if (cached && !cached.error) {
    return
  }
  const removed = file.status === 'removed' || file.status === 'deleted'
  const added = file.status === 'added'
  const baseSha = detail.value.base_sha
  const headSha = detail.value.head_sha
  const gitRef = removed ? baseSha : headSha
  const needsOld = mode === 'context' && !added
  const needsNew = mode === 'context' && !removed
  if (
    (mode === 'context' && ((needsOld && baseSha === '') || (needsNew && headSha === ''))) ||
    (mode !== 'context' && gitRef === '')
  ) {
    setFileViewData(file, mode, {
      loading: false,
      error: 'No commit reference is available for this file version.',
    })
    return
  }
  setFileViewData(file, mode, { loading: true, error: '' })
  try {
    if (mode === 'source') {
      const response = await api.pullRequestFileText(
        props.repositoryId,
        props.number,
        file.path,
        gitRef,
      )
      setFileViewData(file, mode, {
        loading: false,
        source: response.content,
        truncated: response.truncated,
        lineCount: response.line_count,
      })
      return
    }
    if (mode === 'context') {
      const response = await api.renderPullRequestFile(props.repositoryId, props.number, {
        path: file.path,
        git_ref: gitRef,
        mode,
        old_path: needsOld ? (file.old_path ?? file.path) : null,
        old_git_ref: needsOld ? baseSha : null,
        new_path: needsNew ? file.path : null,
        new_git_ref: needsNew ? headSha : null,
      })
      setFileViewData(file, mode, {
        loading: false,
        html: response.html,
        lineCount: response.line_count,
      })
      return
    }
    const response = await api.renderPullRequestFile(props.repositoryId, props.number, {
      path: file.path,
      git_ref: gitRef,
      mode,
    })
    setFileViewData(file, mode, {
      loading: false,
      html: response.html,
      lineCount: response.line_count,
    })
  } catch (caught) {
    setFileViewData(file, mode, {
      loading: false,
      error: errorMessage(caught instanceof Error ? caught : String(caught)),
    })
  }
}

function imageSides(file: PullRequestFileView): ImageSide[] {
  const sides: ImageSide[] = []
  const baseSha = detail.value?.base_sha ?? ''
  const headSha = detail.value?.head_sha ?? ''
  if (file.status === 'unchanged') {
    const sha = headSha === '' ? baseSha : headSha
    return [
      {
        key: `current:${file.path}:${sha}`,
        label: 'Current',
        path: file.path,
        sha,
        url: sha === '' ? '' : pullRequestImageUrl(file.path, sha),
      },
    ]
  }
  const deleted = file.status === 'deleted' || file.status === 'removed'
  if (file.status !== 'added') {
    const oldPath = file.old_path ?? file.path
    sides.push({
      key: `old:${oldPath}:${baseSha}`,
      label: 'Before',
      path: oldPath,
      sha: baseSha,
      url: baseSha === '' ? '' : pullRequestImageUrl(oldPath, baseSha),
    })
  }
  if (!deleted) {
    sides.push({
      key: `new:${file.path}:${headSha}`,
      label: 'After',
      path: file.path,
      sha: headSha,
      url: headSha === '' ? '' : pullRequestImageUrl(file.path, headSha),
    })
  }
  return sides
}

function markImageError(key: string): void {
  imageErrors.value = { ...imageErrors.value, [key]: true }
}

function retryImage(key: string): void {
  const nextErrors = { ...imageErrors.value }
  delete nextErrors[key]
  imageErrors.value = nextErrors
  imageAttempts.value = { ...imageAttempts.value, [key]: (imageAttempts.value[key] ?? 0) + 1 }
}

function clearImageErrors(file: PullRequestFileView): void {
  const nextErrors = { ...imageErrors.value }
  let changed = false
  for (const side of imageSides(file)) {
    if (nextErrors[side.key]) {
      delete nextErrors[side.key]
      changed = true
    }
  }
  if (changed) {
    imageErrors.value = nextErrors
  }
}

function threadsForFile(file: PullRequestFileView): PullRequestThread[] {
  return (detail.value?.threads ?? []).filter(
    (thread) =>
      thread.path === file.path ||
      (file.old_path !== null && file.old_path !== undefined && thread.path === file.old_path),
  )
}

function fileCommentStats(file: PullRequestFileView): { comments: number; unresolved: number } {
  const threads = threadsForFile(file)
  return {
    comments: threads.reduce((total, thread) => total + thread.comments.length, 0),
    unresolved: threads.filter((thread) => !thread.resolved).length,
  }
}

const orphanThreads = computed(() => {
  const files = detail.value?.files ?? []
  return (detail.value?.threads ?? []).filter(
    (thread) =>
      !files.some(
        (file) =>
          thread.path === file.path ||
          (file.old_path !== null && file.old_path !== undefined && thread.path === file.old_path),
      ),
  )
})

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
  reviewSaved.value = false
  labelEditorOpen.value = false
  labelSaveError.value = ''
  labelSaving.value = false
  labelSaveSuccess.value = false
  milestoneEditorOpen.value = false
  milestoneSaveError.value = ''
  milestoneSaving.value = false
  milestoneSaveSuccess.value = false
  titleError.value = ''
  internalReviewError.value = ''
  stopInternalReviewPolling()
  internalReviews.value = []
  imageViewModes.value = {}
  imageErrors.value = {}
  imageAttempts.value = {}
  fileViewModes.value = {}
  fileViews.value = {}
  disconnectLargeDiffObserver()
  try {
    const result = await api.repositoryPullRequest(props.repositoryId, props.number)
    detail.value = result
    const nextExpanded: Record<string, boolean> = {}
    for (const file of result.files) {
      nextExpanded[file.path] = !isLargeDiff(file)
    }
    expanded.value = nextExpanded
    for (const file of result.files) {
      if (isImageFile(file) || file.binary) {
        continue
      }
      const mode = fileMode(file)
      if (mode !== 'diff') {
        void loadFileView(file, mode)
      }
    }
  } catch (caught) {
    error.value = errorMessage(caught instanceof Error ? caught : String(caught))
  } finally {
    loading.value = false
  }
  await observeLargeDiffs()
  void loadReviewPrompts()
  void loadInternalReviews()
}

function stopInternalReviewPolling(): void {
  if (internalReviewTimer !== undefined) {
    window.clearInterval(internalReviewTimer)
    internalReviewTimer = undefined
  }
}

function startInternalReviewPolling(): void {
  stopInternalReviewPolling()
  if (!internalReviewRunning.value) {
    return
  }
  internalReviewTimer = window.setInterval(() => {
    void loadInternalReviews()
  }, 1000)
}

async function loadReviewPrompts(): Promise<void> {
  try {
    const response = await api.reviewPrompts()
    reviewPrompts.value = response.prompts
    if (!reviewPrompts.value.some((prompt) => prompt.id === selectedReviewPromptId.value)) {
      selectedReviewPromptId.value = reviewPrompts.value[0]?.id ?? ''
    }
  } catch {
    reviewPrompts.value = []
  }
}

async function loadInternalReviews(): Promise<void> {
  internalReviewNow.value = Date.now()
  try {
    const response = await api.pullRequestInternalReviews(props.repositoryId, props.number)
    internalReviews.value = response.reviews
    scrollInternalReviewLogs()
  } catch {
    // Keep the last known reviews when polling fails transiently.
  }
  if (internalReviewRunning.value) {
    if (internalReviewTimer === undefined) {
      startInternalReviewPolling()
    }
  } else {
    stopInternalReviewPolling()
  }
}

async function requestInternalReview(): Promise<void> {
  if (!selectedReviewPromptId.value) {
    return
  }
  internalReviewError.value = ''
  internalReviewBusy.value = true
  try {
    await api.startPullRequestInternalReview(
      props.repositoryId,
      props.number,
      selectedReviewPromptId.value,
    )
    await loadInternalReviews()
    startInternalReviewPolling()
  } catch (caught) {
    internalReviewError.value = errorMessage(caught instanceof Error ? caught : String(caught))
  } finally {
    internalReviewBusy.value = false
  }
}

function internalReviewElapsed(review: InternalReviewView): string {
  const seconds = Math.max(
    0,
    Math.floor((internalReviewNow.value - review.created_at * 1000) / 1000),
  )
  if (seconds < 60) {
    return `${seconds}s`
  }
  return `${Math.floor(seconds / 60)}m ${seconds % 60}s`
}

const INTERNAL_LOG_TAGS: Record<string, string> = {
  request: 'REQ',
  response: 'HTTP',
  sse: 'SSE',
  tool: 'TOOL',
  tool_result: 'TOOL',
  retry: 'RETRY',
  answer: 'DONE',
  usage: 'USAGE',
  cost: 'COST',
  clone: 'GIT',
  info: 'INFO',
  error: 'ERR',
  heartbeat: '..',
  log: 'LOG',
  preparing: 'RUN',
  reviewing: 'RUN',
  coverage: 'RUN',
  finishing: 'RUN',
  finished: 'DONE',
}

function internalReviewLog(review: InternalReviewView): string {
  const lines = review.progress?.lines ?? []
  if (lines.length > 0) {
    return lines
      .map((line) => {
        const time = new Date(line.at * 1000).toLocaleTimeString('en-GB', { hour12: false })
        const tag = INTERNAL_LOG_TAGS[line.kind] ?? line.kind.toUpperCase()
        return `${time} [${tag}] ${line.message}`
      })
      .join('\n')
  }
  return review.progress?.message ?? ''
}

function scrollInternalReviewLogs(): void {
  void nextTick(() => {
    document.querySelectorAll<HTMLTextAreaElement>('.internal-review-log').forEach((element) => {
      element.scrollTop = element.scrollHeight
    })
  })
}

function formatTokenCount(value: number | undefined): string {
  return (value ?? 0).toLocaleString('en-US')
}

function formatBudgetUsage(entry: InternalReviewBudgetUsage): string {
  const currency = entry.currency.toUpperCase()
  const prefix = currency === 'USD' ? '$' : `${entry.currency} `
  const spent = (entry.spent_micros / 1_000_000).toFixed(4)
  const max = (entry.max_micros / 1_000_000).toFixed(2)
  return `${prefix}${spent} used out of ${prefix}${max} total budget`
}

function internalReviewStatusClass(status: string): string {
  if (status === 'success') {
    return 'text-bg-success'
  }
  if (status === 'failed' || status === 'refused') {
    return 'text-bg-danger'
  }
  if (status === 'partial') {
    return 'text-bg-warning'
  }
  if (status === 'skipped') {
    return 'text-bg-secondary'
  }
  return 'text-bg-info'
}

async function refreshDetailFromProvider(): Promise<void> {
  const result = await api.repositoryPullRequest(props.repositoryId, props.number)
  detail.value = result
  const nextExpanded: Record<string, boolean> = { ...expanded.value }
  for (const file of result.files) {
    if (nextExpanded[file.path] === undefined) {
      nextExpanded[file.path] = !isLargeDiff(file)
    }
  }
  expanded.value = nextExpanded
  await observeLargeDiffs()
}

function onReviewModalKeydown(event: KeyboardEvent): void {
  if (!reviewModalOpen.value || event.key !== 'Escape') {
    return
  }
  event.preventDefault()
  attemptCloseReviewModal()
}

function setLabelEditorOpen(open: boolean): void {
  if (open) {
    labelSaveError.value = ''
    labelSaveSuccess.value = false
  }
  labelEditorOpen.value = open
}

async function applyLabels(names: string[]): Promise<void> {
  if (!detail.value) {
    return
  }
  const previous = detail.value.labels
  const metadata = new Map<string, LabelItem>()
  for (const label of [...detail.value.available_labels, ...previous]) {
    if (!metadata.has(label.name)) {
      metadata.set(label.name, label)
    }
  }
  detail.value.labels = names.map(
    (name) =>
      metadata.get(name) ?? {
        name,
        color: null,
        description: null,
      },
  )
  labelSaveError.value = ''
  labelSaving.value = true
  labelSaveSuccess.value = false
  let saved = false
  try {
    const response = await api.setPullRequestLabels(
      props.repositoryId,
      props.number,
      names,
    )
    saved = true
    if (detail.value) {
      detail.value.labels = response.labels
    }
    await refreshDetailFromProvider()
    labelSaveSuccess.value = true
  } catch (caught) {
    if (!saved && detail.value) {
      detail.value.labels = previous
    }
    labelSaveError.value = errorMessage(caught instanceof Error ? caught : String(caught))
  } finally {
    labelSaving.value = false
  }
}

function setMilestoneEditorOpen(open: boolean): void {
  if (open) {
    milestoneSaveError.value = ''
    milestoneSaveSuccess.value = false
  }
  milestoneEditorOpen.value = open
}

async function applyMilestone(milestoneId: number | null): Promise<void> {
  if (!detail.value) {
    return
  }
  const previous = detail.value.milestone ?? null
  const optimistic =
    milestoneId === null
      ? null
      : (detail.value.available_milestones.find(
          (milestone) => milestone.id === milestoneId,
        ) ?? null)
  detail.value.milestone = optimistic
  milestoneSaveError.value = ''
  milestoneSaving.value = true
  milestoneSaveSuccess.value = false
  let saved = false
  try {
    const response = await api.setPullRequestMilestone(
      props.repositoryId,
      props.number,
      milestoneId,
    )
    saved = true
    if (detail.value) {
      detail.value.milestone = response.milestone ?? null
    }
    await refreshDetailFromProvider()
    milestoneSaveSuccess.value = true
  } catch (caught) {
    if (!saved && detail.value) {
      detail.value.milestone = previous
    }
    milestoneSaveError.value = errorMessage(caught instanceof Error ? caught : String(caught))
  } finally {
    milestoneSaving.value = false
  }
}

async function applyTitle(title: string): Promise<void> {
  if (!detail.value) {
    return
  }
  const previous = detail.value.title
  detail.value.title = title
  titleError.value = ''
  let saved = false
  try {
    const response = await api.setPullRequestTitle(props.repositoryId, props.number, title)
    saved = true
    if (detail.value) {
      detail.value.title = response.title
    }
    await refreshDetailFromProvider()
  } catch (caught) {
    if (!saved && detail.value) {
      detail.value.title = previous
    }
    titleError.value = errorMessage(caught instanceof Error ? caught : String(caught))
  }
}

function onPageKeydown(event: KeyboardEvent): void {
  if (event.defaultPrevented || event.ctrlKey || event.metaKey || event.altKey) {
    return
  }
  const key = event.key.toLowerCase()
  if (
    (key !== 'l' && key !== 'm') ||
    reviewModalOpen.value ||
    labelEditorOpen.value ||
    milestoneEditorOpen.value ||
    !detail.value
  ) {
    return
  }
  const target = event.target
  if (
    target instanceof HTMLElement &&
    (target.isContentEditable ||
      target instanceof HTMLInputElement ||
      target instanceof HTMLTextAreaElement ||
      target instanceof HTMLSelectElement)
  ) {
    return
  }
  event.preventDefault()
  if (key === 'l') {
    setLabelEditorOpen(true)
  } else {
    setMilestoneEditorOpen(true)
  }
}

async function refreshFromToast(): Promise<void> {
  pendingUpdate.value = null
  await load()
}

function onRouteChange(): void {
  pendingUpdate.value = null
  void load()
}

watch(() => [props.repositoryId, props.number], onRouteChange)
onMounted(() => {
  window.addEventListener('keydown', onReviewModalKeydown)
  window.addEventListener('keydown', onPageKeydown)
  stopRealtimeUpdates = onRealtimeUpdate((update) => {
    if (update.repositoryId !== props.repositoryId || update.eventKind !== 'pull_request') {
      return
    }
    pendingUpdate.value = update
  })
  void load()
})
onBeforeUnmount(() => {
  disconnectLargeDiffObserver()
  stopInternalReviewPolling()
  stopRealtimeUpdates?.()
  stopRealtimeUpdates = null
  window.removeEventListener('keydown', onReviewModalKeydown)
  window.removeEventListener('keydown', onPageKeydown)
})

function toggleExpanded(file: PullRequestFileView): void {
  const nextOpen = !expanded.value[file.path]
  if (nextOpen) {
    clearImageErrors(file)
  }
  expanded.value = { ...expanded.value, [file.path]: nextOpen }
}

function onFileNameClick(file: PullRequestFileView, event: MouseEvent): void {
  if (file.changed_since_review) {
    event.preventDefault()
    toggleExpanded(file)
    return
  }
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
  reviewAction.value = reviewRestrictedToComments.value && action !== 'comment' ? 'comment' : action
  reviewComment.value = ''
  reviewModalError.value = ''
  reviewSaved.value = false
  assignSelf.value = false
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
  reviewSaved.value = false
  if (reviewRestrictedToComments.value && action !== 'comment') {
    reviewModalError.value = reviewRestrictedReason.value
    return
  }
  if (action !== 'approve' && !comment) {
    reviewModalError.value = `A comment is required to ${action} this pull request.`
    return
  }
  reviewBusy.value = action
  try {
    await api.submitPullRequestReviewAction(
      props.repositoryId,
      props.number,
      action,
      comment,
      assignSelf.value && !viewerAlreadyAssigned.value,
    )
    reviewModalOpen.value = false
    reviewComment.value = ''
    await refreshDetailFromProvider()
    reviewSaved.value = true
  } catch (caught) {
    const message = errorMessage(caught instanceof Error ? caught : String(caught))
    if (reviewModalOpen.value) {
      reviewModalError.value = message
    } else {
      error.value = message
    }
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

function reviewStateLabel(state: string | null | undefined): string {
  const value = (state ?? '').toLowerCase()
  if (value === 'approved') {
    return 'Approved'
  }
  if (value.includes('change') || value.includes('reject')) {
    return 'Changes requested'
  }
  if (value === 'commented') {
    return 'Commented'
  }
  if (value === 'pending') {
    return 'Pending'
  }
  return state && state.length > 0 ? state : 'Review'
}

function reviewStateClass(state: string | null | undefined): string {
  const value = (state ?? '').toLowerCase()
  if (value === 'approved') {
    return 'text-bg-success'
  }
  if (value.includes('change') || value.includes('reject')) {
    return 'text-bg-danger'
  }
  return 'text-bg-secondary'
}
</script>

<template>
  <div>
    <div class="d-flex flex-wrap align-items-center justify-content-between gap-2 mb-4">
      <div class="d-flex align-items-center gap-3">
        <BackButton :fallback="repositoryItemsPath(props.repositoryId, 'pull-requests')" />
        <div>
          <TitleEditor
            heading
            :title="detail ? detail.title : `Pull request #${props.number}`"
            :editable="Boolean(detail)"
            @save="applyTitle"
          >
            <template #leading>
              <MdIcon name="pullRequest" :size="24" />
            </template>
          </TitleEditor>
          <div
            v-if="detail"
            class="d-flex flex-wrap align-items-center gap-1 mb-2"
          >
            <LabelEditor
              :labels="detail.labels"
              :available-labels="detail.available_labels"
              :open="labelEditorOpen"
              :trigger-title="labelEditorOpen ? 'Close label editor' : 'Edit labels (L)'"
              @update:open="setLabelEditorOpen"
              @save="applyLabels"
            />
            <MilestoneEditor
              class="ms-2"
              :milestone="detail.milestone"
              :available-milestones="detail.available_milestones"
              :open="milestoneEditorOpen"
              :trigger-title="
                milestoneEditorOpen ? 'Close milestone editor' : 'Edit milestone (M)'
              "
              @update:open="setMilestoneEditorOpen"
              @save="applyMilestone"
            />
            <SavedIndicator
              :saving="labelSaving"
              :saved="labelSaveSuccess"
              title="Labels saved"
              saving-title="Saving labels..."
            />
            <SavedIndicator
              :saving="milestoneSaving"
              :saved="milestoneSaveSuccess"
              title="Milestone saved"
              saving-title="Saving milestone..."
            />
          </div>
          <div v-if="labelSaveError" class="alert alert-danger small py-1 px-2 mb-2">
            {{ labelSaveError }}
          </div>
          <div v-if="milestoneSaveError" class="alert alert-danger small py-1 px-2 mb-2">
            {{ milestoneSaveError }}
          </div>
          <div v-if="titleError" class="alert alert-danger small py-1 px-2 mb-2">
            {{ titleError }}
          </div>
          <div v-if="detail" class="small text-muted d-flex flex-wrap align-items-center gap-2">
            <span class="repo-path">{{ detail.repository.path }}</span>
            <span class="badge text-bg-dark">{{ detail.repository.provider_name }}</span>
            <span
              class="badge"
              :class="
                detail.state === 'open'
                  ? 'text-bg-success'
                  : detail.state === 'merged'
                    ? 'text-bg-merged'
                    : 'text-bg-secondary'
              "
            >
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
      <div v-if="detail" class="d-flex flex-wrap align-items-center gap-2 ms-auto">
        <SavedIndicator
          :saving="reviewSaving"
          :saved="reviewSaved"
          title="Review published"
          saving-title="Publishing review..."
          saved-label="Published"
          saving-label="Publishing..."
        />
        <a
          class="btn btn-outline-dark"
          :href="detail.web_url"
          target="_blank"
          rel="noopener noreferrer"
        >
          <MdIcon name="openNew" :size="16" class="me-1" />Open on provider
        </a>
        <button
          type="button"
          class="btn btn-primary"
          @click="openReviewModal('comment')"
        >
          Leave a review
        </button>
      </div>
    </div>

    <FormError :message="error" />
    <div v-if="loading" class="text-center py-5 text-muted">Loading pull request...</div>

    <template v-else-if="detail">
      <div class="d-flex flex-wrap align-items-center gap-2 mb-3">
        <span class="badge text-bg-light">{{ detail.total_count }} file(s)</span>
        <span class="badge text-bg-success">{{ reviewedCount }} approved</span>
        <span class="small text-muted">
          Each approval is stored with the file diff hash; changing the file resets its approval.
        </span>
      </div>

      <section class="card repo-card mb-3">
        <div class="card-header bg-transparent d-flex flex-wrap align-items-center gap-2">
          <strong>Internal review</strong>
          <span class="badge text-bg-secondary">Internal only</span>
          <span class="small text-muted ms-auto">Never posted to the provider</span>
        </div>
        <div class="card-body">
          <div class="d-flex flex-wrap align-items-end gap-2 mb-2">
            <div class="flex-grow-1 internal-review-prompt-select">
              <label class="form-label small mb-1" for="internal-review-prompt">Review prompt</label>
              <select
                id="internal-review-prompt"
                v-model="selectedReviewPromptId"
                class="form-select form-select-sm"
                :disabled="!reviewPrompts.length || internalReviewRunning"
              >
                <option v-if="!reviewPrompts.length" value="">No review prompts configured</option>
                <option v-for="prompt in reviewPrompts" :key="prompt.id" :value="prompt.id">
                  {{ prompt.name }}
                </option>
              </select>
            </div>
            <button
              type="button"
              class="btn btn-primary btn-sm"
              :disabled="internalReviewBusy || internalReviewRunning || !selectedReviewPromptId"
              @click="requestInternalReview"
            >
              <span
                v-if="internalReviewBusy"
                class="spinner-border spinner-border-sm me-1"
                aria-hidden="true"
              ></span>
              {{ internalReviewBusy ? 'Starting...' : 'Request internal review' }}
            </button>
          </div>
          <p v-if="selectedReviewPrompt" class="small text-muted mb-2">
            {{ selectedReviewPrompt.description }}
            <span v-if="selectedReviewPromptBudgets" class="d-block">
              Maximum budget: {{ selectedReviewPromptBudgets }}
            </span>
          </p>
          <p v-if="!reviewPrompts.length && !internalReviewBusy" class="small text-muted mb-2">
            No review prompts configured.
            <button type="button" class="btn btn-link btn-sm p-0" @click="navigate('/settings')">
              Add prompts in Settings
            </button>
          </p>
          <FormError :message="internalReviewError" />
          <div v-if="internalReviews.length > 0" class="d-flex flex-column mt-2">
            <template v-for="(review, reviewIndex) in internalReviews" :key="review.run_id">
              <hr
                v-if="reviewIndex > 0"
                class="internal-review-separator"
                aria-hidden="true"
              />
              <article class="internal-review border rounded p-2">
                <div class="d-flex flex-wrap align-items-center gap-2 mb-1">
                  <strong class="small">{{ review.prompt_name }}</strong>
                  <span class="small text-muted">
                    Run {{ internalReviews.length - reviewIndex }}
                  </span>
                  <span class="badge" :class="internalReviewStatusClass(review.target_status ?? review.status)">
                    {{ review.target_status ?? review.status }}
                  </span>
                  <span
                    v-if="review.target_status === 'success'"
                    class="badge"
                    :class="
                      review.verdict === 'approve'
                        ? 'text-bg-success'
                        : review.verdict === 'request changes'
                          ? 'text-bg-danger'
                          : 'text-bg-secondary'
                    "
                  >
                    {{ review.verdict }}
                  </span>
                  <span class="small text-muted ms-auto">
                    {{ formatDateTime(review.created_at) }}
                  </span>
                </div>
                <div class="small text-muted mb-1">
                  Input {{ formatTokenCount(review.input_tokens) }} tokens
                  | Output {{ formatTokenCount(review.output_tokens) }} tokens
                  <span
                    v-if="review.cache_read_tokens || review.cache_write_tokens"
                    class="ms-1"
                  >
                    (cache read {{ formatTokenCount(review.cache_read_tokens) }},
                    cache write {{ formatTokenCount(review.cache_write_tokens) }})
                  </span>
                </div>
                <div v-if="review.budget_usage.length > 0" class="small text-muted mb-1">
                  Budget:
                  <span v-for="(usage, index) in review.budget_usage" :key="usage.currency">
                    {{ index > 0 ? '; ' : '' }}{{ formatBudgetUsage(usage) }}
                  </span>
                </div>
              <div v-if="review.status === 'running' || review.status === 'waiting'">
                <div class="d-flex align-items-center gap-2 small text-muted mb-1">
                  <span class="spinner-border spinner-border-sm" aria-hidden="true"></span>
                  <span class="flex-grow-1">
                    {{ review.progress?.message ?? review.summary }}
                  </span>
                  <span>{{ internalReviewElapsed(review) }}</span>
                </div>
                <div class="progress mb-2" style="height: 0.6rem" role="progressbar">
                  <div
                    class="progress-bar progress-bar-striped progress-bar-animated"
                    :style="{ width: `${review.progress?.percent ?? 3}%` }"
                  ></div>
                </div>
                <textarea
                  class="internal-review-log"
                  readonly
                  rows="14"
                  spellcheck="false"
                  aria-label="Catbus agent activity log"
                  :value="internalReviewLog(review)"
                ></textarea>
              </div>
              <template v-else>
                <div
                  v-if="review.review_html"
                  class="markdown-body internal-review-body"
                  v-html="review.review_html"
                ></div>
                <p v-else-if="review.note" class="small text-muted mb-0">{{ review.note }}</p>
                <p v-else class="small text-muted mb-0">{{ review.summary }}</p>
                <details
                  v-if="(review.progress?.lines?.length ?? 0) > 0"
                  class="mt-2"
                  :open="review.target_status === 'failed' || review.target_status === 'refused'"
                >
                  <summary class="small text-muted">Catbus agent log</summary>
                  <textarea
                    class="internal-review-log mt-1"
                    readonly
                    rows="10"
                    spellcheck="false"
                    aria-label="Catbus agent activity log"
                    :value="internalReviewLog(review)"
                  ></textarea>
                </details>
              </template>
              </article>
            </template>
          </div>
        </div>
      </section>

      <section v-if="detail.description_html" class="card repo-card mb-3">
        <div class="card-header bg-transparent">
          <strong>Description</strong>
        </div>
        <div class="card-body">
          <div class="markdown-body" v-html="detail.description_html"></div>
        </div>
      </section>

      <section v-if="detail.comments.length > 0" class="card repo-card mb-3">
        <div class="card-header bg-transparent d-flex align-items-center gap-2">
          <strong>Conversation</strong>
          <span class="badge text-bg-light">{{ detail.comments.length }}</span>
        </div>
        <div class="card-body d-flex flex-column">
          <template
            v-for="(comment, commentIndex) in detail.comments"
            :key="`${comment.kind}-${comment.id}`"
          >
            <hr v-if="commentIndex > 0" class="comment-separator" aria-hidden="true" />
            <article
              class="pr-comment"
              :class="{
                'pr-comment-reply':
                  comment.reply_to_id !== null && comment.reply_to_id !== undefined,
              }"
            >
              <div class="d-flex flex-wrap align-items-center gap-2 mb-1 small">
                <strong>{{ comment.author?.name || comment.author?.username || 'Unknown' }}</strong>
                <span v-if="comment.author?.username" class="text-muted">@{{ comment.author.username }}</span>
                <span
                  v-if="comment.kind === 'review'"
                  class="badge"
                  :class="reviewStateClass(comment.state)"
                >
                  {{ reviewStateLabel(comment.state) }}
                </span>
                <span v-if="comment.created_at" class="text-muted">
                  {{ formatDateTime(comment.created_at) }}
                </span>
                <a
                  v-if="comment.web_url"
                  :href="comment.web_url"
                  target="_blank"
                  rel="noopener noreferrer"
                  class="ms-auto small"
                >
                  Open
                </a>
              </div>
              <div class="markdown-body" v-html="comment.body_html"></div>
            </article>
          </template>
        </div>
      </section>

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
          <span
            v-if="fileCommentStats(file).comments > 0"
            class="badge"
            :class="fileCommentStats(file).unresolved > 0 ? 'text-bg-warning' : 'text-bg-secondary'"
          >
            comments: {{ fileCommentStats(file).comments }}, unresolved:
            {{ fileCommentStats(file).unresolved }}
          </span>
          <button
            v-if="file.changed_since_review"
            type="button"
            class="badge text-bg-warning border-0"
            @click="toggleExpanded(file)"
          >
            Changed since approval
          </button>
        </div>
          <div v-if="expanded[file.path]" class="card-body">
            <div v-if="file.changed_since_review" class="alert alert-warning small py-2">
              This file changed since it was approved; tick the box again to approve the new diff.
            </div>
            <div v-if="isImageFile(file)" class="image-diff">
              <div v-if="isSvgFile(file)" class="d-flex align-items-center gap-2 mb-2">
                <div class="btn-group btn-group-sm" role="group" aria-label="SVG view">
                  <button
                    type="button"
                    class="btn"
                    :class="imageMode(file) === 'preview' ? 'btn-primary' : 'btn-outline-secondary'"
                    :aria-pressed="imageMode(file) === 'preview'"
                    @click="setImageView(file, 'preview')"
                  >
                    Preview
                  </button>
                  <button
                    type="button"
                    class="btn"
                    :class="imageMode(file) === 'source' ? 'btn-primary' : 'btn-outline-secondary'"
                    :aria-pressed="imageMode(file) === 'source'"
                    @click="setImageView(file, 'source')"
                  >
                    Source
                  </button>
                </div>
              </div>
              <div v-if="isSvgFile(file) && imageMode(file) === 'source'">
                <p v-if="file.binary" class="text-muted small mb-0">
                  No text source was provided for this SVG.
                </p>
                <DiffBlock
                  v-else
                  :diff="file.diff"
                  :path="file.path"
                  :threads="threadsForFile(file)"
                  :new-file="file.status === 'added'"
                />
              </div>
              <template v-else>
                <div class="image-diff-sides">
                  <figure v-for="side in imageSides(file)" :key="side.key" class="image-diff-side mb-0">
                    <figcaption class="small text-muted mb-1">
                      {{ side.label }} <code>{{ side.path }}</code>
                    </figcaption>
                    <p v-if="!side.sha" class="text-muted small mb-0">
                      No commit reference is available for this side.
                    </p>
                    <template v-else>
                      <a
                        v-if="!imageErrors[side.key]"
                        :href="side.url"
                        target="_blank"
                        rel="noopener noreferrer"
                        class="image-diff-link"
                        :aria-label="`Open ${side.label} image`"
                      >
                        <img
                          :key="`${side.key}:${imageAttempts[side.key] ?? 0}`"
                          :src="side.url"
                          :alt="`${side.label} image for ${side.path}`"
                          class="image-diff-preview"
                          @error="markImageError(side.key)"
                        />
                      </a>
                      <div v-else class="d-flex flex-wrap align-items-center gap-2">
                        <p class="text-danger small mb-0">
                          Could not load this image from the provider.
                        </p>
                        <button
                          type="button"
                          class="btn btn-outline-secondary btn-sm"
                          @click="retryImage(side.key)"
                        >
                          Retry
                        </button>
                      </div>
                    </template>
                  </figure>
                </div>
                <div
                  v-if="threadsForFile(file).length > 0"
                  class="d-flex flex-column gap-2 mt-3"
                >
                  <ReviewThread
                    v-for="thread in threadsForFile(file)"
                    :key="`image-${thread.id}`"
                    :thread="thread"
                  />
                </div>
              </template>
            </div>
            <template v-else>
              <div
                v-if="showTextModeToolbar(file)"
                class="d-flex flex-wrap align-items-center gap-2 mb-2"
              >
                <div class="btn-group btn-group-sm" role="group" aria-label="File view">
                  <button
                    v-if="file.diff.trim() !== ''"
                    type="button"
                    class="btn"
                    :class="fileMode(file) === 'diff' ? 'btn-primary' : 'btn-outline-secondary'"
                    :aria-pressed="fileMode(file) === 'diff'"
                    @click="setFileMode(file, 'diff')"
                  >
                    Diff
                  </button>
                  <button
                    v-if="canRenderMarkdownDiff(file)"
                    type="button"
                    class="btn"
                    :class="fileMode(file) === 'context' ? 'btn-primary' : 'btn-outline-secondary'"
                    :aria-pressed="fileMode(file) === 'context'"
                    title="Rendered diff between the before and after versions"
                    @click="setFileMode(file, 'context')"
                  >
                    Rendered diff
                  </button>
                  <button
                    v-if="isMarkdownFile(file.path)"
                    type="button"
                    class="btn"
                    :class="fileMode(file) === 'document' ? 'btn-primary' : 'btn-outline-secondary'"
                    :aria-pressed="fileMode(file) === 'document'"
                    title="Full final document rendered as Markdown"
                    @click="setFileMode(file, 'document')"
                  >
                    Rendered document
                  </button>
                  <button
                    type="button"
                    class="btn"
                    :class="fileMode(file) === 'source' ? 'btn-primary' : 'btn-outline-secondary'"
                    :aria-pressed="fileMode(file) === 'source'"
                    @click="setFileMode(file, 'source')"
                  >
                    Source
                  </button>
                </div>
                <span v-if="fileView(file, fileMode(file)).lineCount > 0" class="small text-muted">
                  {{ fileView(file, fileMode(file)).lineCount }} lines
                </span>
              </div>

              <template v-if="fileMode(file) === 'source'">
                <div v-if="fileView(file, 'source').loading" class="text-muted small py-2">
                  <span class="spinner-border spinner-border-sm me-1" aria-hidden="true"></span>
                  Loading source...
                </div>
                <div
                  v-else-if="fileView(file, 'source').error"
                  class="alert alert-danger small py-2"
                >
                  {{ fileView(file, 'source').error }}
                </div>
                <template v-else>
                  <div
                    v-if="fileView(file, 'source').truncated"
                    class="alert alert-warning small py-2"
                  >
                    Source truncated at 500,000 characters.
                  </div>
                  <SourceCodeBlock
                    :source="fileView(file, 'source').source"
                    :path="file.path"
                  />
                </template>
              </template>

              <template v-else-if="fileMode(file) === 'context' || fileMode(file) === 'document'">
                <div v-if="fileView(file, fileMode(file)).loading" class="text-muted small py-2">
                  <span class="spinner-border spinner-border-sm me-1" aria-hidden="true"></span>
                  Rendering {{ fileMode(file) === 'context' ? 'diff' : 'document' }}...
                </div>
                <div
                  v-else-if="fileView(file, fileMode(file)).error"
                  class="alert alert-danger small py-2"
                >
                  {{ fileView(file, fileMode(file)).error }}
                </div>
                <div
                  v-else
                  class="markdown-body pr-file-rendered"
                  v-html="fileView(file, fileMode(file)).html"
                ></div>
              </template>

              <template v-else-if="file.binary || file.diff.trim() === ''">
                <p class="text-muted small mb-0">
                  No text diff was provided for this file (binary, rename-only or too large).
                </p>
              </template>

              <DiffBlock
                v-else
                :diff="file.diff"
                :path="file.path"
                :threads="threadsForFile(file)"
                :new-file="file.status === 'added'"
              />

              <div
                v-if="fileMode(file) !== 'diff' && threadsForFile(file).length > 0"
                class="d-flex flex-column gap-2 mt-3"
              >
                <ReviewThread
                  v-for="thread in threadsForFile(file)"
                  :key="`view-${file.path}-${thread.id}`"
                  :thread="thread"
                />
              </div>
            </template>
          </div>
        </article>
      </div>
      <section v-if="orphanThreads.length > 0" class="card repo-card mb-3">
        <div class="card-header bg-transparent d-flex align-items-center gap-2">
          <strong>Other review threads</strong>
          <span class="badge text-bg-light">{{ orphanThreads.length }}</span>
        </div>
        <div class="card-body d-flex flex-column gap-3">
          <ReviewThread
            v-for="thread in orphanThreads"
            :key="`orphan-${thread.id}`"
            :thread="thread"
          />
        </div>
      </section>
      <div class="d-flex justify-content-end mt-3">
        <button type="button" class="btn btn-primary" @click="openReviewModal('comment')">
          Leave review
        </button>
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
            <div class="form-check mt-3">
              <input
                id="review-modal-assign-self"
                v-model="assignSelf"
                class="form-check-input"
                type="checkbox"
                :disabled="assignSelfDisabled"
              />
              <label class="form-check-label" for="review-modal-assign-self">Assign myself</label>
              <div v-if="viewerAlreadyAssigned" class="form-text">
                You are already assigned to this pull request.
              </div>
            </div>
            <div class="mt-3">
              <div v-if="reviewRestrictedToComments" class="alert alert-warning py-2 small">
                {{ reviewRestrictedReason }}
              </div>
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
                  :disabled="reviewBusy !== '' || reviewRestrictedToComments"
                />
                <label class="form-check-label" for="review-modal-action-approve">
                  <span class="fw-semibold text-success">Approve</span>
                  <span class="d-block small text-success">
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
                  :disabled="reviewBusy !== '' || reviewRestrictedToComments"
                />
                <label class="form-check-label" for="review-modal-action-reject">
                  <span class="fw-semibold text-danger">Reject</span>
                  <span class="d-block small text-danger">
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
              {{ reviewSubmitLabel }}
            </button>
          </div>
        </div>
      </div>
    </Teleport>
    <LiveUpdateToast
      :update="pendingUpdate"
      :busy="loading"
      @refresh="refreshFromToast"
      @dismiss="pendingUpdate = null"
    />
  </div>
</template>
