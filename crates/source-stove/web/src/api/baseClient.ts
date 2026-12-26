// SPDX-License-Identifier: MPL-2.0
/**
 * Typed fetch client over the generated OpenAPI paths. Operation paths,
 * parameters, bodies and responses all come from the generated `types.gen.ts`
 * produced from `openapi.json`.
 */
import type { components, JsonValue, paths } from './types.gen'

export type Schemas = components['schemas']
export type Paths = paths
export type HttpMethod = 'get' | 'post' | 'patch' | 'put' | 'delete'

export type PathsWith<M extends HttpMethod> = {
  [P in keyof paths]: paths[P] extends { [K in M]: object } ? P : never
}[keyof paths]

type OperationFor<P extends keyof paths, M extends HttpMethod> = paths[P] extends { [K in M]: infer Op }
  ? Op
  : never

type RequestContentFor<P extends keyof paths, M extends HttpMethod> =
  OperationFor<P, M> extends { requestBody?: infer RB }
    ? RB extends { content: infer C }
      ? C
      : never
    : never

export type RequestBodyFor<P extends keyof paths, M extends HttpMethod> =
  [RequestContentFor<P, M>] extends [never]
    ? undefined
    : RequestContentFor<P, M> extends { 'application/json': infer B }
      ? B
      : undefined

export type QueryFor<P extends keyof paths, M extends HttpMethod> =
  OperationFor<P, M> extends { parameters: { query?: infer Q } }
    ? Q
    : OperationFor<P, M> extends { parameters: { query: infer Q } }
      ? Q
      : never

export type PathParamsFor<P extends keyof paths, M extends HttpMethod> =
  OperationFor<P, M> extends { parameters: { path?: infer X } }
    ? X
    : OperationFor<P, M> extends { parameters: { path: infer X } }
      ? X
      : never

type SuccessStatus = 200 | 201 | 202 | 204

type SuccessBody<R> = {
  [S in SuccessStatus]: R extends { [K in S]: { content: { 'application/json': infer B } } } ? B : never
}[SuccessStatus]

type HasSuccessStatus<R> = {
  [S in SuccessStatus]: R extends { [K in S]: object } ? true : never
}[SuccessStatus]

export type ResponseFor<P extends keyof paths, M extends HttpMethod> =
  OperationFor<P, M> extends { responses: infer R }
    ? [SuccessBody<R>] extends [never]
      ? true extends HasSuccessStatus<R>
        ? void
        : never
      : SuccessBody<R>
    : never

export interface TypedFetchOptions<P extends keyof paths, M extends HttpMethod> {
  path?: PathParamsFor<P, M>
  query?: QueryFor<P, M>
  body?: RequestBodyFor<P, M>
  signal?: AbortSignal
}

type UrlOptions<P extends keyof paths, M extends HttpMethod> = Pick<
  TypedFetchOptions<P, M>,
  'path' | 'query'
>

export interface BoundMethod<P extends keyof paths, M extends HttpMethod> {
  (options?: TypedFetchOptions<P, M>): Promise<ResponseFor<P, M>>
  url: (options?: UrlOptions<P, M>) => string
}

export interface ApiErrorOptions {
  status?: number
  body?: JsonValue
}

export class ApiError extends Error {
  public override name = 'ApiError'
  public readonly status: number
  public readonly body: JsonValue

  constructor(message: string, { status = 0, body = null }: ApiErrorOptions = {}) {
    super(message)
    this.status = status
    this.body = body
  }
}

export function errorMessage(error: Error | string | number | boolean | null | undefined): string {
  if (error instanceof Error) {
    return error.message
  }
  if (typeof error === 'string') {
    return error
  }
  if (error === null || error === undefined) {
    return 'request failed'
  }
  return String(error)
}

function pathParamRecord(path: object | undefined): Record<string, string> {
  if (!path) {
    return {}
  }
  const result: Record<string, string> = {}
  for (const key of Object.keys(path)) {
    const value = (path as Record<string, string | number | boolean>)[key]
    result[key] = String(value)
  }
  return result
}

function interpolatePath(path: string, params: object | undefined): string {
  const values = pathParamRecord(params)
  return path.replace(/\{([^}]+)\}/g, (_match, key: string) => encodeURIComponent(values[key] ?? ''))
}

function appendQuery(path: string, query: object | undefined): string {
  if (!query) {
    return path
  }
  const search = new URLSearchParams()
  for (const key of Object.keys(query)) {
    const value = (query as Record<string, string | number | boolean | string[] | null | undefined>)[key]
    if (value === undefined || value === null) {
      continue
    }
    if (Array.isArray(value)) {
      for (const item of value) {
        search.append(key, String(item))
      }
    } else {
      search.append(key, String(value))
    }
  }
  const qs = search.toString()
  return qs === '' ? path : `${path}?${qs}`
}

function apiErrorMessage(payload: JsonValue, status: number): string {
  if (payload !== null && typeof payload === 'object' && !Array.isArray(payload)) {
    const error = payload.error
    if (typeof error === 'string' && error.length > 0) {
      return error
    }
    const message = payload.message
    if (typeof message === 'string' && message.length > 0) {
      return message
    }
  }
  return `request failed with HTTP ${status}`
}

export class BaseApiClient {
  public baseUrl: string

  constructor({ baseUrl = '' }: { baseUrl?: string } = {}) {
    this.baseUrl = baseUrl
  }

  resolveUrl(path: string): string {
    if (/^https?:\/\//.test(path)) {
      return path
    }
    const base = this.baseUrl.replace(/\/+$/, '')
    const suffix = path.startsWith('/') ? path : `/${path}`
    return `${base}${suffix}`
  }

  url<P extends PathsWith<M>, M extends HttpMethod>(path: P, options: UrlOptions<P, M> = {}): string {
    return this.resolveUrl(
      appendQuery(
        interpolatePath(path as string, options.path as object | undefined),
        options.query as object | undefined,
      ),
    )
  }

  async fetch<P extends PathsWith<M>, M extends HttpMethod>(
    path: P,
    method: M,
    options: TypedFetchOptions<P, M> = {},
  ): Promise<ResponseFor<P, M>> {
    const headers: Record<string, string> = { Accept: 'application/json' }
    let body: string | undefined
    if (options.body !== undefined) {
      headers['Content-Type'] = 'application/json'
      body = JSON.stringify(options.body)
    }
    const response = await fetch(this.url(path, options as UrlOptions<P, M>), {
      method: method.toUpperCase(),
      credentials: 'same-origin',
      headers,
      body,
      signal: options.signal,
    })
    const text = await response.text()
    let payload: JsonValue = null
    if (text !== '') {
      payload = JSON.parse(text) as JsonValue
    }
    if (!response.ok) {
      throw new ApiError(apiErrorMessage(payload, response.status), { status: response.status, body: payload })
    }
    return payload as ResponseFor<P, M>
  }
}

export function facadeVerbs(client: BaseApiClient) {
  const bind =
    <M extends HttpMethod>(method: M) =>
    <P extends PathsWith<M>>(path: P): BoundMethod<P, M> => {
      const call = (options: TypedFetchOptions<P, M> = {}): Promise<ResponseFor<P, M>> =>
        client.fetch(path, method, options)
      call.url = (options: UrlOptions<P, M> = {}): string => client.url(path, options as UrlOptions<P, M>)
      return call as BoundMethod<P, M>
    }

  return {
    get: bind('get'),
    post: bind('post'),
    put: bind('put'),
    patch: bind('patch'),
    del: bind('delete'),
  }
}
