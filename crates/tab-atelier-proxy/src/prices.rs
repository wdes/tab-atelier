// SPDX-License-Identifier: MPL-2.0

//! Vendor price catalogue and live refresh.
//!
//! Preset rates live in `assets/preset-prices.json` (generated from the
//! `AICostBudget` GitHub dataset) rather than in Rust literals. A running proxy
//! can fetch the same public feed on demand and write a local overlay at
//! `<config>/prices.json`, which is merged over the embedded fallback.

use crate::provider::{Price, Registry, host_of};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;
use tab_atelier_api::schemars;

/// Default public feed (GitHub Pages, static API).
pub const DEFAULT_FEED_URL: &str = "https://aicostbudget.github.io/ai-api-pricing-data/api/v1/prices.json";
/// Raw GitHub fallback for the same file.
pub const FALLBACK_FEED_URL: &str =
    "https://raw.githubusercontent.com/aicostbudget/ai-api-pricing-data/main/api/v1/prices.json";
/// Dataset repository (for attribution links).
pub const SOURCE_URL: &str = "https://github.com/aicostbudget/ai-api-pricing-data";
pub const SOURCE_NAME: &str = "aicostbudget/ai-api-pricing-data";
pub const LICENSE: &str = "CC BY 4.0";
/// Upper bound for a feed response. `prices.json` is about 2 MB today.
pub const MAX_FEED_BYTES: u64 = 8 * 1024 * 1024;
const FEED_TIMEOUT: Duration = Duration::from_secs(20);
const EMBEDDED: &str = include_str!("../assets/preset-prices.json");

/// Normalized price book: vendor -> model -> micro-USD per 1M tokens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PriceCatalogue {
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub source_url: String,
    #[serde(default)]
    pub license: String,
    #[serde(default)]
    pub generated_at: String,
    #[serde(default)]
    pub last_verified_at: String,
    #[serde(default)]
    pub prices: BTreeMap<String, BTreeMap<String, Price>>,
}

impl Default for PriceCatalogue {
    fn default() -> Self {
        Self {
            source: SOURCE_NAME.to_owned(),
            source_url: SOURCE_URL.to_owned(),
            license: LICENSE.to_owned(),
            generated_at: String::new(),
            last_verified_at: String::new(),
            prices: BTreeMap::new(),
        }
    }
}

static EMBEDDED_CATALOGUE: OnceLock<PriceCatalogue> = OnceLock::new();

fn embedded_catalogue() -> &'static PriceCatalogue {
    EMBEDDED_CATALOGUE.get_or_init(|| serde_json::from_str(EMBEDDED).expect("embedded preset-prices.json is valid"))
}

/// A merged view of the embedded catalogue plus an optional local overlay.
#[derive(Debug, Clone)]
pub struct PriceBook {
    catalogue: PriceCatalogue,
}

impl Default for PriceBook {
    fn default() -> Self {
        Self::builtin()
    }
}

impl PriceBook {
    /// The embedded fallback catalogue (compiled into the binary).
    #[must_use]
    pub fn builtin() -> Self {
        Self {
            catalogue: embedded_catalogue().clone(),
        }
    }

    /// Embedded catalogue overlaid with `<config>/prices.json`, when present.
    ///
    /// A corrupt overlay is ignored (with a warning) rather than taking the
    /// proxy down: the embedded fallback is still valid.
    #[must_use]
    pub fn from_config(path: Option<&Path>) -> Self {
        let mut book = Self::builtin();
        let Some(path) = path else {
            return book;
        };
        let Ok(text) = std::fs::read_to_string(path) else {
            return book;
        };
        match serde_json::from_str::<PriceCatalogue>(&text) {
            Ok(overlay) => {
                book.merge(&overlay);
                book
            }
            Err(error) => {
                log::warn!("prices: ignoring invalid {}: {error}", path.display());
                book
            }
        }
    }

    #[must_use]
    pub const fn from_catalogue(catalogue: PriceCatalogue) -> Self {
        Self { catalogue }
    }

