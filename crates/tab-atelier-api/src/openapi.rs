// SPDX-License-Identifier: MPL-2.0

//! The API document, derived from the routes and served, not written by hand.
//!
//! A hand-written spec drifts: someone adds a route and forgets the document,
//! and the two disagree until a client is surprised. This one is derived from
//! the routes themselves — okapi reads each route's own `#[get]`/`#[post]`, its
//! request guards and its return type — so the paths, the methods, the request
//! bodies and the responses cannot be wrong about what the code does.
//!
//! That leaves one way to lie: a route that is *not* annotated, which simply
//! does not appear. [`assert_covers`] is the test that closes it — every mounted
//! route must either be documented or be named in an allow-list with a reason,
//! and a documented operation must correspond to a mounted route. The allow-list
//! may only shrink: an entry that no longer matches anything is itself a
//! failure, so an exemption cannot be left behind.

use rocket::http::Method;
use rocket_okapi::handlers::OpenApiHandler;
use rocket_okapi::okapi;
use schemars::JsonSchema;
use serde_json::{Map, Value, json};

/// The document, and the routes that serve it.
///
/// Returned together so an app mounts what it also serves — "the document
/// exists" and "the document is reachable" cannot drift apart.
pub struct Mounted {
    /// The `/openapi.json` route to add to the app.
    pub routes: Vec<rocket::Route>,
    /// The derived document, for the enforcement test.
    pub spec: okapi::openapi3::OpenApi,
}

/// Build the document from the app's own routes, and the route that serves it.
///
/// The one call an app makes. It takes what `openapi_get_routes_spec!` produced
/// — the routes and the document derived from them — pins the server URL, and
/// appends the `/openapi.json` endpoint.
///
/// # Panics
///
/// If the handler cannot be turned into a route, which is a bug in this crate
/// rather than in the caller.
#[must_use]
pub fn mount(handlers: (Vec<rocket::Route>, okapi::openapi3::OpenApi), base: &str) -> Mounted {
    let (mut routes, mut spec) = handlers;
    // okapi inserts a `servers` entry from the mount base when the document has
    // none; setting it here decides the server URLs in one place rather than by
    // wherever the app happens to mount.
    if spec.servers.is_empty() {
        spec.servers.push(okapi::openapi3::Server {
            url: base.to_owned(),
            ..okapi::openapi3::Server::default()
        });
    }
    routes.push(OpenApiHandler::new(spec.clone()).into_route("/openapi.json"));
    Mounted { routes, spec }
}

/// Re-export so an app writes one import for the derivation.
pub use rocket_okapi::openapi_get_routes_spec as routes_spec;

/// A route that is deliberately not documented, and why.
#[derive(Debug, Clone, Copy)]
pub struct Exempt {
    /// The method.
    pub method: Method,
    /// The path, in Rocket's `<x>`/`<x..>` form.
    pub path: &'static str,
    /// Why it is exempt — the reason a reader will judge.
    pub reason: &'static str,
}

/// Assert the document and the mounted routes are the same set.
///
/// The whole point of the crate's `OpenAPI` story: a route added without an
/// annotation fails here, and so does a documented operation with no route. The
/// exceptions are spelled out one by one, with a reason, and the list may only
/// shrink — an exception that matches nothing is a failure.
///
/// # Panics
///
/// With a list of the routes that broke a rule, so the fix is named rather than
/// guessed.
pub fn assert_covers(rocket: &rocket::Rocket<rocket::Build>, spec: &okapi::openapi3::OpenApi, exempt: &[Exempt]) {
    // The mounted (method, path) pairs, normalised the way okapi normalises a
    // route into a document path: Rocket's `<x>`/`<x..>` become `{x}`.
    //
    // `route.uri.path()` is already the canonical mounted path — the origin,
    // which is the base and the route concatenated. Prefixing `route.uri.base()`
    // as well double-counts the mount point, and a root mount (`"/"`) shows it
    // as a leading `//` that matches no document path.
    assert_covers_routes(
        rocket.routes().map(|route| {
            (
                route.method.to_string().to_ascii_uppercase(),
                route.uri.path().to_owned(),
            )
        }),
        spec,
        exempt,
    );
}

