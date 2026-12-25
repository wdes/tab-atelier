// SPDX-License-Identifier: MPL-2.0

export interface ProviderDescriptor {
  id: string
  name: string
  default_base_url: string
  token_label: string
  supports_email: boolean
}

export interface SourceView {
  id: string
  provider: string
  provider_name: string
  label: string
  base_url: string
  username: string
  token_set: boolean
  created_at: number
  last_sync_at: number | null
  last_error: string | null
  repository_count: number
}

export interface RepoCounts {
  issues: number | null
  open_prs: number | null
  refreshed_at: number | null
  error: string | null
}

export interface RepositoryView {
  id: string
  source_id: string
  provider: string
  provider_name: string
  source_label: string
  path: string
  name: string
  description: string | null
  web_url: string
  default_branch: string | null
  archived: boolean
  setup: boolean
  dismissed: boolean
  project_id: string | null
  counts: RepoCounts
  last_event_at: number | null
}

export interface ProjectView {
  id: string
  name: string
  created_at: number
  repository_count: number
}

export interface Overview {
  projects: ProjectView[]
  repositories: RepositoryView[]
}

export interface FolderView {
  path: string
  name: string
  selected: boolean
  last_uid: number
  uid_validity: number | null
}

export interface ImapAccountView {
  id: string
  label: string
  host: string
  port: number
  security: string
  username: string
  created_at: number
  last_polled_at: number | null
  last_error: string | null
  folders: FolderView[]
}

export interface Me {
  username: string
}
