// SPDX-License-Identifier: MPL-2.0
import { BaseApiClient } from './baseClient'

/**
 * Authenticated API client. Source Stove uses the HttpOnly session cookie,
 * which the browser attaches because every request uses same-origin
 * credentials, so this subclass keeps the same transport as BaseApiClient.
 */
export class ApiClient extends BaseApiClient {
  constructor(baseUrl = '') {
    super({ baseUrl })
  }
}
