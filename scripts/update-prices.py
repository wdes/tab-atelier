#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Refresh the embedded proxy price catalogue from the public AICostBudget feed.

Source: https://github.com/aicostbudget/ai-api-pricing-data (CC BY 4.0 data).
The proxy dashboard's "Update prices" button uses the same feed and validation
rules at runtime; this script refreshes the checked-in fallback catalogue used
by fresh installs and offline builds.

Examples:
  python3 scripts/update-prices.py --dry-run
  python3 scripts/update-prices.py --check
  python3 scripts/update-prices.py --providers ~/.config/tab-atelier-proxy/providers.json
"""

from __future__ import annotations

import argparse
import json
import sys
import urllib.request
from pathlib import Path

DEFAULT_SOURCES = [
    "https://aicostbudget.github.io/ai-api-pricing-data/api/v1/prices.json",
    "https://raw.githubusercontent.com/aicostbudget/ai-api-pricing-data/main/api/v1/prices.json",
]
SOURCE_NAME = "aicostbudget/ai-api-pricing-data"
SOURCE_URL = "https://github.com/aicostbudget/ai-api-pricing-data"
LICENSE = "CC BY 4.0"
MAX_BYTES = 8 * 1024 * 1024
VENDOR_HOSTS = {"api.deepseek.com": "deepseek", "api.openai.com": "openai"}


class FeedError(Exception):
    pass


def fetch(url: str) -> str:
    request = urllib.request.Request(url, headers={"User-Agent": "tab-atelier-proxy-prices/1"})
    with urllib.request.urlopen(request, timeout=20) as response:
        status = getattr(response, "status", 200)
        if not 200 <= status < 300:
            raise FeedError(f"{url}: HTTP {status}")
        body = response.read(MAX_BYTES + 1)
    if len(body) > MAX_BYTES:
        raise FeedError(f"{url}: response exceeds {MAX_BYTES} bytes")
    return body.decode("utf-8")


def fetch_feed(sources: list[str]) -> dict:
    errors = []
    for url in sources:
        if not (url.startswith("https://") or url.startswith("http://127.0.0.1:")):
            errors.append(f"{url}: only HTTPS pricing feeds are accepted")
            continue
        try:
            raw = json.loads(fetch(url))
            return normalize_feed(raw)
        except (OSError, ValueError, FeedError) as error:
            errors.append(f"{url}: {error}")
    raise FeedError("price feed unavailable: " + "; ".join(errors))


def base_pricing(model: dict) -> dict | None:
    time_pricing = model.get("time_pricing") or {}
    periods = time_pricing.get("periods") or []
    if periods:
        default_id = time_pricing.get("default_period_id")
        chosen = next((p for p in periods if p.get("id") == default_id), None)
        if chosen is None:
            chosen = next((p for p in periods if p.get("is_default") is True), None)
        if chosen is None:
            chosen = next((p for p in periods if p.get("id") == "off_peak"), None)
        if chosen and chosen.get("pricing"):
            return chosen["pricing"]
    return model.get("pricing")


def to_micros(value, field: str) -> int:
    if not isinstance(value, (int, float)) or isinstance(value, bool):
        raise ValueError(f"{field} is not a number")
    if value != value or value in (float("inf"), float("-inf")) or value < 0:
        raise ValueError(f"{field} is not a finite non-negative number")
    micros = round(value * 1_000_000)
    if micros > 0xFFFFFFFF:
        raise ValueError(f"{field} is out of range")
    return int(micros)


def normalize_pricing(pricing: dict) -> dict:
    currency = pricing.get("currency")
    if currency and str(currency).upper() != "USD":
        raise ValueError(f"unsupported currency {currency}")
    unit = pricing.get("unit")
    if unit and "1m" not in str(unit).lower():
        raise ValueError(f"unsupported unit {unit}")
    for field in ("input", "output", "cached_input"):
        if pricing.get(field) is None:
            raise ValueError(f"missing {field} price")
    price = {
        "cache_hit": to_micros(pricing["cached_input"], "cached_input"),
        "input": to_micros(pricing["input"], "input"),
        "output": to_micros(pricing["output"], "output"),
    }
    if price["input"] == 0 or price["output"] == 0:
        raise ValueError("input and output rates must be positive")
    if price["cache_hit"] > price["input"]:
        raise ValueError("cached_input exceeds input")
    return price


def normalize_feed(raw: dict) -> dict:
    prices: dict[str, dict[str, dict]] = {"deepseek": {}, "openai": {}}
    skipped = []
    for model in raw.get("models") or []:
        provider = str(model.get("provider_id") or "").strip().lower()
        model_id = str(model.get("model_id") or "").strip()
        if provider not in prices:
            skipped.append((provider, model_id, "unsupported provider"))
            continue
        if not model_id:
            skipped.append((provider, model_id, "missing model id"))
            continue
        pricing = base_pricing(model)
        if not pricing:
            skipped.append((provider, model_id, "no pricing"))
            continue
        try:
            prices[provider][model_id] = normalize_pricing(pricing)
        except ValueError as error:
            skipped.append((provider, model_id, str(error)))
    if not any(prices.values()):
        raise FeedError("feed contained no usable model prices")
    return {
        "source": SOURCE_NAME,
        "source_url": SOURCE_URL,
        "license": LICENSE,
        "generated_at": str(raw.get("generated_at") or ""),
        "last_verified_at": str(raw.get("last_verified_at") or ""),
        "prices": {vendor: dict(sorted(models.items())) for vendor, models in prices.items() if models},
        "skipped": skipped,
    }


def format_price(price: dict | None) -> str:
    if not price:
        return "unpriced"
    return " / ".join(f"${price[key] / 1_000_000:.4g}" for key in ("cache_hit", "input", "output"))


def merge(catalogue: dict, feed: dict) -> tuple[dict, list[tuple[str, str, dict | None, dict | None]], list[tuple[str, str]]]:
    updated = []
    missing = []
    merged = dict(catalogue)
    merged["source"] = feed["source"]
    merged["source_url"] = feed["source_url"]
    merged["license"] = feed["license"]
    merged["generated_at"] = feed["generated_at"]
    merged["last_verified_at"] = feed["last_verified_at"]
    merged_prices = {}
    for vendor, models in catalogue.get("prices", {}).items():
        new_models = {}
        for model_id, old in models.items():
            new = feed["prices"].get(vendor, {}).get(model_id)
            if new is None:
                missing.append((vendor, model_id))
                new_models[model_id] = old
                continue
            new_models[model_id] = new
            if old != new:
                updated.append((vendor, model_id, old, new))
        merged_prices[vendor] = new_models
    merged["prices"] = merged_prices
    return merged, updated, missing


def apply_to_providers(path: Path, feed: dict) -> list[str]:
    document = json.loads(path.read_text())
    changes = []
    for provider in document.get("providers", []):
        base_url = str(provider.get("base_url") or "")
        host = base_url.split("://", 1)[-1].split("/", 1)[0].split(":", 1)[0].lower()
        vendor = VENDOR_HOSTS.get(host)
        if not vendor:
            continue
        for model in provider.get("models", []):
            if model.get("deprecated"):
                continue
            new = feed["prices"].get(vendor, {}).get(model.get("id"))
            if not new or model.get("price") == new:
                continue
            model["price"] = new
            model["relative_cost"] = max(1, new["input"] // 10_000)
            changes.append(f"{provider.get('id')}/{model.get('id')}")
    if changes:
        path.write_text(json.dumps(document, indent=2) + "\n")
    return changes


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--source", action="append", dest="sources", help="feed URL (repeatable; default public feed)")
    parser.add_argument(
        "--catalogue",
        type=Path,
        default=Path(__file__).resolve().parent.parent / "crates/tab-atelier-proxy/assets/preset-prices.json",
        help="embedded price catalogue to refresh",
    )
    parser.add_argument("--providers", type=Path, help="also apply prices to a providers.json offline")
    parser.add_argument("--dry-run", action="store_true", help="print changes without writing files")
    parser.add_argument("--check", action="store_true", help="exit 1 if catalogue is stale or incomplete")
    args = parser.parse_args()

    try:
        feed = fetch_feed(args.sources or DEFAULT_SOURCES)
    except FeedError as error:
        print(f"error: {error}", file=sys.stderr)
        return 2

    catalogue = json.loads(args.catalogue.read_text()) if args.catalogue.exists() else {"prices": {}}
    merged, updated, missing = merge(catalogue, feed)
    for vendor, model_id, old, new in updated:
        print(f"{vendor}/{model_id}: {format_price(old)} -> {format_price(new)}")
    for vendor, model_id in missing:
        print(f"{vendor}/{model_id}: missing from feed", file=sys.stderr)
    if not updated and not missing:
        print("prices are up to date")
    print(
        f"source: {feed['source']} ({feed['license']}) "
        f"generated {feed['generated_at']} | verified {feed['last_verified_at']} | "
        f"{len(feed['skipped'])} feed row(s) skipped"
    )

    if args.check:
        return 1 if updated or missing else 0
    if args.dry_run:
        return 0
    args.catalogue.write_text(json.dumps(merged, indent=2) + "\n")
    print(f"wrote {args.catalogue}")
    if args.providers:
        applied = apply_to_providers(args.providers, feed)
        print(f"updated {len(applied)} provider model rate(s) in {args.providers}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
