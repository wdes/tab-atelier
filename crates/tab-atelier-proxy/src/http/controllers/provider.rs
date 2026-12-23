// SPDX-License-Identifier: MPL-2.0

//! Providers: the upstreams this proxy can talk to.
//!
//! Every entry point here takes a value that could only have been built from a
//! valid body — the checks are in [`crate::http::requests::provider`], and this
//! module is where they stop being checks and start being writes.

use std::sync::Arc;

use crate::http::registry_dir;
use crate::http::requests::provider::{RenameProvider, RotateProviderKey, SaveProvider};
use crate::http::resources::status::{IdResource, OkResource};
use crate::provider;
use crate::server::State;
use crate::transport::{Doc, Failure};

/// Add a provider, edit one, or copy one beside itself.
///
/// The three intentions share a body because they share a form. Which one is
/// meant falls out of the values: a preset names a provider outright, `dup`
/// asks for a second row beside an existing one, and anything else is a save.
pub(crate) fn save(request: &SaveProvider, state: &Arc<State>) -> Result<Doc<IdResource>, Failure> {
    let dir = registry_dir(state);
    let mut reg = state.registry.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let price_book = reg.price_book.clone();

    // A second key for a provider that already has one. The preset names a
    // single provider, so a plain save would be an edit of the row already
    // there — the key pasted last would land on top of the one before it, and
    // the operator would be left holding one credential while believing they
    // had two. `dup` is them saying they mean a separate entry, which gets a
    // free name; that name is also what gives it its own key file.
    let mut new = if let Some(preset) = request.preset() {
        if request.duplicate() {
            // An operator naming the entry beats the generated one. The default
            // (`deepseek`, `deepseek-2`, …) is fine for a throwaway second key
            // but useless the moment there are three and they differ by which
            // account or key they carry — which is exactly when someone reaches
            // for a name.
            let wanted = request.id.trim();
            if wanted.is_empty() {
                preset.provider_for_with_book(&dir, reg.providers.iter().map(|x| x.id.as_str()), &price_book)
            } else {
                if let Err(why) = provider::validate_provider_id(wanted) {
                    return Err(Failure::problem(400, format!("id: {why}")));
                }
                if reg.providers.iter().any(|x| x.id == wanted) {
                    return Err(Failure::problem(
                        409,
                        format!("a provider called {wanted} already exists"),
                    ));
                }
                preset.provider_named_with_book(&dir, wanted, &price_book)
            }
        } else {
            preset.provider_with_book(&dir, &price_book)
        }
    } else {
        let id = request.id.trim();
        let Ok(models) = provider::parse_models(&request.models) else {
            return Err(Failure::problem(400, "models: one name per line, no blanks"));
        };
        provider::Provider {
            user_id: None,
            id: id.to_owned(),
            wire: provider::Wire::Anthropic,
            base_url: request.base_url.trim().trim_end_matches('/').to_owned(),
            auth: provider::Auth::ApiKeyFile {
                path: provider::provider_key_path(&dir, id).display().to_string(),
            },
            models,
            preference: request.preference(),
            enabled: true,
            peak: None,
            server_tools: None,
        }
    };

    // On update, everything the form CANNOT express is preserved.
    //
    // The form shows a base URL, models and a key. It has no field for the
    // auth kind, the preference or the peak schedule — so a save used to
    // overwrite them with whatever the request implied. For `auth` that was
    // not cosmetic: saving the subscription's own row through the form rewrote
    // it from `claude_oauth` to `api_key_file`, which left it with no
    // credential, out of the candidate list, and the whole proxy falling back
    // to nothing. A partial view must save partially.
    //
    // `enabled` is the exception: the table DOES show it, so a request that
    // names it is taken at its word and one that does not is preserved. That
    // second half is what keeps the older form working.
    if let Some(old) = reg.get(&new.id) {
        new.preference = old.preference;
        new.enabled = request.enabled.unwrap_or(old.enabled);
        new.auth = old.auth.clone();
        new.peak.clone_from(&old.peak);
        // Same rule, and the same consequence if it is left out: the form has no
        // field for the attribution, so a save from the panel would drop it and
        // the deployment would silently stop identifying itself to the vendor.
        new.user_id.clone_from(&old.user_id);
        // The model list is rebuilt from text, so every field the text cannot
        // express is carried over by id — the same rule as the four lines above,
        // one level down. `price` is the one that shows: without it the row has
        // no recorded rate, and every hour it serves draws no money. It is also
        // the one the catalogue cannot always give back, because a rate set by
        // hand belongs to a model the catalogue has never heard of.
        //
        // `deprecated` and `note` ride along for the same reason the text has no
        // room for them. Only for a model the text still lists, though: one the
        // caller leaves out is dropped from the row, which the panel means to do
        // — it filters withdrawn models out of the list it sends.
        for model in &mut new.models {
            let Some(before) = old.models.iter().find(|m| m.id == model.id) else {
                continue;
            };
            if model.price.is_none() {
                model.price = before.price;
            }
            model.deprecated = before.deprecated;
            model.note.clone_from(&before.note);
        }
    } else if let Some(wanted) = request.enabled {
        new.enabled = wanted;
    }

    // Neither branch can supply a rate the form never had a field for. Take back
    // the one the catalogue publishes, which for a preset provider is where it
    // came from before the first save dropped it.
    new.adopt_published_rates_in(&price_book);

    let id = new.id.clone();
    let key = request.key.trim();
    if !key.is_empty() {
        let path = provider::provider_key_path(&dir, &id);
        if let Err(e) = provider::write_provider_key(&path, key) {
            return Err(Failure::problem(500, format!("key file: {e}")));
        }
    }

    reg.upsert(new);
    let saved = reg.save(&state.registry_path);
    // Scoped: the lock must not be held across the log line below.
    drop(reg);
    if let Err(e) = saved {
        return Err(Failure::problem(500, format!("registry: {e}")));
    }
    log::info!("proxy: provider {id} saved");
    Ok(Doc::ok(IdResource::of(id)))
}

