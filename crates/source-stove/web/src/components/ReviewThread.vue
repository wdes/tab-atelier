<!-- SPDX-License-Identifier: MPL-2.0 -->
<script setup lang="ts">
import { computed } from 'vue'
import { formatDateTime } from '../datetime'
import type { PullRequestThread } from '../types'

const props = withDefaults(
  defineProps<{
    thread: PullRequestThread
    showLocation?: boolean
  }>(),
  { showLocation: true },
)

const locationSuffix = computed(() => {
  if (props.thread.line === null || props.thread.line === undefined) {
    return ''
  }
  if (props.thread.side === 'old') {
    return ` (before)`
  }
  if (props.thread.side === 'new') {
    return ` (after)`
  }
  return ''
})

function isReply(commentIndex: number, replyToId: string | null | undefined): boolean {
  return commentIndex > 0 || (replyToId !== null && replyToId !== undefined)
}
</script>

<template>
  <article class="review-thread" :class="{ 'review-thread-embedded': !showLocation }">
    <div class="d-flex flex-wrap align-items-center gap-2 mb-2 small">
      <template v-if="showLocation">
        <code>{{ thread.path }}</code>
        <span v-if="thread.line !== null && thread.line !== undefined" class="text-muted">
          line {{ thread.line }}{{ locationSuffix }}
        </span>
      </template>
      <span v-if="thread.outdated" class="badge text-bg-secondary">Outdated</span>
      <span
        class="badge"
        :class="thread.resolved ? 'text-bg-success' : 'text-bg-warning'"
      >
        {{ thread.resolved ? 'Resolved' : 'Unresolved' }}
      </span>
    </div>
    <div v-if="thread.diff_hunk_html" class="thread-diff-hunk mb-2" v-html="thread.diff_hunk_html"></div>
    <pre v-else-if="thread.diff_hunk" class="thread-diff-hunk mb-2">{{ thread.diff_hunk }}</pre>
    <div class="d-flex flex-column gap-2">
      <div
        v-for="(comment, commentIndex) in thread.comments"
        :key="`${thread.id}-${comment.id}`"
        class="pr-thread-comment"
        :class="{ 'pr-thread-reply': isReply(commentIndex, comment.reply_to_id) }"
      >
        <div class="d-flex flex-wrap align-items-center gap-2 mb-1 small">
          <strong>{{ comment.author?.name || comment.author?.username || 'Unknown' }}</strong>
          <span v-if="comment.author?.username" class="text-muted">
            @{{ comment.author.username }}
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
      </div>
    </div>
  </article>
</template>
