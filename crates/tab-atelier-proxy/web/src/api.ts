// SPDX-License-Identifier: MPL-2.0
//
// Every HTTP call the admin UI makes, in one class.
//
// SOURCE. The proxy serves ../assets/api.js, compiled from here — edit this
// one, the same way as app.ts. `bun run build` in this directory, and the
// `web_assets` test fails if the committed output is stale.
//
// Why a class rather than the `api(method, path, body)` helper this replaces:
//
//  * a path is written once. `/api/users/${id}/keys/${key}/disabled` appeared
//    in the call sites as an interpolated string, so a typo was a 404 at
//    runtime and nothing could see it. Here it is one line with one name.
//  * the response type is stated where the path is, not at each caller, so
//    `app.ts` reads as UI and this file reads as the wire.
//  * there is one place that knows the base URL, the error shape and the
//    headers. That is what made the credential bug below a one-line fix
//    instead of several.
//
// This file is a script, not a module: like charts.ts it has no top-level
// import or export, so `tsc` emits a plain `<script>` and the classes are
// reachable as globals. Names are put on `window.TaApi` rather than left as
// top-level consts, because every script tag here shares one scope and a
// collision is a redeclaration SyntaxError that blanks the page before Vue
// mounts — the reason charts.ts is wrapped in an IIFE.

/** What a request body may hold when saving a provider.
 *
 * Every field is optional because the form sends only what it is editing: the
 * "add a preset" button sends `{preset, dup}`, the enabled checkbox sends
 * `{id, base_url, models, enabled}`, and the server keeps whatever the request
 * did not mention. A body that named all of them would silently reset the ones
 * it left out — which is how the auth kind and the rotation weight were being
 * lost. */
interface SaveProviderBody {
  /** A preset id, to add one of the built-in providers. */
  preset?: string;
  /** With `preset`, add a second entry rather than editing the existing one. */
  dup?: boolean;
  id?: string;
  base_url?: string;
  /** `id:class:cost` per line, the format the server parses. */
  models?: string;
  key?: string;
  /** Rotation weight, higher wins. */
  preference?: number;
  enabled?: boolean;
  /** A compaction level token. */
  compact?: string;
}

/** A refusal from the proxy.
 *
 * The API answers every error with `{"error": "..."}` and a status, so that is
 * all this carries. Mounch's client also exposes per-field messages for
 * Laravel's 422; this API does not send any, and inventing an empty map would
 * be a field nobody could ever populate. */
class ApiError extends Error {
  readonly status: number;
  /** The parsed body, for a caller that wants more than the message. */
  readonly body: JsonValue;

  constructor(status: number, body: JsonValue, message: string) {
    super(message);
    this.name = "ApiError";
    this.status = status;
    this.body = body;
  }
}

/** The endpoints that act on accounts. */
interface UsersApi {
  list(): Promise<ApiUser[]>;
  add(form: { first_name: string; last_name: string; email: string }): Promise<ApiUser>;
  remove(id: string): Promise<ApiUser>;
  setDisabled(id: string, disabled: boolean): Promise<ApiUser>;
  setWeight(id: string, weight: number): Promise<ApiUser>;
  setProvider(id: string, provider: string): Promise<ApiUser>;
  setModel(id: string, model: string): Promise<ApiUser>;
  setCompact(id: string, compact: string): Promise<ApiUser>;
  setTools(id: string, policy: ToolsPolicy): Promise<ApiUser>;
  /**
   * Add, replace or remove one of this person's model routes.
   *
   * An empty `to_model` removes the rule the conditions identify. Both ends are
   * canonicalised server-side and an unknown destination is refused, so a rule
   * that reaches the store is one that can actually be served.
   */
  setRoute(
    id: string,
    route: {
      from: string;
      kind: string;
      from_provider: string;
      tool: string;
      to_model: string;
      to_provider: string | null;
    },
  ): Promise<ApiUser>;
}

/** The endpoints that act on an account's keys. */
interface KeysApi {
  add(id: string, name: string): Promise<NewKey>;
  remove(id: string, keyId: string): Promise<ApiKey>;
  setDisabled(id: string, keyId: string, disabled: boolean): Promise<ApiKey>;
}

/** The endpoints that act on providers. */
interface ProvidersApi {
  list(): Promise<ProvidersResponse>;
  save(body: SaveProviderBody): Promise<IdResponse>;
  /**
   * The installed credential, masked: `sk-0cb68*****31ff`.
   *
   * Enough to tell which key this is without a usable credential ever reaching
   * the page.
   */
  key(id: string): Promise<ProviderKeyView>;
  rotateKey(id: string, key: string): Promise<IdResponse>;
  /**
   * Give a provider a different name.
   *
   * The id is what accounts pin to and rules name, so this is a server operation
   * rather than an edit: it moves the key file and rewrites every reference.
   */
  rename(id: string, to: string): Promise<IdResponse>;
  remove(id: string): Promise<IdResponse>;
  /** Fetch the public vendor pricing feed and apply it to configured providers. */
  refreshPrices(): Promise<PriceRefreshResponse>;
}