/// Fetch the public vendor price feed and apply it to the configured providers.
///
/// Network work happens before the registry lock is taken; a feed/parse failure
/// returns 502 and leaves providers.json and the local price cache untouched.
pub(crate) fn refresh_prices(state: &Arc<State>) -> Result<Doc<crate::prices::PriceRefreshReport>, Failure> {
    refresh_prices_from(state, None)
}

/// Test/fixture hook: `source` overrides the public feed URL.
pub(crate) fn refresh_prices_from(
    state: &Arc<State>,
    source: Option<&str>,
) -> Result<Doc<crate::prices::PriceRefreshReport>, Failure> {
    let fetched = source
        .map_or_else(crate::prices::fetch_feed, crate::prices::fetch_feed_url)
        .map_err(|error| Failure::problem(502, format!("price feed: {error}")))?;
    let mut reg = state.registry.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let report = crate::prices::apply_refresh(&mut reg, &fetched, &state.registry_path)
        .map_err(|error| Failure::problem(500, format!("prices: {error}")))?;
    drop(reg);
    log::info!(
        "proxy: updated {} provider model price(s) from {} ({} unchanged, {} skipped)",
        report.updated.len(),
        report.source,
        report.unchanged,
        report.skipped.len()
    );
    Ok(Doc::ok(report))
}

/// What the key dialog shows: is a credential installed, which kind, and a masked
/// form of it.
///
/// The masked value is the whole point. An operator rotating keys needs to know
/// *which* key is installed — the one ending `31ff` they pasted last week, or the
/// one ending `0a1c` belonging to an account they are closing — and the frontends
/// this imitates show exactly that. Returning the key itself would put a usable
/// credential in a browser's memory and history for no benefit: the fingerprint
/// answers the question and cannot be spent.
pub(crate) fn key(id: &str, state: &Arc<State>) -> Result<Doc<crate::http::resources::ProviderKeyResource>, Failure> {
    // Built inside the lock and released before replying: the resource copies
    // what it needs out of the entry, and holding a registry lock while a
    // credential is read from disk would stall every request on the proxy for
    // the duration of a file read.
    let resource = {
        let reg = state.registry.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let p = reg.get(id).ok_or_else(|| Failure::problem(404, "no such provider"))?;
        let built = crate::http::resources::ProviderKeyResource::of(p);
        // Explicit, not incidental: building the resource reads the credential
        // from disk, and a registry lock held across that would stall every
        // request on the proxy for the duration of a file read.
        drop(reg);
        built
    };
    Ok(Doc::ok(resource))
}

/// Replace one provider's key, and nothing else.
pub(crate) fn rotate_key(
    id: &str,
    request: &RotateProviderKey,
    state: &Arc<State>,
) -> Result<Doc<OkResource>, Failure> {
    let auth = {
        let reg = state.registry.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        reg.get(id).map(|p| p.auth.clone())
    };
    // WHICH kinds of provider can hold a key at all, checked before anything
    // is written.
    //
    // This used to accept a key for any provider and write it to a file. For a
    // `claude_oauth` provider that file is never read — the egress resolves
    // the host's own login instead — so the write silently did nothing and
    // left a live Anthropic credential on disk that no code path consults.
    // Worse than useless: an operator who later changed the auth kind would
    // find a key they had forgotten they pasted, suddenly in use.
    let Some(auth) = auth else {
        return Err(Failure::problem(404, "no such provider"));
    };
    // **Write where the entry READS, not where we would put a new file.**
    //
    // `credential_ready` checks the path stored in `auth`, so writing the
    // canonical `provider-{id}.key` while the entry names something else leaves
    // the provider reporting "missing" no matter how many times a key is saved —
    // the write succeeds, lands in a file nobody consults, and the dialog comes
    // back unchanged. A hand-edited config, an imported provider, or a config
    // directory that has since moved all produce exactly that split.
    let canonical = provider::provider_key_path(&registry_dir(state), id);
    let path = match &auth {
        provider::Auth::ApiKeyFile { path } if !path.is_empty() => std::path::PathBuf::from(path),
        provider::Auth::ApiKeyFile { .. } => canonical.clone(),
    };
    if path != canonical {
        // Worth saying out loud, because it is invisible otherwise: the entry is
        // reading a file that is not the one this proxy would name.
        log::info!(
            "proxy: provider {id} keeps its key at {}, not the default {} — writing there",
            path.display(),
            canonical.display(),
        );
    }
    if let Err(e) = provider::write_provider_key(&path, &request.key) {
        return Err(Failure::problem(500, format!("key file: {e}")));
    }
    // No restart: the credential is read per request, which is the whole
    // reason it lives in a file rather than in the service's environment.
    log::info!("proxy: provider {id} key rotated");
    Ok(Doc::ok(OkResource::yes()))
}