/// The same rule for a server that does not mount through Rocket.
///
/// The daemon keeps its own listener — it needs the WebSocket upgrade, the SSE
/// relay and HTTP/3, none of which fit a Rocket route — so it cannot hand this
/// function a `Rocket<Build>`. It can hand it the routes it serves. Taking the
/// pairs rather than the framework is what lets one rule police every server in
/// the workspace instead of only the two that moved.
///
/// Paths are given in either notation: `<x>`/`<x..>` from Rocket, or `{x}` from
/// a server that already writes them that way. Both normalise to `{x}`, which is
/// what `okapi` puts in the document.
///
/// # Panics
///
/// With a list of the routes that broke a rule, so the fix is named rather than
/// guessed.
pub fn assert_covers_routes(
    mounted_routes: impl Iterator<Item = (String, String)>,
    spec: &okapi::openapi3::OpenApi,
    exempt: &[Exempt],
) {
    use std::collections::BTreeSet;

    let mounted: BTreeSet<(String, String)> = mounted_routes
        .map(|(method, path)| (method.to_ascii_uppercase(), normalise(&path)))
        .collect();

    // What the document says it offers. `PathItem` holds one optional operation
    // per verb rather than a map, so the verbs are walked by hand.
    let mut documented: BTreeSet<(String, String)> = BTreeSet::new();
    for (path, item) in &spec.paths {
        for (method, op) in [
            ("GET", &item.get),
            ("PUT", &item.put),
            ("POST", &item.post),
            ("DELETE", &item.delete),
            ("OPTIONS", &item.options),
            ("HEAD", &item.head),
            ("PATCH", &item.patch),
            ("TRACE", &item.trace),
        ] {
            if op.is_some() {
                documented.insert((method.to_owned(), normalise(path)));
            }
        }
    }

    let exempt_set: BTreeSet<(String, String)> = exempt
        .iter()
        .map(|e| (e.method.to_string().to_ascii_uppercase(), normalise(e.path)))
        .collect();

    // 1. Every mounted route is documented or exempt.
    let undocumented: Vec<String> = mounted
        .difference(&documented)
        .filter(|pair| !exempt_set.contains(*pair))
        .map(|(m, p)| format!("{m} {p}"))
        .collect();
    assert!(
        undocumented.is_empty(),
        "these routes are mounted but not in the API document, and not exempt:\n  {}\n\
         Add `#[openapi(tag = \"…\")]` above the route, or an Exempt entry with a reason.",
        undocumented.join("\n  ")
    );

    // 2. Every documented operation corresponds to a mounted route.
    let stale: Vec<String> = documented
        .difference(&mounted)
        .map(|(m, p)| format!("{m} {p}"))
        .collect();
    assert!(
        stale.is_empty(),
        "the document promises routes that are not mounted:\n  {}",
        stale.join("\n  ")
    );

    // 3. Every exemption still matches something — so the list only shrinks.
    let dead: Vec<String> = exempt_set
        .iter()
        .filter(|pair| !mounted.contains(*pair))
        .map(|(m, p)| format!("{m} {p}"))
        .collect();
    assert!(
        dead.is_empty(),
        "these exemptions match no mounted route any more — remove them:\n  {}",
        dead.join("\n  ")
    );
}

/// `<x>` and `<x..>` become `{x}`, the form okapi writes into the document.
fn normalise(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    let mut chars = path.chars();
    while let Some(c) = chars.next() {
        match c {
            '<' => {
                out.push('{');
                for c in chars.by_ref() {
                    if c == '>' {
                        break;
                    }
                    // A catch-all's `..` is not part of the name.
                    if c != '.' {
                        out.push(c);
                    }
                }
                out.push('}');
            }
            c => out.push(c),
        }
    }
    out
}