    /// Merge another catalogue over this one (its metadata and models win per
    /// vendor/model; models it does not mention stay).
    pub fn merge(&mut self, overlay: &PriceCatalogue) {
        if !overlay.source.is_empty() {
            self.catalogue.source.clone_from(&overlay.source);
        }
        if !overlay.source_url.is_empty() {
            self.catalogue.source_url.clone_from(&overlay.source_url);
        }
        if !overlay.license.is_empty() {
            self.catalogue.license.clone_from(&overlay.license);
        }
        if !overlay.generated_at.is_empty() {
            self.catalogue.generated_at.clone_from(&overlay.generated_at);
        }
        if !overlay.last_verified_at.is_empty() {
            self.catalogue.last_verified_at.clone_from(&overlay.last_verified_at);
        }
        for (vendor, models) in &overlay.prices {
            self.catalogue
                .prices
                .entry(vendor.clone())
                .or_default()
                .extend(models.iter().map(|(id, price)| (id.clone(), *price)));
        }
    }

    #[must_use]
    pub const fn catalogue(&self) -> &PriceCatalogue {
        &self.catalogue
    }

    #[must_use]
    pub fn price(&self, vendor: &str, model_id: &str) -> Option<Price> {
        self.catalogue
            .prices
            .get(vendor)
            .and_then(|models| models.get(model_id))
            .copied()
    }

    #[must_use]
    pub fn vendor_models(&self, vendor: &str) -> Option<&BTreeMap<String, Price>> {
        self.catalogue.prices.get(vendor)
    }

    /// Map a configured provider's base URL to the dataset vendor id.
    #[must_use]
    pub fn vendor_for_base_url(base_url: &str) -> Option<&'static str> {
        match host_of(base_url).split(':').next().unwrap_or("") {
            "api.deepseek.com" => Some("deepseek"),
            "api.openai.com" => Some("openai"),
            _ => None,
        }
    }

    /// Routing weight derived from the miss-input rate (cents per 1M).
    #[must_use]
    pub fn relative_cost(price: Price) -> u32 {
        (price.input / 10_000).max(1)
    }
}

/// One model record skipped while normalizing a feed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, tab_atelier_api::schemars::JsonSchema)]
pub struct PriceSkip {
    pub provider: String,
    pub model: String,
    pub reason: String,
}

/// Result of fetching and normalizing the public feed.
#[derive(Debug, Clone)]
pub struct FetchedFeed {
    pub catalogue: PriceCatalogue,
    pub skipped: Vec<PriceSkip>,
}

#[derive(Debug, Deserialize)]
struct RawFeed {
    #[serde(default)]
    generated_at: String,
    #[serde(default)]
    last_verified_at: String,
    #[serde(default)]
    models: Vec<RawModel>,
}

#[derive(Debug, Deserialize)]
struct RawModel {
    #[serde(default)]
    provider_id: String,
    #[serde(default)]
    model_id: String,
    #[serde(default)]
    pricing: Option<RawPricing>,
    #[serde(default)]
    time_pricing: Option<RawTimePricing>,
}

#[derive(Debug, Deserialize)]
struct RawTimePricing {
    #[serde(default)]
    default_period_id: Option<String>,
    #[serde(default)]
    periods: Vec<RawPeriod>,
}

#[derive(Debug, Deserialize)]
struct RawPeriod {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    is_default: Option<bool>,
    #[serde(default)]
    pricing: Option<RawPricing>,
}

#[derive(Debug, Deserialize)]
struct RawPricing {
    #[serde(default)]
    input: Option<f64>,
    #[serde(default)]
    output: Option<f64>,
    #[serde(default)]
    cached_input: Option<f64>,
    #[serde(default)]
    currency: Option<String>,
    #[serde(default)]
    unit: Option<String>,
}

