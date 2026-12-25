<!-- SPDX-License-Identifier: MPL-2.0 -->
<script setup lang="ts">
import { onMounted, ref } from 'vue'
import { api, errorMessage } from '../api'
import FormError from '../components/FormError.vue'
import MdIcon from '../components/MdIcon.vue'
import { formatDateTime, getTimeZone, setTimeZone } from '../datetime'

const timezone = ref(getTimeZone())
const loading = ref(true)
const saving = ref(false)
const error = ref('')
const notice = ref('')
const zones = (() => {
  try {
    const intl = Intl as unknown as { supportedValuesOf?: (key: string) => string[] }
    if (typeof intl.supportedValuesOf === 'function') {
      return intl.supportedValuesOf('timeZone')
    }
  } catch {
    // Fall through to an empty datalist; the input still accepts any IANA zone.
  }
  return []
})()

async function load(): Promise<void> {
  loading.value = true
  error.value = ''
  try {
    const settings = await api.settings()
    timezone.value = settings.timezone
    setTimeZone(settings.timezone)
  } catch (caught) {
    error.value = errorMessage(caught)
  } finally {
    loading.value = false
  }
}

async function save(): Promise<void> {
  saving.value = true
  error.value = ''
  notice.value = ''
  try {
    const settings = await api.updateSettings(timezone.value.trim())
    timezone.value = settings.timezone
    setTimeZone(settings.timezone)
    notice.value = `Saved timezone ${settings.timezone}. All interface dates now use it.`
  } catch (caught) {
    error.value = errorMessage(caught)
  } finally {
    saving.value = false
  }
}

onMounted(load)
</script>

<template>
  <div class="page-narrow">
    <div class="mb-4">
      <h1 class="h2 mb-1"><MdIcon name="settings" :size="24" class="me-1" />Settings</h1>
      <p class="text-muted mb-0">
        Choose the timezone used to render every date and time in the interface.
      </p>
    </div>

    <div class="card repo-card">
      <div class="card-body">
        <FormError :message="error" />
        <div v-if="notice" class="alert alert-success small py-2 mb-2" role="status">{{ notice }}</div>
        <div v-if="loading" class="text-muted">Loading...</div>
        <form v-else @submit.prevent="save">
          <label for="settings-timezone" class="form-label">Timezone</label>
          <input
            id="settings-timezone"
            v-model="timezone"
            class="form-control"
            list="timezone-options"
            placeholder="UTC"
            required
          />
          <datalist id="timezone-options">
            <option v-for="zone in zones" :key="zone" :value="zone"></option>
          </datalist>
          <div class="form-text">
            Use an IANA timezone name, for example <code>Europe/Paris</code> or
            <code>America/New_York</code>. The browser timezone is never used when
            rendering dates.
          </div>
          <div class="small text-muted mt-3">
            Preview: {{ formatDateTime(new Date().toISOString()) }} ({{ getTimeZone() }})
          </div>
          <button class="btn btn-warning mt-3" type="submit" :disabled="saving">
            <MdIcon name="approved" :size="16" class="me-1" />
            {{ saving ? 'Saving...' : 'Save timezone' }}
          </button>
        </form>
      </div>
    </div>
  </div>
</template>