// --- Framework-neutral documents ----------------------------------------------
//
// The okapi derivation above reads the document off Rocket routes. A server
// that keeps its own listener has no Rocket routes to read, but it answers the
// same kind of HTTP surface and needs a document that cannot drift from it
// either. A [`Route`] declares one operation: the method, the path, the request
// and response types through `schemars`, and the prose. [`document`] assembles
// the declarations into the same `okapi` document type the Rocket servers serve,
// and [`yaml`] renders it for the packaged docs.

/// The `info` block and server-level conventions of a generated document.
#[derive(Debug, Clone)]
pub struct SpecInfo {
    /// Document title.
    pub title: &'static str,
    /// A sentence or two shown under the title.
    pub description: &'static str,
    /// Version reported as `info.version`.
    pub version: String,
    /// License name and URL.
    pub license: (&'static str, &'static str),
    /// Server URLs with a short description each.
    pub servers: Vec<(&'static str, &'static str)>,
    /// Tags in display order, with a description each.
    pub tags: Vec<(&'static str, &'static str)>,
    /// Schemes every operation requires unless it overrides them.
    pub security: Vec<&'static str>,
}

/// How a schema is produced when the document is assembled.
#[derive(Clone)]
enum SchemaSpec {
    /// Derived from a Rust type through `schemars` at assembly time.
    Derived(fn(&mut Schemas) -> Value),
    /// A raw JSON Schema value for a shape that is not one Rust type.
    Raw(Value),
}

impl SchemaSpec {
    fn resolve(&self, schemas: &mut Schemas) -> Value {
        match self {
            Self::Derived(f) => f(schemas),
            Self::Raw(value) => value.clone(),
        }
    }
}

/// One response an operation may give: a status, what it means, and the body
/// when it has one.
#[derive(Clone)]
struct ResponseSpec {
    status: u16,
    description: &'static str,
    content: Vec<(String, SchemaSpec)>,
}

/// One documented operation on a server that declares its own routes.
///
/// Built with the consuming methods below; the order they are called in does
/// not matter. Path parameters are added automatically for every `{name}` in
/// the path, using the standard descriptions in this module.
#[derive(Clone)]
pub struct Route {
    method: &'static str,
    path: &'static str,
    tag: &'static str,
    summary: &'static str,
    description: Option<&'static str>,
    operation_id: Option<&'static str>,
    security: Option<Vec<&'static str>>,
    request: Option<(bool, String, SchemaSpec, Option<&'static str>)>,
    responses: Vec<ResponseSpec>,
    parameters: Vec<Value>,
}

impl Route {
    /// A `GET` operation.
    #[must_use]
    pub const fn get(path: &'static str, tag: &'static str, summary: &'static str) -> Self {
        Self::new("get", path, tag, summary)
    }

    /// A `POST` operation.
    #[must_use]
    pub const fn post(path: &'static str, tag: &'static str, summary: &'static str) -> Self {
        Self::new("post", path, tag, summary)
    }

    /// A `PUT` operation.
    #[must_use]
    pub const fn put(path: &'static str, tag: &'static str, summary: &'static str) -> Self {
        Self::new("put", path, tag, summary)
    }

    /// A `PATCH` operation.
    #[must_use]
    pub const fn patch(path: &'static str, tag: &'static str, summary: &'static str) -> Self {
        Self::new("patch", path, tag, summary)
    }

    /// A `DELETE` operation.
    #[must_use]
    pub const fn delete(path: &'static str, tag: &'static str, summary: &'static str) -> Self {
        Self::new("delete", path, tag, summary)
    }

    const fn new(method: &'static str, path: &'static str, tag: &'static str, summary: &'static str) -> Self {
        Self {
            method,
            path,
            tag,
            summary,
            description: None,
            operation_id: None,
            security: None,
            request: None,
            responses: Vec::new(),
            parameters: Vec::new(),
        }
    }