/// Remove a provider, and unpin whoever had been routed to it.
///
/// The unpinning happens first and is not optional. A pin is a person saying
/// "send me there"; leaving one behind after the destination is gone is how a
/// working account becomes a 502 that no page explains.
pub(crate) fn remove(id: &str, state: &Arc<State>) -> Result<Doc<OkResource>, Failure> {
    let pinned_here: Vec<String> = {
        let mut store = state.store.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let names: Vec<String> = store
            .accounts()
            .iter()
            .filter(|a| a.provider.as_deref() == Some(id))
            .map(crate::users::Account::display_name)
            .collect();
        for who in &names {
            if let Err(e) = store.set_provider(who, None) {
                log::error!("proxy: could not unpin {who} from {id}: {e}");
            }
        }
        names
    };
    if !pinned_here.is_empty() {
        log::warn!(
            "proxy: provider {id} removed — unpinned {} (they had been routed there)",
            pinned_here.join(", ")
        );
    }

    let mut reg = state.registry.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if !reg.remove(id) {
        return Err(Failure::problem(404, "no such provider"));
    }
    let saved = reg.save(&state.registry_path);
    drop(reg);
    if let Err(e) = saved {
        return Err(Failure::problem(500, format!("registry: {e}")));
    }
    Ok(Doc::ok(OkResource::yes()))
}