/** The read-only reports. */
interface UsageApi {
  report(window: string): Promise<UsageResponse>;
}
interface PressureApi {
  get(): Promise<Pressure>;
}

/** The recording endpoints. */
interface InspectApi {
  get(): Promise<InspectState>;
  /** One capture in full, fetched when a row is opened. */
  capture(id: number): Promise<Capture>;
  arm(minutes: number): Promise<InspectState>;
  disarm(): Promise<OkResponse>;
  saveReplacements(replacements: InspectReplacement[]): Promise<{ replacements: InspectReplacement[] }>;
}

/**
 * Every call the dashboard makes.
 *
 * One `request` underneath and a namespace per resource on top, so the base
 * URL, the headers and the error handling exist once.
 */
class ApiClient {
  /** Scheme, host and port — no path, and no userinfo. */
  readonly baseUrl: string;

  /**
   * The operator token, sent as `Authorization: Bearer`.
   *
   * A mutable property rather than a constructor option because signing in and
   * out happens on the live client: the page has already fetched nothing when
   * the operator types, and rebuilding the client to change one string would
   * mean every namespace closure being replaced with it.
   *
   * Empty means "not signed in", and no header is sent at all — an
   * `Authorization: Bearer ` with a blank value is a request the server has to
   * decide what to do with, and there is no reason to make it.
   */
  token = "";

  readonly users: UsersApi;
  readonly keys: KeysApi;
  readonly providers: ProvidersApi;
  readonly usage: UsageApi;
  readonly pressure: PressureApi;
  readonly inspect: InspectApi;

  constructor(options: { baseUrl?: string } = {}) {
    this.baseUrl = options.baseUrl ?? window.location.origin;

    // Each namespace closes over `this`, so a method can be handed around and
    // still sends through the same client.
    this.users = {
      list: () => this.request<{ users: ApiUser[] }>("GET", "/api/users").then((r) => r.users),
      add: (form) => this.request<{ user: ApiUser }>("POST", "/api/users", form).then((r) => r.user),
      remove: (id) =>
        this.request<{ removed: ApiUser }>("DELETE", `/api/users/${seg(id)}`).then((r) => r.removed),
      setDisabled: (id, disabled) =>
        this.request("POST", `/api/users/${seg(id)}/disabled`, { disabled }),
      setWeight: (id, weight) => this.request("POST", `/api/users/${seg(id)}/weight`, { weight }),
      setProvider: (id, provider) =>
        this.request("POST", `/api/users/${seg(id)}/provider`, { provider }),
      setModel: (id, model) => this.request("POST", `/api/users/${seg(id)}/model`, { model }),
      setCompact: (id, compact) =>
        this.request("POST", `/api/users/${seg(id)}/compact`, { compact }),
      setTools: (id, policy) => this.request("POST", `/api/users/${seg(id)}/tools`, policy),
      /**
       * Declare what kind of traffic this account produces, or clear it with "".
       *
       * The only way to reach `plan`: no request field identifies plan mode, so
       * an operator saying which account does their planning is the honest
       * arrangement rather than a body-level guess.
       */
      /**
       * Add, replace or remove one of this person's model routes.
       *
       * An empty `to_model` removes the route identified by the conditions.
       * The server canonicalises both ends and refuses an unknown destination,
       * so a route that reaches the store is one that can actually be served.
       */
      setRoute: (id, route) =>
        this.request<{ user: ApiUser }>("POST", `/api/users/${seg(id)}/route`, route)
          .then((r) => r.user),
    };

    this.keys = {
      add: (id, name) => this.request<NewKey>("POST", `/api/users/${seg(id)}/keys`, { name }),
      remove: (id, keyId) =>
        this.request("DELETE", `/api/users/${seg(id)}/keys/${seg(keyId)}`),
      setDisabled: (id, keyId, disabled) =>
        this.request("POST", `/api/users/${seg(id)}/keys/${seg(keyId)}/disabled`, { disabled }),
    };

    this.providers = {
      list: () => this.request<ProvidersResponse>("GET", "/api/providers"),
      save: (body) => this.request("POST", "/api/providers", body),
      key: (id) => this.request("GET", `/api/providers/${seg(id)}/key`),
      rotateKey: (id, key) => this.request("POST", `/api/providers/${seg(id)}/key`, { key }),
      rename: (id, to) => this.request("POST", `/api/providers/${seg(id)}/rename`, { id: to }),
      remove: (id) => this.request("DELETE", `/api/providers/${seg(id)}`),
      refreshPrices: () => this.request("POST", "/api/providers/prices/refresh", {}),
    };


    this.usage = {
      report: (window) =>
        this.request<UsageResponse>("GET", `/api/usage?window=${encodeURIComponent(window)}`),
    };
    this.pressure = { get: () => this.request<Pressure>("GET", "/api/pressure") };
    this.inspect = {
      get: () => this.request<InspectState>("GET", "/api/inspect"),
      // One capture in full. Separate from `get` because a body is up to 4 MiB
      // and the list needs rows: fetching the bodies with the list meant the
      // panel downloaded and parsed every prompt it held just to draw a table.
      capture: (id) => this.request<Capture>("GET", `/api/inspect/${seg(String(id))}`),
      arm: (minutes) => this.request<InspectState>("POST", "/api/inspect", { minutes }),
      disarm: () => this.request("DELETE", "/api/inspect"),
      saveReplacements: (replacements: InspectReplacement[]) =>
        this.request<{ replacements: InspectReplacement[] }>("POST", "/api/inspect/replacements", {
          replacements,
        }),
    };
  }