    /// The longer explanation shown in the rendered document.
    #[must_use]
    pub const fn description(mut self, text: &'static str) -> Self {
        self.description = Some(text);
        self
    }

    /// Override the generated operation id (used by the TypeScript facade
    /// generator to name namespaced client methods).
    #[must_use]
    pub const fn operation_id(mut self, id: &'static str) -> Self {
        self.operation_id = Some(id);
        self
    }

    /// Require the bearer token only: the route is not reachable with a share
    /// token, so the document says so instead of inheriting the global pair.
    #[must_use]
    pub fn bearer_only(mut self) -> Self {
        self.security = Some(vec!["bearerAuth"]);
        self
    }

    /// A required JSON request body of type `T`.
    #[must_use]
    pub fn body<T: JsonSchema>(self, description: &'static str) -> Self {
        self.request_body(true, "application/json", schema_fn::<T>, Some(description))
    }

    /// An optional JSON request body of type `T`.
    #[must_use]
    pub fn optional_body<T: JsonSchema>(self, description: &'static str) -> Self {
        self.request_body(false, "application/json", schema_fn::<T>, Some(description))
    }

    /// A required request body with an explicit media type and JSON Schema.
    #[must_use]
    pub fn raw_body(mut self, media: &str, schema: Value, description: &'static str) -> Self {
        self.request = Some((true, media.to_owned(), SchemaSpec::Raw(schema), Some(description)));
        self
    }

    /// A `200` response whose JSON body is `T`.
    #[must_use]
    pub fn ok<T: JsonSchema>(self, description: &'static str) -> Self {
        self.json::<T>(200, description)
    }

    /// A JSON response of type `T` with an explicit status.
    #[must_use]
    pub fn json<T: JsonSchema>(mut self, status: u16, description: &'static str) -> Self {
        self.responses.push(ResponseSpec {
            status,
            description,
            content: vec![("application/json".to_owned(), SchemaSpec::Derived(schema_fn::<T>))],
        });
        self
    }

    /// A response with a status and description but no schema.
    #[must_use]
    pub fn described(mut self, status: u16, description: &'static str) -> Self {
        self.responses.push(ResponseSpec {
            status,
            description,
            content: Vec::new(),
        });
        self
    }

    /// A text response in `media` (for example `text/plain` or `text/html`).
    #[must_use]
    pub fn text(mut self, status: u16, media: &'static str, description: &'static str) -> Self {
        self.responses.push(ResponseSpec {
            status,
            description,
            content: vec![(media.to_owned(), SchemaSpec::Raw(json!({ "type": "string" })))],
        });
        self
    }

    /// A binary download (`application/octet-stream`).
    #[must_use]
    pub fn binary(mut self, status: u16, description: &'static str) -> Self {
        self.responses.push(ResponseSpec {
            status,
            description,
            content: vec![(
                "application/octet-stream".to_owned(),
                SchemaSpec::Raw(json!({ "type": "string", "format": "binary" })),
            )],
        });
        self
    }

    /// Add another media type to an existing status (or declare a new
    /// response when no entry with that status exists yet). Used for routes
    /// whose response content depends on a query flag (`?view=html|pdf`).
    #[must_use]
    pub fn media(mut self, status: u16, media: &'static str, schema: Value, description: &'static str) -> Self {
        let content = (media.to_owned(), SchemaSpec::Raw(schema));
        if let Some(existing) = self.responses.iter_mut().find(|r| r.status == status) {
            existing.content.push(content);
        } else {
            self.responses.push(ResponseSpec {
                status,
                description,
                content: vec![content],
            });
        }
        self
    }

    /// The shared `401` response: a missing or unknown credential.
    #[must_use]
    pub fn unauthorized(mut self) -> Self {
        self.responses.push(ResponseSpec {
            status: 401,
            description: "Missing or invalid credential.",
            content: Vec::new(),
        });
        self
    }