fn base_pricing(model: &RawModel) -> Option<&RawPricing> {
    if let Some(time) = &model.time_pricing
        && !time.periods.is_empty()
    {
        let by_id = time
            .default_period_id
            .as_deref()
            .and_then(|id| time.periods.iter().find(|period| period.id.as_deref() == Some(id)));
        let by_flag = time.periods.iter().find(|period| period.is_default == Some(true));
        let off_peak = time
            .periods
            .iter()
            .find(|period| period.id.as_deref() == Some("off_peak"));
        if let Some(period) = by_id.or(by_flag).or(off_peak)
            && period.pricing.is_some()
        {
            return period.pricing.as_ref();
        }
    }
    model.pricing.as_ref()
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn to_micros(value: f64, field: &str) -> Result<u32, String> {
    if !value.is_finite() || value < 0.0 {
        return Err(format!("{field} is not a finite non-negative number"));
    }
    let micros = (value * 1_000_000.0).round();
    if micros > f64::from(u32::MAX) {
        return Err(format!("{field} is out of range"));
    }
    Ok(micros as u32)
}

fn normalize_pricing(pricing: &RawPricing) -> Result<Price, String> {
    if let Some(currency) = pricing.currency.as_deref()
        && !currency.eq_ignore_ascii_case("USD")
    {
        return Err(format!("unsupported currency {currency}"));
    }
    if let Some(unit) = pricing.unit.as_deref()
        && !unit.to_ascii_lowercase().contains("1m")
    {
        return Err(format!("unsupported unit {unit}"));
    }
    let input = pricing.input.ok_or_else(|| "missing input price".to_owned())?;
    let output = pricing.output.ok_or_else(|| "missing output price".to_owned())?;
    let cached = pricing
        .cached_input
        .ok_or_else(|| "missing cached_input price".to_owned())?;
    let input = to_micros(input, "input")?;
    let output = to_micros(output, "output")?;
    let cache_hit = to_micros(cached, "cached_input")?;
    if input == 0 || output == 0 {
        return Err("input and output rates must be positive".to_owned());
    }
    if cache_hit > input {
        return Err("cached_input exceeds input".to_owned());
    }
    Ok(Price {
        cache_hit,
        input,
        output,
    })
}

/// Parse a raw dataset feed into the normalized catalogue.
///
/// Only vendors the proxy knows how to price (`deepseek`, `openai`) and rows
/// with a complete, sane rate triple are accepted; bad rows are reported in
/// `skipped` rather than guessed or zeroed.
/// # Errors
/// Returns an error when the JSON does not parse or contains no usable model
/// prices.
pub fn parse_feed(body: &str) -> Result<FetchedFeed, String> {
    let raw: RawFeed = serde_json::from_str(body).map_err(|error| format!("parse feed: {error}"))?;
    let mut prices: BTreeMap<String, BTreeMap<String, Price>> = BTreeMap::new();
    let mut skipped = Vec::new();
    for model in &raw.models {
        let provider = model.provider_id.trim().to_ascii_lowercase();
        let model_id = model.model_id.trim().to_owned();
        if !matches!(provider.as_str(), "deepseek" | "openai") {
            skipped.push(PriceSkip {
                provider,
                model: model_id,
                reason: "unsupported provider".to_owned(),
            });
            continue;
        }
        if model_id.is_empty() {
            skipped.push(PriceSkip {
                provider,
                model: model_id,
                reason: "missing model id".to_owned(),
            });
            continue;
        }
        let Some(pricing) = base_pricing(model) else {
            skipped.push(PriceSkip {
                provider,
                model: model_id,
                reason: "no pricing".to_owned(),
            });
            continue;
        };
        match normalize_pricing(pricing) {
            Ok(price) => {
                prices.entry(provider).or_default().insert(model_id, price);
            }
            Err(reason) => skipped.push(PriceSkip {
                provider,
                model: model_id,
                reason,
            }),
        }
    }
    if prices.is_empty() {
        return Err("feed contained no usable model prices".to_owned());
    }
    Ok(FetchedFeed {
        catalogue: PriceCatalogue {
            source: SOURCE_NAME.to_owned(),
            source_url: SOURCE_URL.to_owned(),
            license: LICENSE.to_owned(),
            generated_at: raw.generated_at,
            last_verified_at: raw.last_verified_at,
            prices,
        },
        skipped,
    })
}

fn feed_urls() -> Vec<String> {
    if let Ok(override_url) = std::env::var("TAB_ATELIER_PROXY_PRICES_URL") {
        let trimmed = override_url.trim();
        if !trimmed.is_empty() {
            return vec![trimmed.to_owned()];
        }
    }
    vec![DEFAULT_FEED_URL.to_owned(), FALLBACK_FEED_URL.to_owned()]
}

fn fetch_one(agent: &ureq::Agent, url: &str) -> Result<String, String> {
    let local_http = url.starts_with("http://127.0.0.1:");
    if !url.starts_with("https://") && !local_http {
        return Err(format!("{url}: only HTTPS pricing feeds are accepted"));
    }
    let mut response = agent
        .get(url)
        .config()
        .timeout_global(Some(FEED_TIMEOUT))
        .build()
        .header("User-Agent", crate::egress::USER_AGENT)
        .call()
        .map_err(|error| format!("{url}: {error}"))?;
    let status = response.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(format!("{url}: HTTP {status}"));
    }
    response
        .body_mut()
        .with_config()
        .limit(MAX_FEED_BYTES)
        .read_to_string()
        .map_err(|error| format!("{url}: {error}"))
}