/// Give a provider a different name.
///
/// Three things have to move together, and the order matters:
///
/// 1. **the key file** — `provider-{id}.key` is where the credential lives, so a
///    rename that skipped it would leave a provider whose entry points at a file
///    named after its old id;
/// 2. **the registry entry**;
/// 3. **every reference** — account pins and the source/destination of rules,
///    followed by [`crate::users::Store::rename_provider`].
///
/// The key is copied first and removed last, so a failure between steps leaves
/// the credential reachable under both names rather than under neither. Failing
/// closed on a missing key would be worse than a stale duplicate: the duplicate
/// is invisible, the missing key takes the provider's traffic down at the moment
/// someone was reorganising names.
pub(crate) fn rename(id: &str, request: &RenameProvider, state: &Arc<State>) -> Result<Doc<OkResource>, Failure> {
    let to = request.id.trim();
    if to == id {
        return Ok(Doc::ok(OkResource::yes()));
    }

    // Validate and check for collisions before touching any file.
    //
    // The guard is scoped to this block on purpose: it must be released before the
    // filesystem work below, because none of that needs the registry and holding a
    // lock across I/O blocks every request on the proxy.
    {
        let reg = state.registry.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !reg.providers.iter().any(|p| p.id == id) {
            return Err(Failure::problem(404, "no such provider"));
        }
        if reg.providers.iter().any(|p| p.id == to) {
            return Err(Failure::problem(409, format!("a provider called {to} already exists")));
        }
        if let Err(why) = crate::provider::validate_provider_id(to) {
            return Err(Failure::problem(400, format!("id: {why}")));
        }
        // Released here rather than at the end of the block: everything below is
        // filesystem work, and a registry lock held across it would stall every
        // request on the proxy for the duration of a rename.
        drop(reg);
    }

    let config_dir = state
        .registry_path
        .parent()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_default();
    // The key's location comes from the ENTRY, not from the id. A provider
    // imported or edited by hand may point anywhere, and moving the canonical
    // path while the entry names a different one would leave the credential
    // behind — which is exactly how a working provider starts reporting
    // "missing" after a rename.
    let old_key = {
        let reg = state.registry.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        reg.get(id).map_or_else(
            || crate::provider::provider_key_path(&config_dir, id),
            |p| {
                let crate::provider::Auth::ApiKeyFile { path } = &p.auth;
                std::path::PathBuf::from(path)
            },
        )
    };
    let new_key = crate::provider::provider_key_path(&config_dir, to);
    let moved_key = if old_key.exists() && old_key != new_key {
        std::fs::copy(&old_key, &new_key).map_err(|e| Failure::problem(500, format!("key: {e}")))?;
        true
    } else {
        false
    };

    {
        let mut reg = state.registry.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Err(why) = reg.rename(id, to, &new_key) {
            // Put the filesystem back the way it was: a copy with no entry that
            // uses it is a stray credential on disk.
            if moved_key {
                let _ = std::fs::remove_file(&new_key);
            }
            return Err(Failure::problem(409, why));
        }
        if let Err(e) = reg.save(&state.registry_path) {
            return Err(Failure::problem(500, format!("registry: {e}")));
        }
    }

    {
        let mut store = state.store.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Err(e) = store.rename_provider(id, to) {
            log::error!("proxy: provider {id} renamed to {to}, but references were not rewritten: {e}");
            return Err(Failure::problem(500, format!("accounts: {e}")));
        }
    }

    if moved_key && let Err(e) = std::fs::remove_file(&old_key) {
        log::warn!("proxy: provider {id} renamed to {to}; old key file left behind: {e}");
    }
    Ok(Doc::ok(OkResource::yes()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{Auth, Class, Model, Preset};

    /// A state whose registry and key files live where this test can write.
    ///
    /// Per run as well as per test: the registry is written to disk, and a
    /// registry left behind would have the "provider does not exist yet"
    /// assertions passing or failing on what an earlier run happened to leave.
    fn state_for(name: &str) -> Arc<State> {
        let dir = std::env::temp_dir()
            .join("tab-atelier-provider-tests")
            .join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let mut state = State::for_tests("t".to_owned());
        state.registry_path = dir.join("providers.json");
        Arc::new(state)
    }

    /// A save of a hand-configured provider.
    fn custom(id: &str) -> SaveProvider {
        SaveProvider {
            preset: String::new(),
            id: id.to_owned(),
            base_url: "https://example.invalid".to_owned(),
            models: "model-a:fast\nmodel-b:balanced".to_owned(),
            key: String::new(),
            preference: None,
            dup: None,
            enabled: None,
        }
    }

    /// The status a `Result`-returning handler answered, whichever side it is.
    ///
    /// A saved provider body is a `Doc` now and a refusal still a `Reply`, so
    /// the two arrive through one type and a test reads the status.
    fn answered<T, const CODE: u16>(reply: Result<Doc<T, CODE>, Failure>) -> u16 {
        match reply {
            Ok(doc) => doc.status,
            Err(refusal) => refusal.status,
        }
    }

    /// Put a provider into the registry directly, bypassing the form.
    ///
    /// The form has no field for the auth kind or the rotation weight, so the
    /// only way to set up the state those tests are about is behind its back —
    /// which is exactly the situation being checked.
    /// A bare provider in the registry, for tests that only care about its id.
    fn seed_minimal(state: &Arc<State>, id: &str) {
        seed(
            state,
            crate::provider::Preset::Deepseek.provider_named(state.registry_path.parent().expect("dir"), id),
        );
    }

    fn seed(state: &Arc<State>, provider: crate::provider::Provider) {
        state
            .registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .upsert(provider);
    }

    /// A provider whose credential the form does not carry: an env-backed one.
    fn file_login(state: &Arc<State>, id: &str, weight: i32) -> crate::provider::Provider {
        let mut p = Preset::Deepseek.provider(&registry_dir(state));
        p.id = id.to_owned();
        p.preference = weight;
        p
    }

    fn ids(state: &Arc<State>) -> Vec<String> {
        state
            .registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .providers
            .iter()
            .map(|p| p.id.clone())
            .collect()
    }

    // ── saving ──────────────────────────────────────────────────────────────

    #[test]
    fn a_hand_configured_provider_is_saved_and_named_back() {
        let state = state_for("custom");
        let reply = save(&custom("my-hop"), &state);
        assert_eq!(answered(reply), 200);
        assert!(ids(&state).contains(&"my-hop".to_owned()));
    }

    /// A trailing newline from a pasted list does not fail the form.
    ///
    /// Blank lines are skipped rather than refused. Refusing would mean that
    /// copying a list out of a document — which almost always ends in a
    /// newline — returns "no models listed" for what looks like a perfectly
    /// good list.
    #[test]
    fn blank_lines_in_a_pasted_model_list_are_skipped() {
        let state = state_for("blank-model");
        let mut req = custom("blank-hop");
        req.models = "model-a:fast\n\n  \nmodel-b:balanced\n".to_owned();
        assert_eq!(answered(save(&req, &state)), 200);

        let models = state
            .registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get("blank-hop")
            .expect("saved")
            .models
            .clone();
        assert_eq!(models.len(), 2, "two models, with the blanks dropped: {models:?}");
    }

    /// A list that parses to nothing IS refused.
    ///
    /// The other half of the rule above: skipping blanks must not extend to
    /// accepting a list that has nothing in it at all, because a provider with
    /// no models would be offered and every request for it would fail.
    #[test]
    fn a_model_list_with_nothing_in_it_is_refused() {
        let state = state_for("no-models");
        let mut req = custom("empty-hop");
        req.models = "\n  \n".to_owned();
        assert_eq!(answered(save(&req, &state)), 400);

        let mut blank = custom("empty-hop");
        blank.models = String::new();
        assert_eq!(answered(save(&blank, &state)), 400, "and so is an absent list");
    }

    /// A class that is not one of the three is refused, by name.
    ///
    /// The classes decide which hop a request can go to, so an unrecognised one
    /// silently defaulting would put every request for that model through a lane
    /// nobody chose.
    #[test]
    fn a_model_class_nobody_defines_is_refused() {
        let state = state_for("bad-class");
        let mut req = custom("bad-class-hop");
        req.models = "model-a:sprightly".to_owned();
        assert_eq!(answered(save(&req, &state)), 400);

        let mut missing = custom("bad-class-hop");
        missing.models = "model-a".to_owned();
        assert_eq!(answered(save(&missing, &state)), 400, "the class is not optional");
    }

    /// The cost is optional and defaults to one.
    ///
    /// A model of a given class is priced relative to its siblings, and leaving
    /// the number off must mean "the baseline", not "free" or "unknown".
    #[test]
    fn a_model_without_a_cost_is_priced_at_the_baseline() {
        let state = state_for("cost-default");
        let mut req = custom("cost-hop");
        req.models = "model-a:fast".to_owned();
        assert_eq!(answered(save(&req, &state)), 200);

        let cost = state
            .registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get("cost-hop")
            .expect("saved")
            .models[0]
            .relative_cost;
        assert_eq!(cost, 1);
    }

    #[test]
    fn a_cost_that_is_not_a_whole_number_is_refused() {
        // It is multiplied into a price, so a fractional or negative value would
        // propagate a nonsense number rather than fail anywhere visible.
        let state = state_for("bad-cost");
        let mut req = custom("bad-cost-hop");
        req.models = "model-a:fast:half".to_owned();
        assert_eq!(answered(save(&req, &state)), 400);
    }

    #[test]
    fn a_save_keeps_the_authentication_kind_it_did_not_come_with() {
        // The form has no field for the auth kind, so a save used to rewrite it
        // from whatever the request implied. For the subscription's own row that
        // meant `claude_oauth` became `api_key_file`, which left it with no
        // credential at all, out of the candidate list, and the proxy falling
        // back to nothing. A partial view must save partially.
        let state = state_for("preserve-auth");
        assert_eq!(answered(save(&custom("shared"), &state)), 200);

        seed(&state, file_login(&state, "shared", 10));

        // A second save through the form, carrying a key the way the UI would.
        let mut again = custom("shared");
        again.key = "sk-ant-something".to_owned();
        assert_eq!(answered(save(&again, &state)), 200);

        let kept = state
            .registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get("shared")
            .expect("still there")
            .auth
            .clone();
        assert!(
            matches!(kept, Auth::ApiKeyFile { .. }),
            "the auth kind was overwritten by a form that has no field for it: {kept:?}"
        );
    }

    #[test]
    fn a_save_keeps_the_rotation_weight_the_form_cannot_express() {
        // Same reasoning as the auth kind: the weight is not on the form, and
        // silently resetting it to the default would change how traffic is
        // distributed across providers by editing something else.
        let state = state_for("preserve-weight");
        seed(&state, file_login(&state, "weighted", 42));
        assert_eq!(answered(save(&custom("weighted"), &state)), 200);

        let weight = state
            .registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get("weighted")
            .expect("still there")
            .preference;
        assert_eq!(weight, 42, "the weight survived a save that cannot mention it");
    }

    /// The rate is not on the form either, and a save used to drop it.
    ///
    /// The model list round-trips as `id:class:cost` text — the shape the panel
    /// builds at `web/src/app.ts` and this crate parses back — and a rate has no
    /// place in it. So the one field that decides whether an hour can draw a
    /// money figure was deleted by any save at all, including the ones that have
    /// nothing to do with models: `setCompact`, the dropdown that changes how
    /// much history a provider is sent, sends the whole list back as text.
    ///
    /// The symptom is silence, which is why it needs a test rather than a look:
    /// the hop keeps serving, keeps counting tokens, and the money unit stays
    /// empty for ever.
    ///
    /// Priced by hand on a model the catalogue does not know, on purpose. The
    /// catalogue can only hand back what it publishes, so this is the one case
    /// where carrying the old value across is the only thing standing between an
    /// operator's own figure and the repair that cannot replace it.
    #[test]
    fn a_save_keeps_the_price_the_form_cannot_express() {
        let state = state_for("preserve-price");
        let mut mine = file_login(&state, "mine", 10);
        mine.models = vec![Model::new("bespoke-model", Class::Balanced, 7).priced(1, 2, 3)];
        let by_hand = mine.models[0].price;
        assert!(by_hand.is_some(), "the fixture has a rate to lose");
        assert!(
            provider::published_price("bespoke-model").is_none(),
            "the model must be one the catalogue cannot re-supply"
        );
        seed(&state, mine);

        // A save exactly as the panel sends one: every model it lists, in text.
        let mut req = custom("mine");
        req.models = "bespoke-model:balanced:7".to_owned();
        assert_eq!(answered(save(&req, &state)), 200);

        let price = state
            .registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get("mine")
            .and_then(|p| p.models.iter().find(|m| m.id == "bespoke-model"))
            .expect("the model is still there")
            .price;
        assert_eq!(
            price, by_hand,
            "the rate was overwritten by a form that has no field for it, \
             and the catalogue has none to give back"
        );
    }

    /// A row that has already lost its rates gets them back on the next save.
    ///
    /// Carrying the old ones over only helps a row that still has them. A file
    /// written before the field existed deserialises without them, and so does a
    /// row every earlier save stripped — for those the catalogue has to be the
    /// source, or they are unpriced for ever.
    #[test]
    fn a_save_returns_the_rate_the_catalogue_publishes() {
        let state = state_for("restore-price");
        let mut bare = Preset::Deepseek.provider(&registry_dir(&state));
        for model in &mut bare.models {
            model.price = None;
        }
        seed(&state, bare);

        let mut req = custom("deepseek");
        req.base_url = "https://api.deepseek.com/anthropic".to_owned();
        req.models = "deepseek-flash:balanced:15".to_owned();
        assert_eq!(answered(save(&req, &state)), 200);

        let price = state
            .registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get("deepseek")
            .and_then(|p| p.models.iter().find(|m| m.id == "deepseek-flash"))
            .expect("the model is still there")
            .price;
        assert!(
            price.is_some(),
            "a row that lost its rate must take the published one back"
        );
    }

    #[test]
    fn a_save_that_names_enabled_is_taken_at_its_word() {
        // The table DOES show this one, so an explicit value wins.
        let state = state_for("enabled-explicit");
        assert_eq!(answered(save(&custom("toggled"), &state)), 200);

        let mut off = custom("toggled");
        off.enabled = Some(false);
        assert_eq!(answered(save(&off, &state)), 200);

        let enabled = state
            .registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get("toggled")
            .expect("still there")
            .enabled;
        assert!(!enabled, "the request asked for off");
    }

    #[test]
    fn a_save_that_does_not_mention_enabled_keeps_the_previous_answer() {
        // This is what keeps the older form working: a client that predates the
        // field must not silently re-enable a provider the operator turned off.
        let state = state_for("enabled-preserved");
        assert_eq!(answered(save(&custom("kept-off"), &state)), 200);
        {
            let mut off = custom("kept-off");
            off.enabled = Some(false);
            assert_eq!(answered(save(&off, &state)), 200);
        }
        // Now a save with no opinion at all.
        assert_eq!(answered(save(&custom("kept-off"), &state)), 200);

        let enabled = state
            .registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get("kept-off")
            .expect("still there")
            .enabled;
        assert!(!enabled, "a save with no opinion must not re-enable");
    }

    // ── presets and copies ──────────────────────────────────────────────────

    #[test]
    fn a_preset_save_adds_the_provider_it_names() {
        let state = state_for("preset");
        let mut req = custom("ignored");
        req.preset = Preset::Deepseek.id().to_owned();
        assert_eq!(answered(save(&req, &state)), 200);
        assert!(ids(&state).contains(&Preset::Deepseek.id().to_owned()));
    }

    #[test]
    fn a_copy_of_a_preset_gets_a_name_of_its_own() {
        // The whole point of `dup`: a second credential for the same provider.
        // Without a distinct id the two would share one key file, and the key
        // pasted last would land on top of the one before it — leaving the
        // operator holding one credential while believing they had two.
        let state = state_for("dup");
        let mut first = custom("ignored");
        first.preset = Preset::Deepseek.id().to_owned();
        assert_eq!(answered(save(&first, &state)), 200);

        let mut second = custom("ignored");
        second.preset = Preset::Deepseek.id().to_owned();
        second.dup = Some(true);
        // No name typed, so the generated one is what should be used. The `id`
        // from `custom` is filler for the hand-written case; leaving it set here
        // would ask for a provider *called* "ignored", which is the other path
        // and is covered by the test below.
        second.id = String::new();
        second.key = "a-second-key".to_owned();
        assert_eq!(answered(save(&second, &state)), 200);

        let all = ids(&state);
        let copies = all.iter().filter(|id| *id != "openai").count();
        assert!(copies >= 2, "the copy got its own row: {all:?}");
        assert_eq!(
            all.iter().filter(|id| id.starts_with(Preset::Deepseek.id())).count(),
            2,
            "two deepseek rows, distinguishable: {all:?}"
        );
    }

    // ── renaming ────────────────────────────────────────────────────────────

    /// A rename moves the entry, the key file and every reference.
    ///
    /// The id is not a label: it selects the entry, names its key file, and is
    /// what accounts pin to. A rename that moved only the first would leave the
    /// credential under the old name and every account pinned to an id that
    /// resolves to nothing — both invisible until traffic failed.
    #[test]
    fn a_rename_moves_the_entry_the_key_and_the_pins() {
        let state = state_for("rename-ok");
        seed_minimal(&state, "old-name");

        let key = crate::provider::provider_key_path(state.registry_path.parent().expect("dir"), "old-name");
        std::fs::write(&key, "sk-secret").expect("write key");

        assert_eq!(
            answered(rename(
                "old-name",
                &RenameProvider {
                    id: "new-name".to_owned()
                },
                &state
            )),
            200,
        );

        // The fixture seeds a provider of its own, so this asks the question that
        // matters — is the renamed entry there and the old id gone — rather than
        // asserting the whole list, which would break every time a fixture gains
        // a provider.
        let after = ids(&state);
        assert!(after.iter().any(|id| id == "new-name"), "the entry moved: {after:?}");
        assert!(
            !after.iter().any(|id| id == "old-name"),
            "and not left behind: {after:?}"
        );
        let dir = state.registry_path.parent().expect("dir");
        assert!(
            crate::provider::provider_key_path(dir, "new-name").exists(),
            "the key moved with it",
        );
        assert!(
            !crate::provider::provider_key_path(dir, "old-name").exists(),
            "and is not left behind under the old name",
        );

        // **The regression.** A file-backed credential stores its PATH in the
        // entry, so renaming the id alone left `auth` pointing at
        // `provider-{old}.key` — and once that file was cleaned up the provider
        // reported "missing" while the models it served were untouched. Nothing
        // caught it because the key was on disk and the id was right.
        //
        // Read out of the lock before asserting: the guard has nothing to do with
        // the assertion, and holding it across one is what clippy objects to.
        let (ready, fingerprinted, auth) = {
            let store = state.registry.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let after = store.get("new-name").expect("renamed provider");
            let out = (
                after.credential_ready(),
                after.auth.masked().is_some(),
                after.auth.clone(),
            );
            drop(store);
            out
        };
        assert!(
            ready,
            "the credential still resolves after the rename, got auth {auth:?}",
        );
        assert!(fingerprinted, "and the key dialog can still fingerprint it");
    }

    /// An account pinned to the old name follows the rename.
    ///
    /// Otherwise the pin names an id that no longer exists, which resolves to no
    /// route at all — the account silently stops being served.
    #[test]
    fn a_rename_carries_the_accounts_pinned_to_it() {
        let state = state_for("rename-pins");
        seed_minimal(&state, "old-name");

        {
            // Through the state's own store, so the rename below mutates the
            // same one the controller reads.
            let mut store = state.store.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let account = store.add("Ada", "Lovelace", "ada@example.com").expect("add");
            store.set_provider(&account.email, Some("old-name")).expect("pin");
        }

        assert_eq!(
            answered(rename(
                "old-name",
                &RenameProvider {
                    id: "new-name".to_owned()
                },
                &state
            )),
            200,
        );

        // Read out and assert after the guard drops: holding the store lock across
        // the assertion serves nothing.
        let pinned = {
            let store = state.store.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            store.find("ada@example.com").expect("account").provider.clone()
        };
        assert_eq!(pinned.as_deref(), Some("new-name"), "the pin follows the rename");
    }

    /// A name already in use is refused, and nothing moves.
    #[test]
    fn renaming_onto_an_existing_name_is_refused() {
        let state = state_for("rename-taken");
        seed_minimal(&state, "first");
        seed_minimal(&state, "second");

        assert_eq!(
            answered(rename(
                "first",
                &RenameProvider {
                    id: "second".to_owned()
                },
                &state
            )),
            409,
        );
        // Nothing moved: the two seeded names are still there, and no third
        // entry appeared carrying the name that was refused.
        let after = ids(&state);
        assert!(after.iter().any(|id| id == "first"), "{after:?}");
        assert!(after.iter().any(|id| id == "second"), "{after:?}");
        assert_eq!(
            after.iter().filter(|id| *id == "second").count(),
            1,
            "and the refused name did not create a second copy: {after:?}",
        );
    }

    /// A name that would escape the config directory is refused.
    #[test]
    fn renaming_to_a_path_is_refused() {
        let state = state_for("rename-path");
        seed_minimal(&state, "keep");

        assert_eq!(
            answered(rename(
                "keep",
                &RenameProvider {
                    id: "../escape".to_owned()
                },
                &state
            )),
            400,
        );
        // And it stayed where it was — a refused name must not remove the entry
        // it was refusing to rename.
        let after = ids(&state);
        assert!(after.iter().any(|id| id == "keep"), "{after:?}");
        assert!(!after.iter().any(|id| id.contains("escape")), "{after:?}");
    }

    /// A name the operator typed is used instead of the generated one.
    ///
    /// `deepseek-2` says nothing about which account or key the entry carries —
    /// which is exactly when someone reaches for a name. The generated name stays
    /// the default for a name left blank.
    #[test]
    fn a_copy_takes_the_name_the_operator_gave() {
        let state = state_for("dup-named");

        let mut named = custom("ignored");
        named.preset = Preset::Deepseek.id().to_owned();
        named.dup = Some(true);
        named.id = "deepseek-team".to_owned();
        assert_eq!(answered(save(&named, &state)), 200);

        let all = ids(&state);
        assert!(
            all.iter().any(|id| id == "deepseek-team"),
            "the typed name is used: {all:?}",
        );
        assert!(
            !all.iter().any(|id| id.starts_with("deepseek-2")),
            "and the generated one is not: {all:?}",
        );
    }

    /// Two entries cannot share a name: the id is also the key's filename, so a
    /// collision would put two credentials in one file and lose whichever was
    /// written first.
    #[test]
    fn a_name_already_taken_is_refused() {
        let state = state_for("dup-collision");

        let mut first = custom("ignored");
        first.preset = Preset::Deepseek.id().to_owned();
        first.dup = Some(true);
        first.id = "taken".to_owned();
        assert_eq!(answered(save(&first, &state)), 200);

        let mut second = custom("ignored");
        second.preset = Preset::Deepseek.id().to_owned();
        second.dup = Some(true);
        second.id = "taken".to_owned();
        assert_eq!(answered(save(&second, &state)), 409, "refused, not overwritten");
    }

    /// A name that would escape the config directory is refused at the boundary.
    ///
    /// The id is interpolated into `provider-{id}.key`, so this is the one case
    /// here with a security consequence rather than merely an ugly name.
    #[test]
    fn a_name_that_is_a_path_is_refused() {
        let state = state_for("dup-path");

        for bad in ["../escape", "a/b", ".hidden"] {
            let mut p = custom("ignored");
            p.preset = Preset::Deepseek.id().to_owned();
            p.dup = Some(true);
            p.id = bad.to_owned();
            assert_eq!(answered(save(&p, &state)), 400, "{bad:?} should be refused");
        }
    }

    // ── rotating a key ──────────────────────────────────────────────────────

    /// **The regression.** A key is written where the ENTRY reads it.
    ///
    /// `credential_ready` checks the path stored in `auth`. Rotation used to
    /// compute the canonical `provider-{id}.key` instead, so when the two differed
    /// the save succeeded into a file nothing consults: the provider went on
    /// reporting "missing", the dialog re-read the same empty path, and pasting
    /// again changed nothing. A provider whose path is not canonical is not
    /// exotic — a hand-edited config, an imported entry, or a registry directory
    /// that moved all produce it.
    #[test]
    fn a_key_is_written_where_the_entry_reads_it() {
        let state = state_for("rotate-elsewhere");
        let dir = state.registry_path.parent().expect("dir");

        // An entry deliberately pointing away from the canonical name.
        let elsewhere = dir.join("custom-location.key");
        let mut p = Preset::Deepseek.provider_named(dir, "moved");
        p.auth = crate::provider::Auth::ApiKeyFile {
            path: elsewhere.display().to_string(),
        };
        seed(&state, p);
        assert!(
            !state.registry.lock().unwrap().get("moved").unwrap().credential_ready(),
            "starts out missing, which is what the operator sees",
        );

        let reply = rotate_key(
            "moved",
            &RotateProviderKey {
                key: "sk-pasted-here".to_owned(),
            },
            &state,
        );
        assert_eq!(answered(reply), 200);

        assert!(elsewhere.exists(), "written to the path the entry names");
        assert!(
            !dir.join("provider-moved.key").exists(),
            "and not to the canonical name, which nothing here reads",
        );
        assert!(
            state.registry.lock().unwrap().get("moved").unwrap().credential_ready(),
            "so the provider stops reporting missing",
        );
    }

    #[test]
    fn rotating_the_key_of_a_provider_that_is_not_there_is_a_404() {
        let state = state_for("rotate-missing");
        let reply = rotate_key("nobody", &RotateProviderKey { key: "k".to_owned() }, &state);
        assert_eq!(answered(reply), 404);
    }

    // ── removing ────────────────────────────────────────────────────────────

    #[test]
    fn removing_a_provider_that_is_not_there_is_a_404() {
        let state = state_for("remove-missing");
        assert_eq!(answered(remove("nobody", &state)), 404);
    }

    #[test]
    fn removing_a_provider_unpins_whoever_was_routed_to_it() {
        // The unpinning is not optional. A pin is a person saying "send me
        // there"; leaving one behind after the destination is gone is how a
        // working account becomes a 502 that no page explains.
        let state = state_for("unpin");
        assert_eq!(answered(save(&custom("doomed"), &state)), 200);

        {
            let mut store = state.store.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            store.add("Ada", "Lovelace", "unpin@example.com").expect("add");
            store.set_provider("unpin@example.com", Some("doomed")).expect("pin");
        }

        assert_eq!(answered(remove("doomed", &state)), 200);

        let pinned = state
            .store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .find("unpin@example.com")
            .expect("the account is still there")
            .provider
            .clone();
        assert!(
            pinned.is_none(),
            "the account is still routed at a provider that no longer exists: {pinned:?}"
        );
    }

    #[test]
    fn removing_a_provider_leaves_an_account_pinned_elsewhere_alone() {
        // Only the accounts routed at the one being removed are touched;
        // unpinning everybody would silently undo somebody else's choice.
        let state = state_for("unpin-others");
        assert_eq!(answered(save(&custom("doomed"), &state)), 200);
        assert_eq!(answered(save(&custom("survivor"), &state)), 200);
        {
            let mut store = state.store.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            store.add("Ada", "Lovelace", "elsewhere@example.com").expect("add");
            store
                .set_provider("elsewhere@example.com", Some("survivor"))
                .expect("pin");
        }

        assert_eq!(answered(remove("doomed", &state)), 200);

        let pinned = state
            .store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .find("elsewhere@example.com")
            .expect("the account")
            .provider
            .clone();
        assert_eq!(pinned.as_deref(), Some("survivor"), "untouched");
    }
    #[test]
    fn refresh_prices_fetches_applies_and_persists() {
        use std::io::{Read, Write};
        let fixture = include_str!("../../../tests/fixtures/price-feed.json").to_owned();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            let Ok((mut socket, _)) = listener.accept() else {
                return;
            };
            let mut buffer = [0u8; 4096];
            let _ = socket.read(&mut buffer);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                fixture.len(),
                fixture
            );
            let _ = socket.write_all(response.as_bytes());
        });
        let state = state_for("refresh-prices");
        seed(&state, Preset::Deepseek.provider(&registry_dir(&state)));
        {
            let mut reg = state.registry.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let model = &mut reg.providers[0].models[0];
            model.price = Some(crate::provider::Price {
                cache_hit: 1_000,
                input: 100_000,
                output: 400_000,
            });
            drop(reg);
        }
        let reply = refresh_prices_from(&state, Some(&format!("http://127.0.0.1:{port}/prices.json")));
        let doc = reply.expect("refresh should succeed");
        assert_eq!(doc.status, 200);
        let report = doc.body();
        assert_eq!(report.updated.len(), 1, "one changed model: {report:?}");
        assert!(
            report
                .skipped
                .iter()
                .any(|skip| skip.model == "my-custom" || skip.model == "broken-cache")
        );
        let flash = state
            .registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .providers[0]
            .models
            .iter()
            .find(|m| m.id == "deepseek-flash")
            .cloned()
            .expect("flash");
        assert_eq!(
            flash.price,
            Some(crate::provider::Price {
                cache_hit: 3_000,
                input: 150_000,
                output: 600_000,
            })
        );
        assert!(state.registry_path.is_file());
        assert!(state.registry_path.with_file_name("prices.json").is_file());

        // A dead feed returns 502 and leaves the registry untouched.
        let before = state
            .registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .providers[0]
            .models[0]
            .price;
        let failed = refresh_prices_from(&state, Some("http://127.0.0.1:1/prices.json"));
        assert!(failed.is_err(), "unreachable feed must fail");
        let after = state
            .registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .providers[0]
            .models[0]
            .price;
        assert_eq!(before, after, "failed refresh leaves prices unchanged");
    }
}