    /// The shared `403` response: a credential that cannot reach this route.
    #[must_use]
    pub fn forbidden(mut self) -> Self {
        self.responses.push(ResponseSpec {
            status: 403,
            description: "The credential is valid but not allowed here.",
            content: Vec::new(),
        });
        self
    }

    /// An integer query parameter.
    #[must_use]
    pub fn query_int(self, name: &'static str, description: &'static str) -> Self {
        self.query(name, &json!({ "type": "integer" }), description)
    }

    /// A string query parameter.
    #[must_use]
    pub fn query_str(self, name: &'static str, description: &'static str) -> Self {
        self.query(name, &json!({ "type": "string" }), description)
    }

    /// A boolean query parameter.
    #[must_use]
    pub fn query_bool(self, name: &'static str, description: &'static str) -> Self {
        self.query(name, &json!({ "type": "boolean" }), description)
    }

    /// A query parameter with an explicit JSON Schema.
    #[must_use]
    pub fn query(mut self, name: &'static str, schema: &Value, description: &'static str) -> Self {
        self.parameters.push(json!({
            "name": name,
            "in": "query",
            "required": false,
            "description": description,
            "schema": schema,
        }));
        self
    }

    /// Override the generated parameter for a path placeholder.
    #[must_use]
    pub fn param(mut self, name: &'static str, schema: &Value, description: &'static str) -> Self {
        self.parameters
            .retain(|p| p.get("name").and_then(Value::as_str) != Some(name));
        self.parameters.push(json!({
            "name": name,
            "in": "path",
            "required": true,
            "description": description,
            "schema": schema,
        }));
        self
    }

    fn request_body(
        mut self,
        required: bool,
        media: &str,
        schema: fn(&mut Schemas) -> Value,
        description: Option<&'static str>,
    ) -> Self {
        self.request = Some((required, media.to_owned(), SchemaSpec::Derived(schema), description));
        self
    }

    fn operation(&self, schemas: &mut Schemas) -> Value {
        let mut op = Map::new();
        op.insert("tags".into(), json!([self.tag]));
        op.insert("summary".into(), json!(self.summary));
        op.insert("operationId".into(), json!(self.resolved_operation_id()));
        if let Some(text) = self.description {
            op.insert("description".into(), json!(text));
        }
        if let Some(schemes) = &self.security {
            let list: Vec<Value> = schemes.iter().map(|s| requirement(s)).collect();
            op.insert("security".into(), Value::Array(list));
        }
        let mut parameters = self.parameters.clone();
        for name in path_params(self.path) {
            if !parameters
                .iter()
                .any(|p| p.get("name").and_then(Value::as_str) == Some(name))
            {
                parameters.push(standard_param(name));
            }
        }
        if !parameters.is_empty() {
            op.insert("parameters".into(), Value::Array(parameters));
        }
        if let Some((required, media, schema, description)) = &self.request {
            let mut media_type = Map::new();
            media_type.insert("schema".into(), schema.resolve(schemas));
            if let Some(text) = description {
                media_type.insert("description".into(), json!(text));
            }
            let mut content = Map::new();
            content.insert(media.clone(), Value::Object(media_type));
            op.insert(
                "requestBody".into(),
                json!({ "required": required, "content": Value::Object(content) }),
            );
        }
        let mut responses = Map::new();
        for response in &self.responses {
            let mut body = Map::new();
            body.insert("description".into(), json!(response.description));
            if !response.content.is_empty() {
                let mut content = Map::new();
                for (media, schema) in &response.content {
                    content.insert(media.clone(), json!({ "schema": schema.resolve(schemas) }));
                }
                body.insert("content".into(), Value::Object(content));
            }
            responses.insert(response.status.to_string(), Value::Object(body));
        }
        op.insert("responses".into(), Value::Object(responses));
        Value::Object(op)
    }