fn fetch_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_global(Some(FEED_TIMEOUT))
        .http_status_as_error(false)
        .build()
        .new_agent()
}

/// Fetch and normalize one explicit feed URL (mirrors/tests).
/// # Errors
/// Returns an error when the URL is rejected, the HTTP request fails or the
/// body is not a valid feed.
pub fn fetch_feed_url(url: &str) -> Result<FetchedFeed, String> {
    let body = fetch_one(&fetch_agent(), url)?;
    parse_feed(&body).map_err(|error| format!("{url}: {error}"))
}

/// Fetch and normalize the public price feed (GitHub Pages, raw fallback, or
/// `TAB_ATELIER_PROXY_PRICES_URL` for mirrors/tests).
/// # Errors
/// Returns an error when every candidate URL fails to fetch or parse.
pub fn fetch_feed() -> Result<FetchedFeed, String> {
    let agent = fetch_agent();
    let mut errors = Vec::new();
    for url in feed_urls() {
        match fetch_one(&agent, &url) {
            Ok(body) => match parse_feed(&body) {
                Ok(feed) => return Ok(feed),
                Err(error) => errors.push(format!("{url}: {error}")),
            },
            Err(error) => errors.push(error),
        }
    }
    Err(format!("price feed unavailable: {}", errors.join("; ")))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, tab_atelier_api::schemars::JsonSchema)]
pub struct PriceChange {
    pub provider: String,
    pub vendor: String,
    pub model: String,
    pub old: Option<Price>,
    pub new: Price,
}

/// Result returned to the dashboard after a price refresh.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, tab_atelier_api::schemars::JsonSchema)]
pub struct PriceRefreshReport {
    pub source: String,
    pub source_url: String,
    pub license: String,
    pub generated_at: String,
    pub last_verified_at: String,
    pub updated: Vec<PriceChange>,
    pub unchanged: usize,
    pub skipped: Vec<PriceSkip>,
    pub providers_without_source: Vec<String>,
}

