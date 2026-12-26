<!-- SPDX-License-Identifier: MPL-2.0 -->
<script setup lang="ts">
import { onMounted, onUnmounted, ref, defineAsyncComponent } from 'vue'
import { api, errorMessage } from '../api'
import { formatDateTime } from '../datetime'
import { navigate } from '../router'
const DiffBlock = defineAsyncComponent(() => import('../components/DiffBlock.vue'))
import FormError from '../components/FormError.vue'
import MdIcon from '../components/MdIcon.vue'
import type { WorkflowApprovalView } from '../types'

const approvals = ref<WorkflowApprovalView[]>([])
const loading = ref(true)
const error = ref('')
const notice = ref('')
const busyId = ref('')
let refreshTimer: number | undefined

async function load(showSpinner = false): Promise<void> {
  if (showSpinner) {
    loading.value = true
  }
  try {
    approvals.value = await api.workflowApprovals()
    error.value = ''
  } catch (caught) {
    error.value = errorMessage(caught instanceof Error ? caught : String(caught))
  } finally {
    loading.value = false
  }
}

async function decide(item: WorkflowApprovalView, decision: 'approve' | 'refuse'): Promise<void> {
  if (
    decision === 'refuse' &&
    !window.confirm(`Refuse "${item.approval.title}" and stop this workflow target?`)
  ) {
    return
  }
  busyId.value = item.approval.id
  error.value = ''
  notice.value = ''
  try {
    await api.decideWorkflowApproval(item.approval.id, decision)
    notice.value =
      decision === 'approve'
        ? `Approved "${item.approval.title}"; the workflow resumed.`
        : `Refused "${item.approval.title}"; the workflow stopped.`
    await load()
  } catch (caught) {
    error.value = errorMessage(caught instanceof Error ? caught : String(caught))
  } finally {
    busyId.value = ''
  }
}

function verdictClass(verdict: string | null): string {
  if (verdict === 'clean') {
    return 'text-bg-success'
  }
  if (verdict === 'with findings') {
    return 'text-bg-danger'
  }
  return 'text-bg-secondary'
}

onMounted(() => {
  void load(true)
  refreshTimer = window.setInterval(() => {
    if (!busyId.value) {
      void load()
    }
  }, 5000)
})

onUnmounted(() => {
  if (refreshTimer !== undefined) {
    window.clearInterval(refreshTimer)
  }
})
</script>

<template>
  <div class="d-flex align-items-center justify-content-between mb-3">
    <h1 class="h3 mb-0 d-flex align-items-center gap-2">
      <MdIcon name="approvals" :size="24" />Waiting approvals
    </h1>
    <button class="btn btn-sm btn-outline-secondary" :disabled="loading" @click="load(true)">
      <MdIcon name="refresh" :size="14" class="me-1" />Refresh
    </button>
  </div>

  <FormError :message="error" />
  <div v-if="notice" class="alert alert-success small py-2" role="status">{{ notice }}</div>

  <div v-if="loading" class="text-muted">Loading approvals...</div>
  <div v-else-if="approvals.length === 0" class="card repo-card">
    <div class="card-body text-center text-muted py-5">
      No workflows are waiting for approval.
    </div>
  </div>

  <article v-for="item in approvals" :key="item.approval.id" class="card repo-card mb-4">
    <div class="card-header bg-transparent d-flex flex-wrap align-items-center gap-2">
      <strong>{{ item.workflow_name }}</strong>
      <span class="text-muted small">{{ item.repository_path }}</span>
      <span class="badge text-bg-light">{{ item.provider }}</span>
      <span class="ms-auto small text-muted">{{ formatDateTime(item.approval.created_at) }}</span>
    </div>
    <div class="card-body">
      <h2 class="h5">{{ item.approval.title }}</h2>
      <p v-if="item.approval.description" class="text-muted mb-3">{{ item.approval.description }}</p>

      <div v-if="item.approval.verdict || item.approval.note" class="d-flex flex-wrap align-items-center gap-2 mb-3">
        <span v-if="item.approval.verdict" class="badge" :class="verdictClass(item.approval.verdict)">
          AI review: {{ item.approval.verdict }}
        </span>
        <span v-if="item.approval.note" class="small text-muted">{{ item.approval.note }}</span>
      </div>

      <div v-if="item.approval.review" class="mb-3">
        <h3 class="h6">AI review</h3>
        <pre class="small bg-body-tertiary border rounded p-3 mb-0 workflow-output">{{ item.approval.review }}</pre>
      </div>

      <div>
        <h3 class="h6">Diff</h3>
        <DiffBlock v-if="item.approval.diff" :diff="item.approval.diff" />
        <p v-else class="text-muted small mb-0">No diff provided.</p>
      </div>
    </div>
    <div class="card-footer bg-transparent d-flex flex-wrap gap-2">
      <button
        class="btn btn-sm btn-success"
        :disabled="busyId === item.approval.id"
        @click="decide(item, 'approve')"
      >
        <MdIcon name="approved" :size="14" class="me-1" />Approve and continue
      </button>
      <button
        class="btn btn-sm btn-outline-danger"
        :disabled="busyId === item.approval.id"
        @click="decide(item, 'refuse')"
      >
        <MdIcon name="close" :size="14" class="me-1" />Refuse and stop
      </button>
      <button class="btn btn-sm btn-outline-secondary ms-auto" @click="navigate('/workflows')">
        View workflow runs
      </button>
    </div>
  </article>
</template>