  /**
   * The absolute URL for a path.
   *
   * Absolute rather than relative on purpose. A relative URL resolves against
   * the document's, so a page opened as `http://admin:tap_…@host/` carried
   * those credentials into every request — Firefox warns about it in the
   * console, and the secret ends up in the log of anything in front of the
   * proxy. `origin` is scheme + host + port with no userinfo.
   */
  resolveUrl(path: string): string {
    const base = this.baseUrl.replace(/\/+$/, "");
    return base + (path.startsWith("/") ? path : `/${path}`);
  }

  /**
   * One request, with the status checked and the error unwrapped.
   *
   * A 401 is called out in words: the operator's token was rejected, and
   * "no valid credential" alone does not say whether it was empty, mistyped,
   * or rotated on the server since this tab was opened.
   */
  // `object` rather than `JsonValue`: every body this API takes is a request
  // struct, and a TypeScript interface has no implicit index signature, so it
  // is not assignable to `JsonValue`'s object branch. What is checked against
  // what is the facade above — `providers.save` still demands a
  // `SaveProviderBody`, which is where a wrong field name is caught. `object`
  // is here to rule out the mistakes that matter at this layer: undefined, a
  // bare string, a number.
  async request<T>(method: string, path: string, body?: object): Promise<T> {
    const headers: Record<string, string> = {};
    if (body !== undefined) headers["Content-Type"] = "application/json";
    // The operator token, on every call that carries one. `Bearer` and no other
    // spelling: a second spelling is a second thing to audit and to redact, and
    // a secret in a bespoke header is a secret that tooling does not know to
    // strip from a log.
    if (this.token !== "") headers.Authorization = `Bearer ${this.token}`;

    const response = await fetch(this.resolveUrl(path), {
      method,
      headers,
      body: body === undefined ? undefined : JSON.stringify(body),
    });

    if (!response.ok) {
      throw await this.failure(response);
    }

    // A 204, or a 200 with nothing in it. `json()` would throw on an empty
    // body, and there is nothing to parse.
    const text = await response.text();
    return (text ? JSON.parse(text) : undefined) as T;
  }

  /** Turn a failed response into an `ApiError`, reading the server's wording. */
  private async failure(response: Response): Promise<ApiError> {
    const raw = await response.text();
    let message = `${response.status} ${response.statusText}`.trim();
    let body: JsonValue = raw;
    try {
      const parsed: JsonValue = JSON.parse(raw);
      if (
        parsed !== null &&
        typeof parsed === "object" &&
        !Array.isArray(parsed) &&
        typeof parsed.error === "string"
      ) {
        message = parsed.error;
      }
      body = parsed;
    } catch {
      // Not JSON — an HTML error page from something in front of the proxy,
      // or an empty body. The status line is then the only truth available.
      if (raw.trim()) message = `${message}: ${raw.slice(0, 200)}`;
    }
    if (response.status === 401) {
      message = `the browser's sign-in for this proxy was refused (${message}). Reload the page to get a fresh prompt.`;
    }
    return new ApiError(response.status, body, message);
  }
}

/** A path segment, escaped.
 *
 * Ids and key names reach the URL verbatim, and a `+` or a space in one would
 * otherwise change the path rather than the value. */
function seg(value: string): string {
  return encodeURIComponent(value);
}

/** The one client the page uses, and the classes, for the tests. */
window.TaApi = { ApiClient, ApiError, api: new ApiClient() };