/// Apply a fetched catalogue to the configured providers and persist both
/// `providers.json` and the local `<config>/prices.json` overlay.
///
/// Historical usage is untouched: bucket costs were recorded when the tokens
/// were consumed; only future routing/pricing reads the new rates.
///
/// # Errors
/// Returns an error when `providers.json` or the overlay cannot be written.
pub fn apply_refresh(
    registry: &mut Registry,
    fetched: &FetchedFeed,
    registry_path: &Path,
) -> Result<PriceRefreshReport, String> {
    let mut candidate = registry.clone();
    let mut updated = Vec::new();
    let mut unchanged = 0usize;
    let mut skipped = fetched.skipped.clone();
    let mut providers_without_source = Vec::new();

    for provider in &mut candidate.providers {
        let Some(vendor) = PriceBook::vendor_for_base_url(&provider.base_url) else {
            providers_without_source.push(provider.id.clone());
            continue;
        };
        for model in &mut provider.models {
            if model.deprecated {
                skipped.push(PriceSkip {
                    provider: provider.id.clone(),
                    model: model.id.clone(),
                    reason: "deprecated model".to_owned(),
                });
                continue;
            }
            let Some(new_price) = fetched
                .catalogue
                .prices
                .get(vendor)
                .and_then(|models| models.get(&model.id))
                .copied()
            else {
                skipped.push(PriceSkip {
                    provider: provider.id.clone(),
                    model: model.id.clone(),
                    reason: "not in price feed".to_owned(),
                });
                continue;
            };
            if model.price == Some(new_price) {
                unchanged += 1;
                continue;
            }
            let old = model.price;
            model.price = Some(new_price);
            model.relative_cost = PriceBook::relative_cost(new_price);
            updated.push(PriceChange {
                provider: provider.id.clone(),
                vendor: vendor.to_owned(),
                model: model.id.clone(),
                old,
                new: new_price,
            });
        }
    }

    candidate.price_book = PriceBook::from_catalogue(fetched.catalogue.clone());
    candidate
        .save(registry_path)
        .map_err(|error| format!("save providers: {error}"))?;
    write_overlay(&fetched.catalogue, &registry_path.with_file_name("prices.json"))?;
    *registry = candidate;

    Ok(PriceRefreshReport {
        source: fetched.catalogue.source.clone(),
        source_url: fetched.catalogue.source_url.clone(),
        license: fetched.catalogue.license.clone(),
        generated_at: fetched.catalogue.generated_at.clone(),
        last_verified_at: fetched.catalogue.last_verified_at.clone(),
        updated,
        unchanged,
        skipped,
        providers_without_source,
    })
}

