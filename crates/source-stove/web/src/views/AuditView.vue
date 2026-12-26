<!-- SPDX-License-Identifier: MPL-2.0 -->
<script setup lang="ts">
import { onMounted, ref } from 'vue'
import { api, errorMessage } from '../api'
import MdIcon from '../components/MdIcon.vue'
import { formatDateTime } from '../datetime'
import type { AuditEntry, WorkerInfo } from '../types'

const entries = ref<AuditEntry[]>([])
const workers = ref<WorkerInfo[]>([])
const loading = ref(true)
const error = ref('')

async function load(): Promise<void> {
  loading.value = true
  error.value = ''
  try {
    const [list, workerList] = await Promise.all([api.audit(), api.workers()])
    entries.value = [...list]
      .sort((left, right) => right.last_action_at - left.last_action_at)
      .slice(0, 100)
    workers.value = workerList
  } catch (caught) {
    error.value = errorMessage(caught instanceof Error ? caught : String(caught))
  } finally {
    loading.value = false
  }
}

onMounted(load)
</script>

<template>
  <div>
    <div class="d-flex flex-wrap align-items-center justify-content-between gap-2 mb-4">
      <div>
        <h1 class="h2 mb-1"><MdIcon name="audit" :size="24" class="me-1" />Audit log</h1>
        <p class="text-muted mb-0">
          Last 100 outbound provider HTTP requests, sorted by last action sent at.
        </p>
      </div>
      <button class="btn btn-outline-secondary" @click="load">
        <MdIcon name="refresh" :size="16" class="me-1" />Refresh
      </button>
    </div>

    <div v-if="error" class="alert alert-danger">{{ error }}</div>
    <div v-if="loading" class="text-center py-5 text-muted">Loading...</div>

    <div v-if="!loading" class="card repo-card mb-4">
      <div class="card-header bg-transparent fw-semibold">
        Workflow workers
        <span class="badge text-bg-light ms-1">{{ workers.length }}</span>
      </div>
      <div class="card-body">
        <div v-if="workers.length === 0" class="text-muted small">No workers connected.</div>
        <div v-else class="table-responsive">
          <table class="table table-sm align-middle mb-0">
            <thead>
              <tr>
                <th>Worker</th>
                <th>Status</th>
                <th>Last seen at</th>
              </tr>
            </thead>
            <tbody>
              <tr v-for="worker in workers" :key="worker.id">
                <td>
                  <span class="fw-semibold">{{ worker.name }}</span>
                  <code class="small ms-2">{{ worker.id }}</code>
                </td>
                <td>
                  <span
                    class="badge"
                    :class="worker.status === 'idle' ? 'text-bg-success' : 'text-bg-info'"
                  >
                    {{ worker.status }}
                  </span>
                </td>
                <td class="text-nowrap small">{{ formatDateTime(worker.last_seen_at) }}</td>
              </tr>
            </tbody>
          </table>
        </div>
      </div>
    </div>

    <div v-if="!loading && entries.length === 0" class="card repo-card">
      <div class="card-body text-center py-5 text-muted">No audit entries yet.</div>
    </div>

    <div v-if="!loading && entries.length > 0" class="card repo-card">
      <div class="table-responsive">
        <table class="table table-sm align-middle mb-0">
          <thead>
            <tr>
              <th>Last action sent at</th>
              <th>Actor</th>
              <th>Provider</th>
              <th>Route</th>
              <th>Status</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="entry in entries" :key="entry.id">
              <td class="text-nowrap small">{{ formatDateTime(entry.last_action_at) }}</td>
              <td class="text-nowrap">
                <span
                  class="badge"
                  :class="entry.actor.kind === 'automation' ? 'text-bg-info' : 'text-bg-warning'"
                >
                  {{ entry.actor.kind === 'automation' ? 'Automation' : 'End user' }}
                </span>
                <span v-if="entry.actor.user_id" class="small ms-1">
                  {{ entry.actor.user_id }}
                </span>
              </td>
              <td>
                <span class="badge text-bg-dark">{{ entry.provider }}</span>
              </td>
              <td>
                <code class="repo-path">{{ entry.route }}</code>
                <div v-if="entry.error" class="small text-danger mt-1">{{ entry.error }}</div>
              </td>
              <td class="text-nowrap">
                <span
                  class="badge"
                  :class="entry.outcome === 'ok' ? 'text-bg-success' : 'text-bg-danger'"
                >
                  {{ entry.status ?? 'network' }} {{ entry.outcome }}
                </span>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
    </div>
  </div>
</template>