    fn resolved_operation_id(&self) -> String {
        if let Some(id) = self.operation_id {
            return id.to_owned();
        }
        let mut id = self.method.to_ascii_lowercase();
        let mut any = false;
        for segment in self.path.split('/').filter(|s| !s.is_empty()) {
            any = true;
            id.push('_');
            if let Some(name) = segment.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
                id.push_str("by_");
                id.push_str(name);
            } else {
                id.push_str(&segment.replace('-', "_"));
            }
        }
        if !any {
            id.push_str("_root");
        }
        id
    }
}

/// A security requirement naming one scheme with no scopes.
fn requirement(scheme: &str) -> Value {
    let mut map = Map::new();
    map.insert(scheme.to_owned(), Value::Array(Vec::new()));
    Value::Object(map)
}

/// Assemble the document from its declaration.
///
/// # Panics
///
/// If the assembled document does not deserialize into the shared `okapi`
/// type, which is a bug in this builder rather than in a caller.
#[must_use]
pub fn document(info: &SpecInfo, routes: &[Route]) -> okapi::openapi3::OpenApi {
    serde_json::from_value(document_value(info, routes)).expect("a generated OpenAPI document is valid")
}

/// The assembled document as a JSON value, before it is narrowed to the
/// `okapi` type.
///
/// `yaml` serializes this rather than the `okapi` document: the shared
/// `Responses` type flattens both its status map and its extension map, so a
/// round trip through it writes every response twice. The value has no such
/// duplication, and the `okapi` type stays the exchange type for the Rocket
/// servers that already speak it.
fn document_value(info: &SpecInfo, routes: &[Route]) -> Value {
    let mut schemas = Schemas { components: Map::new() };
    let mut paths = Map::new();
    for route in routes {
        let operation = route.operation(&mut schemas);
        let entry = paths
            .entry(route.path.to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
        if let Some(object) = entry.as_object_mut() {
            object.insert(route.method.to_ascii_lowercase(), operation);
        }
    }
    let mut doc = json!({
        "openapi": "3.1.0",
        "info": {
            "title": info.title,
            "description": info.description,
            "version": info.version,
            "license": { "name": info.license.0, "url": info.license.1 },
        },
        "paths": Value::Object(paths),
        "components": {
            "securitySchemes": {
                "bearerAuth": {
                    "type": "http",
                    "scheme": "bearer",
                    "description": "The daemon's bearer token, from its state directory.",
                },
                "shareToken": {
                    "type": "http",
                    "scheme": "bearer",
                    "description": "A per-tab share token (query `token` or bearer) reaching only that tab at its read/write level. Outbox/inbox files additionally accept one path-bound HMAC `sig` per file link, valid only for that exact file GET.",
                },
            },
            "responses": {
                "Unauthorized": { "description": "Missing or invalid credential." },
                "Forbidden": { "description": "The credential is valid but not allowed here." },
            },
            "schemas": Value::Object(schemas.components),
        },
    });
    if let Some(object) = doc.as_object_mut() {
        if !info.servers.is_empty() {
            let servers: Vec<Value> = info
                .servers
                .iter()
                .map(|(url, description)| json!({ "url": url, "description": description }))
                .collect();
            object.insert("servers".into(), Value::Array(servers));
        }
        if !info.tags.is_empty() {
            let tags: Vec<Value> = info
                .tags
                .iter()
                .map(|(name, description)| json!({ "name": name, "description": description }))
                .collect();
            object.insert("tags".into(), Value::Array(tags));
        }
        if !info.security.is_empty() {
            let security: Vec<Value> = info.security.iter().map(|s| requirement(s)).collect();
            object.insert("security".into(), Value::Array(security));
        }
    }
    doc
}

/// Render a document as YAML, the form the packaged docs use.
///
/// # Panics
///
/// If the document cannot be serialised, which cannot happen for one
/// [`document_value`] produced.
#[must_use]
pub fn yaml(info: &SpecInfo, routes: &[Route]) -> String {
    serde_yaml::to_string(&document_value(info, routes)).expect("the generated OpenAPI document serialises")
}

/// Render a document as pretty-printed JSON.
///
/// # Panics
///
/// If the document cannot be serialised, which cannot happen for one
/// [`document_value`] produced.
#[must_use]
pub fn json(info: &SpecInfo, routes: &[Route]) -> String {
    serde_json::to_string_pretty(&document_value(info, routes)).expect("the generated OpenAPI document serialises")
}

/// Collects the definitions of every derived schema so refs resolve against one
/// `components/schemas` map.
struct Schemas {
    components: Map<String, Value>,
}

impl Schemas {
    fn derive<T: JsonSchema>(&mut self) -> Value {
        let root = schemars::schema_for!(T);
        let mut value = serde_json::to_value(&root.schema).unwrap_or(Value::Null);
        if let Ok(Value::Object(definitions)) = serde_json::to_value(&root.definitions) {
            for (name, mut schema) in definitions {
                rewrite_refs(&mut schema);
                self.components.entry(name).or_insert(schema);
            }
        }
        rewrite_refs(&mut value);
        if let Some(object) = value.as_object_mut() {
            object.remove("$schema");
            object.remove("title");
        }
        value
    }
}

fn schema_fn<T: JsonSchema>(schemas: &mut Schemas) -> Value {
    schemas.derive::<T>()
}

/// Point a `schemars` reference at the shared components map.
fn rewrite_refs(value: &mut Value) {
    match value {
        Value::Object(map) => {
            if let Some(Value::String(reference)) = map.get_mut("$ref")
                && let Some(name) = reference.strip_prefix("#/definitions/")
            {
                *reference = format!("#/components/schemas/{name}");
            }
            for child in map.values_mut() {
                rewrite_refs(child);
            }
        }
        Value::Array(items) => {
            for child in items {
                rewrite_refs(child);
            }
        }
        _ => {}
    }
}

fn path_params(path: &str) -> Vec<&str> {
    let mut names = Vec::new();
    let mut rest = path;
    while let Some(start) = rest.find('{') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('}') else { break };
        names.push(&after[..end]);
        rest = &after[end + 1..];
    }
    names
}

