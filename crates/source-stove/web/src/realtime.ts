// SPDX-License-Identifier: MPL-2.0
import { ref } from 'vue'
import type { ActionJob, ActionRun } from './types'

export type RealtimeStatus = 'disconnected' | 'connecting' | 'connected'
export type RealtimeDirection = 'incoming' | 'system'

export interface RealtimeLogEntry {
  id: number
  at: number
  direction: RealtimeDirection
  kind: string
  text: string
}

export interface ActionsUpdate {
  at: number
  repositoryId: string
  runs: ActionRun[]
  jobs: Record<string, ActionJob[]>
}

export interface RealtimeUpdate {
  id: string
  at: number
  repositoryId: string
  repositoryPath: string
  repositoryName: string
  provider: string
  instance: string
  eventKind: string
  number: number | null
  eventType: string | null
}

interface WireMessage {
  type?: string
  at?: number
  id?: string
  repository_id?: string
  repository_path?: string
  repository_name?: string
  provider?: string
  instance?: string
  event_kind?: string
  number?: number | null
  event_type?: string | null
  runs?: ActionRun[]
  jobs?: Record<string, ActionJob[]>
}

type RealtimeListener = (update: RealtimeUpdate) => void
type ActionsListener = (update: ActionsUpdate) => void

const MAX_ENTRIES = 1000

export const realtimeEntries = ref<RealtimeLogEntry[]>([])
export const realtimeStatus = ref<RealtimeStatus>('disconnected')

const listeners = new Set<RealtimeListener>()
const actionsListeners = new Set<ActionsListener>()
let socket: WebSocket | null = null
let activeUsername: string | null = null
let reconnectTimer: number | null = null
let reconnectAttempt = 0
let nextEntryId = 1

export function onRealtimeUpdate(listener: RealtimeListener): () => void {
  listeners.add(listener)
  return () => {
    listeners.delete(listener)
  }
}

export function onActionsUpdate(listener: ActionsListener): () => void {
  actionsListeners.add(listener)
  return () => {
    actionsListeners.delete(listener)
  }
}

function appendEntry(direction: RealtimeDirection, kind: string, text: string): void {
  const entry: RealtimeLogEntry = {
    id: nextEntryId,
    at: Date.now(),
    direction,
    kind,
    text,
  }
  nextEntryId += 1
  const next = [...realtimeEntries.value, entry]
  realtimeEntries.value = next.length > MAX_ENTRIES ? next.slice(next.length - MAX_ENTRIES) : next
}

export function clearRealtimeConsole(): void {
  realtimeEntries.value = []
}

function prettyMessage(raw: string): string {
  try {
    const parsed = JSON.parse(raw) as WireMessage
    return JSON.stringify(parsed, null, 2)
  } catch {
    return raw
  }
}

function parseWireMessage(raw: string): WireMessage | null {
  try {
    const parsed = JSON.parse(raw) as WireMessage | null
    if (parsed && typeof parsed === 'object' && typeof parsed.type === 'string') {
      return parsed
    }
  } catch {
    // Malformed frames are still shown in the console below.
  }
  return null
}

function toRealtimeUpdate(message: WireMessage): RealtimeUpdate | null {
  if (message.type !== 'email_event') {
    return null
  }
  if (
    typeof message.repository_id !== 'string' ||
    typeof message.repository_path !== 'string' ||
    typeof message.repository_name !== 'string' ||
    typeof message.provider !== 'string' ||
    typeof message.instance !== 'string' ||
    typeof message.event_kind !== 'string'
  ) {
    return null
  }
  return {
    id: typeof message.id === 'string' ? message.id : `${Date.now()}`,
    at: typeof message.at === 'number' ? message.at : Date.now(),
    repositoryId: message.repository_id,
    repositoryPath: message.repository_path,
    repositoryName: message.repository_name,
    provider: message.provider,
    instance: message.instance,
    eventKind: message.event_kind,
    number: typeof message.number === 'number' ? message.number : null,
    eventType: typeof message.event_type === 'string' ? message.event_type : null,
  }
}

function toActionsUpdate(message: WireMessage): ActionsUpdate | null {
  if (
    message.type !== 'actions_update' ||
    typeof message.repository_id !== 'string' ||
    typeof message.at !== 'number' ||
    !Array.isArray(message.runs)
  ) {
    return null
  }
  return {
    at: message.at,
    repositoryId: message.repository_id,
    runs: message.runs,
    jobs: message.jobs !== undefined && message.jobs !== null ? message.jobs : {},
  }
}

function handleMessage(raw: string): void {
  const message = parseWireMessage(raw)
  const kind = message?.type ?? 'message'
  appendEntry('incoming', kind, prettyMessage(raw))
  if (!message) {
    return
  }
  const actionsUpdate = toActionsUpdate(message)
  if (actionsUpdate) {
    for (const listener of [...actionsListeners]) {
      listener(actionsUpdate)
    }
    return
  }
  const update = toRealtimeUpdate(message)
  if (!update) {
    return
  }
  for (const listener of [...listeners]) {
    listener(update)
  }
}

function socketUrl(): string {
  const scheme = window.location.protocol === 'https:' ? 'wss:' : 'ws:'
  return `${scheme}//${window.location.host}/api/ws`
}

function scheduleReconnect(username: string): void {
  if (activeUsername !== username || reconnectTimer !== null) {
    return
  }
  const delay = Math.min(1000 * 2 ** Math.min(reconnectAttempt, 4), 15000)
  reconnectAttempt += 1
  reconnectTimer = window.setTimeout(() => {
    reconnectTimer = null
    openSocket(username)
  }, delay)
}

function openSocket(username: string): void {
  if (activeUsername !== username) {
    return
  }
  const url = socketUrl()
  realtimeStatus.value = 'connecting'
  appendEntry('system', 'socket', `connecting to ${url}`)
  const next = new WebSocket(url)
  socket = next
  next.addEventListener('open', () => {
    if (socket !== next) {
      return
    }
    realtimeStatus.value = 'connected'
    reconnectAttempt = 0
    appendEntry('system', 'socket', 'connected')
  })
  next.addEventListener('message', (event) => {
    if (socket !== next) {
      return
    }
    if (typeof event.data === 'string' && event.data !== '') {
      handleMessage(event.data)
    }
  })
  next.addEventListener('close', (event) => {
    if (socket !== next) {
      return
    }
    socket = null
    realtimeStatus.value = 'disconnected'
    appendEntry('system', 'socket', `closed (${event.code})`)
    scheduleReconnect(username)
  })
  next.addEventListener('error', () => {
    if (socket !== next) {
      return
    }
    appendEntry('system', 'socket', 'connection error')
  })
}

export function connectRealtime(username: string): void {
  if (
    activeUsername === username &&
    socket !== null &&
    (socket.readyState === WebSocket.OPEN || socket.readyState === WebSocket.CONNECTING)
  ) {
    return
  }
  disconnectRealtime()
  activeUsername = username
  reconnectAttempt = 0
  openSocket(username)
}

export function disconnectRealtime(): void {
  activeUsername = null
  if (reconnectTimer !== null) {
    window.clearTimeout(reconnectTimer)
    reconnectTimer = null
  }
  if (socket !== null) {
    const current = socket
    socket = null
    appendEntry('system', 'socket', 'disconnected')
    current.close()
  }
  realtimeStatus.value = 'disconnected'
}
