#!/usr/bin/env node
/**
 * Generate the typed API facade `src/api/api.gen.ts` from `openapi.json`.
 *
 * Operations are grouped by their first OpenAPI tag into a namespace
 * (`api.sources.list()`, `api.workflows.run()`, ...). Each method delegates to
 * the typed fetch primitive with path, query, request body and response types
 * bound from `types.gen.ts`.
 *
 * Generated, never hand-edited: re-run via `bun run openapi:generate`
 * (which regenerates `types.gen.ts`, then this file).
 *
 * Operation names come from OpenAPI `operationId` (`<namespace>.<method>`).
 * The REST heuristic below is only a fallback when an operation has no
 * operationId.
 *
 * Usage:
 *   node scripts/gen-api-facade.mjs            # write api.gen.ts
 *   node scripts/gen-api-facade.mjs --dry-run  # print namespace.name table
 */
import { readFileSync, writeFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { dirname, resolve } from 'node:path';

const __dirname = dirname(fileURLToPath(import.meta.url));
const ROOT = resolve(__dirname, '..');
const SPEC_PATH = resolve(ROOT, 'openapi.json');
const OUT_PATH = resolve(ROOT, 'src/api/api.gen.ts');

const HTTP_METHODS = ['get', 'post', 'patch', 'put', 'delete'];

/**
 * An `operationId` of the form `namespace.method`, both identifier-safe.
 * Anything else falls back to the REST heuristic rather than emitting an
 * invalid TS property.
 */
const OPERATION_ID = /^([A-Za-z][A-Za-z0-9]*(?:\.[A-Za-z][A-Za-z0-9]*)*)\.([A-Za-z][A-Za-z0-9]*)$/;

/**
 * Tags whose lowerCamel form reads badly because they are acronyms.
 * Maps the raw OpenAPI tag to the namespace identifier to use.
 */
const TAG_NAMESPACE = {
    IMAP: 'imap',
};

// Emit a single-quoted TS string literal. Paths + HTTP verbs are URL
// templates / lowercase words, so they never contain a single quote.
function singleQuote(s) {
    return "'" + s + "'";
}

function splitWords(s) {
    return s.replace(/[^A-Za-z0-9]+/g, ' ').trim().split(/\s+/).filter(Boolean);
}

function lowerCamel(s) {
    const words = splitWords(s);
    return words
        .map((w, i) => (i === 0 ? w.charAt(0).toLowerCase() + w.slice(1) : w.charAt(0).toUpperCase() + w.slice(1)))
        .join('');
}

function pascal(s) {
    const words = splitWords(s);
    return words.map((w) => w.charAt(0).toUpperCase() + w.slice(1)).join('');
}

function singular(word) {
    if (/ies$/.test(word)) return word.slice(0, -3) + 'y';
    if (/(ses|xes|zes|ches|shes)$/.test(word)) return word.slice(0, -2);
    if (/s$/.test(word) && !/ss$/.test(word)) return word.slice(0, -1);
    return word;
}

function namespaceFor(tag) {
    return TAG_NAMESPACE[tag] || lowerCamel(tag);
}

/**
 * Derive a method name from the HTTP verb and the path, relative to the
 * namespace's resource word (the leading literal segment when it
 * matches the tag).
 */
function methodNameFor(httpMethod, path, tag) {
    const segs = path.split('/').filter(Boolean);
    const tagWord = lowerCamel(tag);

    // Strip a leading literal segment that names the tag's resource, so
    // `/sources/...` under tag Sources drops the redundant "sources".
    let start = 0;
    if (segs.length > 0 && !segs[0].startsWith('{')) {
        const head = lowerCamel(segs[0]);
        if (singular(head) === singular(tagWord)) {
            start = 1;
        }
    }
    const rest = segs.slice(start);
    const lastIsParam = rest.length > 0 && rest[rest.length - 1].startsWith('{');
    const literals = rest.filter((s) => !s.startsWith('{'));
    let descriptor = literals.map((s) => pascal(s)).join('');

    // When the operation targets a single item (trailing id param),
    // singularise the trailing literal noun: listNotes -> getNote.
    if (lastIsParam && literals.length > 0) {
        const lastLit = literals[literals.length - 1];
        const singLast = pascal(singular(lowerCamel(lastLit)));
        descriptor = literals.slice(0, -1).map((s) => pascal(s)).join('') + singLast;
    }

    let verb;
    switch (httpMethod) {
        case 'get':
            verb = lastIsParam || rest.length === 0 && start === 1 ? null : null;
            // GET: collection -> list, item -> get
            verb = lastIsParam ? 'get' : 'list';
            break;
        case 'post':
            verb = 'create';
            break;
        case 'patch':
            verb = 'update';
            break;
        case 'put':
            verb = 'replace';
            break;
        case 'delete':
            verb = 'delete';
            break;
        default:
            verb = httpMethod;
    }

    // Bare resource root: `GET /sources` -> list, `POST /sources` ->
    // create, `GET/PATCH/DELETE /sources/{id}` -> get/update/delete.
    if (descriptor === '') {
        return verb;
    }
    return verb + descriptor;
}

function loadSpec() {
    return JSON.parse(readFileSync(SPEC_PATH, 'utf8'));
}

function collectOperations(spec) {
    const ops = [];
    for (const [path, methods] of Object.entries(spec.paths)) {
        for (const httpMethod of HTTP_METHODS) {
            const op = methods[httpMethod];
            if (!op || typeof op !== 'object') continue;
            const tag = (op.tags && op.tags[0]) || 'Misc';
            ops.push({ path, httpMethod, tag, operationId: op.operationId || '' });
        }
    }
    // Deterministic order: by namespace, then path, then method.
    ops.sort((a, b) => {
        const na = namespaceFor(a.tag);
        const nb = namespaceFor(b.tag);
        if (na !== nb) return na < nb ? -1 : 1;
        if (a.path !== b.path) return a.path < b.path ? -1 : 1;
        return HTTP_METHODS.indexOf(a.httpMethod) - HTTP_METHODS.indexOf(b.httpMethod);
    });
    return ops;
}

function methodSuffix(httpMethod) {
    // Suffix used to disambiguate a name collision: append the verb.
    return pascal(httpMethod);
}

function buildModel(spec) {
    const ops = collectOperations(spec);
    const namespaces = new Map(); // ns -> Map<name, {path, httpMethod}>

    for (const op of ops) {
        // The declared operationId wins: `operationId:
        // 'repositories.issues'` is the facade location
        // `api.repositories.issues(...)`. A sub-namespace is allowed because
        // an operation can belong to its parent module while living under a
        // sub-path. Only an operation that forgot an operationId falls back to
        // the REST heuristic and inherits its namespace from its OpenAPI tag.
        const declared = OPERATION_ID.exec(op.operationId);
        let nsName;
        let name;
        if (declared) {
            nsName = declared[1];
            name = declared[2];
        } else {
            nsName = namespaceFor(op.tag);
            name = methodNameFor(op.httpMethod, op.path, op.tag);
        }

        if (!namespaces.has(nsName)) namespaces.set(nsName, new Map());
        const bucket = namespaces.get(nsName);

        // Collision resolver, for heuristic fallbacks only: a declared
        // operationId colliding means two attributes claim the same name,
        // which is a spec bug to fix rather than to paper over here.
        if (bucket.has(name)) {
            let candidate = name + methodSuffix(op.httpMethod);
            let n = 2;
            while (bucket.has(candidate)) {
                candidate = name + methodSuffix(op.httpMethod) + n;
                n++;
            }
            name = candidate;
        }
        bucket.set(name, { path: op.path, httpMethod: op.httpMethod });
    }

    // Sort namespaces + method names for stable output.
    return new Map(
        [...namespaces.entries()]
            .sort((a, b) => (a[0] < b[0] ? -1 : 1))
            .map(([ns, methods]) => [ns, new Map([...methods.entries()].sort((a, b) => (a[0] < b[0] ? -1 : 1)))]),
    );
}

// HTTP verb -> the facadeVerbs() binder name. `delete` is a reserved word,
// so the DELETE binder is `del`.
const VERB_BINDER = { get: 'get', post: 'post', put: 'put', patch: 'patch', delete: 'del' };

function emitFactory(model, fnName, namespaceFilter) {
    const lines = [];

    // A filter entry is either a whole namespace ('workflows') or a single
    // operation ('sources.list'). The second form allows a caller to emit a
    // narrow facade without pulling unrelated operations into the bundle.
    const includesMethod = (ns, name) => {
        if (!namespaceFilter) return true;
        return namespaceFilter.includes(ns) || namespaceFilter.includes(ns + '.' + name);
    };

    // Only destructure the binders actually used (no unused local), in
    // canonical verb order.
    const usedVerbs = new Set();
    for (const [ns, methods] of model) {
        for (const [name, { httpMethod }] of methods) {
            if (!includesMethod(ns, name)) continue;
            usedVerbs.add(httpMethod);
        }
    }
    const binders = HTTP_METHODS.filter((v) => usedVerbs.has(v)).map((v) => VERB_BINDER[v]);

    lines.push('export function ' + fnName + '(client: BaseApiClient) {');
    // Each method reads as `verb('/path')`: the verb IS the function, the
    // path is the only argument, and the options + response types infer.
    lines.push('    const { ' + binders.join(', ') + ' } = facadeVerbs(client);');
    lines.push('');
    lines.push('    return {');
    // Namespaces form a tree: `workflows.runs` nests inside `workflows`, which
    // keeps its own operations beside the sub-namespace.
    const tree = new Map();
    for (const [ns, methods] of model) {
        const [head, ...rest] = ns.split('.');
        // Create the branch lazily, so a namespace whose only selected
        // operation is filtered out does not emit an empty object.
        let node = tree.get(head);
        for (const [name, entry] of methods) {
            if (!includesMethod(ns, name)) continue;
            if (!node) {
                node = { methods: new Map(), children: new Map() };
                tree.set(head, node);
            }
            let cursor = node;
            for (const segment of rest) {
                if (!cursor.children.has(segment)) {
                    cursor.children.set(segment, { methods: new Map(), children: new Map() });
                }
                cursor = cursor.children.get(segment);
            }
            cursor.methods.set(name, entry);
        }
    }

    const emitNode = (node, indent) => {
        for (const [name, { path, httpMethod }] of node.methods) {
            lines.push(indent + name + ': ' + VERB_BINDER[httpMethod] + '(' + singleQuote(path) + '),');
        }
        for (const [childName, child] of [...node.children.entries()].sort((a, b) => (a[0] < b[0] ? -1 : 1))) {
            lines.push(indent + childName + ': {');
            emitNode(child, indent + '    ');
            lines.push(indent + '},');
        }
    };

    for (const [ns, node] of [...tree.entries()].sort((a, b) => (a[0] < b[0] ? -1 : 1))) {
        lines.push('        ' + ns + ': {');
        emitNode(node, '            ');
        lines.push('        },');
    }
    lines.push('    };');
    lines.push('}');
    return lines.join('\n');
}

function emit(model) {
    const lines = [];
    lines.push('// SPDX-License-Identifier: MPL-2.0');
    lines.push('// AUTO-GENERATED by scripts/gen-api-facade.mjs - DO NOT EDIT.');
    lines.push('// Run `bun run openapi:generate` to regenerate from the OpenAPI spec.');
    lines.push('//');
    lines.push("// A typed facade over the client's `fetch()` primitive: every method");
    lines.push('// is `verb(path)` (get / post / put / patch / del), binding its path /');
    lines.push('// query params, request body and response to the generated operation');
    lines.push('// types in `types.gen.ts`.');
    lines.push("import { facadeVerbs, type BaseApiClient } from './baseClient';");
    lines.push('');
    lines.push('/** The full typed facade attached to the authenticated `api` client. */');
    lines.push(emitFactory(model, 'createApiFacade', null));
    lines.push('export type ApiFacade = ReturnType<typeof createApiFacade>;');
    lines.push('');
    return lines.join('\n');
}

function main() {
    const dryRun = process.argv.includes('--dry-run');
    const spec = loadSpec();
    const model = buildModel(spec);

    if (dryRun) {
        let total = 0;
        for (const [ns, methods] of model) {
            for (const [name, { path, httpMethod }] of methods) {
                total++;
                console.log(ns + '.' + name + '\t' + httpMethod.toUpperCase() + ' ' + path);
            }
        }
        console.error('total: ' + total + ' methods across ' + model.size + ' namespaces');
        return;
    }

    const out = emit(model);
    writeFileSync(OUT_PATH, out);
    let total = 0;
    for (const methods of model.values()) total += methods.size;
    console.error('wrote ' + OUT_PATH + ' (' + total + ' methods, ' + model.size + ' namespaces)');
}

main();
