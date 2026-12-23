"use strict";
// SPDX-License-Identifier: MPL-2.0
//
// Single chokepoint for browser storage.
//
// Every read/write of localStorage or sessionStorage in the dashboard goes
// through this service. When the underlying storage throws (private mode,
// storage disabled, quota, SSR-ish environments), the service transparently
// falls back to an in-memory map that lives until the page reloads — callers
// never see an exception and never need their own try/catch.
//
// Shared fallback behaviour for the browser front ends: native storage is
// preferred, memory keeps callers working when it is unavailable.
//
// Do NOT touch window.localStorage / window.sessionStorage / document cookies
// directly elsewhere; add a helper here instead.
const storageMemory = {
    local: new Map(),
    session: new Map(),
};
function nativeStorage(backend) {
    return backend === "local" ? window.localStorage : window.sessionStorage;
}
function storageRead(backend, key) {
    try {
        const value = nativeStorage(backend).getItem(key);
        if (value !== null) {
            return value;
        }
    }
    catch {
        // Storage unavailable - fall through to the memory map.
    }
    return storageMemory[backend].get(key) ?? null;
}
function storageWrite(backend, key, value) {
    // Keep the memory copy in sync even when the native write works: a later
    // read after the native storage becomes unavailable (quota hit mid-session)
    // still sees the value.
    storageMemory[backend].set(key, value);
    try {
        nativeStorage(backend).setItem(key, value);
    }
    catch {
        // Memory copy already holds it until reload.
    }
}
function storageRemove(backend, key) {
    storageMemory[backend].delete(key);
    try {
        nativeStorage(backend).removeItem(key);
    }
    catch {
        // Nothing native to remove.
    }
}
const taStorage = {
    /** localStorage-backed (persists across sessions when available). */
    get(key) {
        return storageRead("local", key);
    },
    set(key, value) {
        storageWrite("local", key, value);
    },
    remove(key) {
        storageRemove("local", key);
    },
    /** sessionStorage-backed (per-tab, gone on tab close). */
    sessionGet(key) {
        return storageRead("session", key);
    },
    sessionSet(key, value) {
        storageWrite("session", key, value);
    },
    sessionRemove(key) {
        storageRemove("session", key);
    },
};
/** What `storage.js` hands to `app.js` across the global scope. */
window.TaStorage = { storage: taStorage };
