<!-- SPDX-License-Identifier: MPL-2.0 -->
<script setup lang="ts">
import { ref } from 'vue'
import { api, errorMessage } from '../api'
import FormError from '../components/FormError.vue'

const emit = defineEmits<{ signedIn: [username: string] }>()

const username = ref('')
const password = ref('')
const busy = ref(false)
const error = ref('')

async function submit(): Promise<void> {
  busy.value = true
  error.value = ''
  try {
    const me = await api.login(username.value.trim(), password.value)
    password.value = ''
    emit('signedIn', me.username)
  } catch (caught) {
    error.value = errorMessage(caught instanceof Error ? caught : String(caught))
  } finally {
    busy.value = false
  }
}
</script>

<template>
  <div class="page-narrow py-5">
    <div class="text-center mb-4">
      <img
        src="/icons/source-stove-icon-128.svg"
        alt="Source Stove"
        class="login-icon mb-3"
        width="128"
        height="128"
      />
      <h1 class="h3">Source Stove</h1>
      <p class="text-muted">Sign in with the account created by the CLI.</p>
    </div>
    <div class="card repo-card">
      <div class="card-body p-4">
        <FormError :message="error" />
        <form @submit.prevent="submit">
          <div class="mb-3">
            <label for="login-username" class="form-label">Username</label>
            <input
              id="login-username"
              v-model="username"
              class="form-control"
              autocomplete="username"
              required
            />
          </div>
          <div class="mb-3">
            <label for="login-password" class="form-label">Password</label>
            <input
              id="login-password"
              v-model="password"
              type="password"
              class="form-control"
              autocomplete="current-password"
              required
            />
          </div>
          <button class="btn btn-warning w-100" type="submit" :disabled="busy">
            {{ busy ? 'Signing in...' : 'Sign in' }}
          </button>
        </form>
      </div>
    </div>
  </div>
</template>