fn write_overlay(catalogue: &PriceCatalogue, path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| format!("create {}: {error}", parent.display()))?;
    }
    let json = serde_json::to_string_pretty(catalogue).map_err(|error| error.to_string())?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json).map_err(|error| format!("write {}: {error}", tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, path).map_err(|error| format!("rename into {}: {error}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{Auth, Class, Model, Preset, Provider, Wire, published_price};

    const FEED: &str = include_str!("../tests/fixtures/price-feed.json");

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("ta-prices-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn embedded_catalogue_replaces_preset_price_literals() {
        let book = PriceBook::builtin();
        assert_eq!(
            book.price("deepseek", "deepseek-flash"),
            Some(Price {
                cache_hit: 3_000,
                input: 150_000,
                output: 600_000,
            })
        );
        assert_eq!(
            book.price("openai", "gpt-5.6-sol"),
            Some(Price {
                cache_hit: 500_000,
                input: 5_000_000,
                output: 30_000_000,
            })
        );
        let flash = Preset::Deepseek
            .models()
            .into_iter()
            .find(|m| m.id == "deepseek-flash")
            .expect("flash model");
        assert_eq!(flash.price, book.price("deepseek", "deepseek-flash"));
        assert_eq!(flash.relative_cost, 15);
        let sol = Preset::Openai
            .models()
            .into_iter()
            .find(|m| m.id == "gpt-5.6-sol")
            .expect("sol model");
        assert_eq!(sol.relative_cost, 500);
        assert_eq!(published_price("gpt-5.6-sol"), book.price("openai", "gpt-5.6-sol"));
    }

    #[test]
    fn feed_normalizes_off_peak_base_and_reports_bad_rows() {
        let feed = parse_feed(FEED).expect("parse fixture");
        assert_eq!(feed.catalogue.source, SOURCE_NAME);
        assert_eq!(feed.catalogue.license, LICENSE);
        assert_eq!(
            feed.catalogue.prices["deepseek"]["deepseek-flash"],
            Price {
                cache_hit: 3_000,
                input: 150_000,
                output: 600_000,
            }
        );
        assert_eq!(
            feed.catalogue.prices["openai"]["gpt-5.6-sol"],
            Price {
                cache_hit: 500_000,
                input: 5_000_000,
                output: 30_000_000,
            }
        );
        assert!(
            feed.skipped
                .iter()
                .any(|skip| skip.model == "broken-cache" && skip.reason.contains("exceeds"))
        );
        assert!(
            feed.skipped
                .iter()
                .any(|skip| skip.provider == "other" && skip.reason.contains("unsupported"))
        );
    }

    #[test]
    fn malformed_feed_is_refused_rather_than_zeroing_prices() {
        assert!(
            parse_feed(r#"{"models":[{"provider_id":"openai","model_id":"x","pricing":{"input":1,"output":2}}]}"#)
                .is_err()
        );
        assert!(parse_feed("not json").is_err());
        assert!(parse_feed(r#"{"models":[]}"#).is_err());
    }

    #[test]
    fn vendor_mapping_only_accepts_known_hosts() {
        assert_eq!(
            PriceBook::vendor_for_base_url("https://api.deepseek.com/anthropic"),
            Some("deepseek")
        );
        assert_eq!(
            PriceBook::vendor_for_base_url("https://api.openai.com/v1"),
            Some("openai")
        );
        assert_eq!(PriceBook::vendor_for_base_url("https://example.com/v1"), None);
    }

    #[test]
    fn refresh_updates_provider_models_persists_overlay_and_keeps_custom_models() {
        let dir = temp_dir("refresh");
        let registry_path = dir.join("providers.json");
        let mut registry = Registry::default();
        registry.providers.push(Provider {
            user_id: None,
            id: "deepseek".to_owned(),
            wire: Wire::Anthropic,
            base_url: "https://api.deepseek.com/anthropic".to_owned(),
            auth: Auth::ApiKeyFile {
                path: dir.join("deepseek.key").display().to_string(),
            },
            models: vec![
                Model {
                    price: Some(Price {
                        cache_hit: 1_000,
                        input: 100_000,
                        output: 400_000,
                    }),
                    ..Model::new("deepseek-flash", Class::Balanced, 10)
                },
                Model::new("my-custom", Class::Fast, 5),
            ],
            preference: 0,
            enabled: true,
            peak: None,
            server_tools: None,
        });
        let fetched = parse_feed(FEED).expect("fixture");
        // Make the fixture change the flash rate relative to the registry's old one.
        let report = apply_refresh(&mut registry, &fetched, &registry_path).expect("apply");
        assert!(report.updated.iter().any(|change| change.model == "deepseek-flash"));
        assert!(
            report
                .skipped
                .iter()
                .any(|skip| skip.model == "my-custom" && skip.reason.contains("not in price feed"))
        );
        let flash = registry.providers[0]
            .models
            .iter()
            .find(|m| m.id == "deepseek-flash")
            .expect("flash");
        assert_eq!(
            flash.price,
            Some(fetched.catalogue.prices["deepseek"]["deepseek-flash"])
        );
        assert_eq!(flash.relative_cost, 15);
        let custom = registry.providers[0]
            .models
            .iter()
            .find(|m| m.id == "my-custom")
            .expect("custom");
        assert_eq!(custom.price, None);
        assert!(registry_path.is_file(), "providers.json saved");
        assert!(dir.join("prices.json").is_file(), "overlay saved");
        let reloaded = Registry::load(&registry_path);
        let flash = reloaded.providers[0]
            .models
            .iter()
            .find(|m| m.id == "deepseek-flash")
            .expect("reloaded flash");
        assert_eq!(
            flash.price,
            Some(fetched.catalogue.prices["deepseek"]["deepseek-flash"])
        );
    }
}