fn standard_param(name: &str) -> Value {
    let (schema, description) = match name {
        "idx" => (
            json!({ "type": "integer", "minimum": 0 }),
            "Zero-based index of the tab in `GET /tabs`. Indices shift as tabs open and close; prefer the UUID path when you can remember one.",
        ),
        "id" => (
            json!({ "type": "string", "format": "uuid" }),
            "Stable per-tab UUID; it survives renames and other tabs opening or closing.",
        ),
        "key" => (
            json!({ "type": "string" }),
            "Tab selector: either a numeric index or a UUID.",
        ),
        "name" => (
            json!({ "type": "string" }),
            "A file name inside the tab's directory; path separators are refused.",
        ),
        _ => (json!({ "type": "string" }), ""),
    };
    json!({
        "name": name,
        "in": "path",
        "required": true,
        "description": description,
        "schema": schema,
    })
}

#[cfg(test)]
mod tests {
    use super::normalise;

    #[test]
    fn a_rocket_param_becomes_a_document_param() {
        assert_eq!(normalise("/tabs/by-id/<uuid>/view"), "/tabs/by-id/{uuid}/view");
    }

    #[test]
    fn a_catch_all_drops_its_dots() {
        assert_eq!(normalise("/assets/<rel..>"), "/assets/{rel}");
    }

    #[test]
    fn a_plain_path_is_untouched() {
        assert_eq!(normalise("/api/hello"), "/api/hello");
        assert_eq!(normalise("/"), "/");
    }

    #[test]
    fn two_params_in_one_path_both_convert() {
        assert_eq!(normalise("/a/<x>/b/<y>"), "/a/{x}/b/{y}");
    }
}
