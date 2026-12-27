// SPDX-License-Identifier: MPL-2.0

//! Website browsing tools: HTTP HTML, a PNG screenshot, and an ASCII layout wireframe.
//!
//! `WebsiteHTML` is a plain HTTP GET and does not run JavaScript. `WebsiteScreenshot` and
//! `WebsiteWireframe` drive a headless browser over CDP so they see the rendered page. The browser
//! is discovered from `CATBUS_BROWSER`, then `lightpanda`, `obscura`, `moli`, Chromium/Chrome, and
//! the Playwright Chromium cache. A fresh browser process is used for each call and is torn down
//! with its temporary profile afterwards.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

const HTML_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_HTML_CHARS: usize = 48_000;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(20);
const CDP_START_TIMEOUT: Duration = Duration::from_secs(15);
const NAVIGATION_TIMEOUT: Duration = Duration::from_secs(20);
const PAGE_SETTLE_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_WIDTH: u32 = 1280;
const DEFAULT_HEIGHT: u32 = 800;
const MIN_DIMENSION: u32 = 240;
const MAX_DIMENSION: u32 = 4096;
const MAX_WAIT_MS: u32 = 10_000;

static NEXT_PROFILE: AtomicU64 = AtomicU64::new(0);

/// Tool spec for `WebsiteHTML`.
#[must_use]
pub fn html_spec() -> Value {
    json!({
        "name": "WebsiteHTML",
        "description": "Fetch a website with HTTP GET and return its status, final URL, content type and HTML. Does not run JavaScript; use WebsiteScreenshot or WebsiteWireframe for the rendered page. Output is capped at 48000 characters.",
        "input_schema": {
            "type": "object",
            "properties": {
                "url": { "type": "string", "description": "Absolute http(s) URL, or a host/path to open over https." }
            },
            "required": ["url"]
        }
    })
}

/// Tool spec for `WebsiteScreenshot`.
#[must_use]
pub fn screenshot_spec() -> Value {
    json!({
        "name": "WebsiteScreenshot",
        "description": "Open a URL in a headless browser, capture a PNG screenshot, and return its absolute file path. Uses CATBUS_BROWSER, lightpanda, obscura, moli, Chromium/Chrome, or the Playwright Chromium cache.",
        "input_schema": {
            "type": "object",
            "properties": {
                "url": { "type": "string", "description": "Absolute http(s) URL, or a host/path to open over https." },
                "path": { "type": "string", "description": "Optional PNG path relative to the working directory. Defaults to the agent state directory." },
                "width": { "type": "integer", "description": "Viewport width in CSS pixels (default 1280)." },
                "height": { "type": "integer", "description": "Viewport height in CSS pixels (default 800)." },
                "full_page": { "type": "boolean", "description": "Capture the full page instead of only the viewport (default true)." },
                "wait_ms": { "type": "integer", "description": "Extra wait after page load, in milliseconds (default 0, max 10000)." }
            },
            "required": ["url"]
        }
    })
}

/// Tool spec for `WebsiteWireframe`.
#[must_use]
pub fn wireframe_spec() -> Value {
    json!({
        "name": "WebsiteWireframe",
        "description": "Open a URL in a headless browser and return an ASCII wireframe of the visible page layout: boxes for regions, controls and text blocks, labelled with their tag and short text.",
        "input_schema": {
            "type": "object",
            "properties": {
                "url": { "type": "string", "description": "Absolute http(s) URL, or a host/path to open over https." },
                "width": { "type": "integer", "description": "Viewport width in CSS pixels (default 1280)." },
                "height": { "type": "integer", "description": "Viewport height in CSS pixels (default 800)." },
                "wait_ms": { "type": "integer", "description": "Extra wait after page load, in milliseconds (default 0, max 10000)." }
            },
            "required": ["url"]
        }
    })
}

/// Fetch a website with HTTP GET and return status, final URL, content type and HTML.
///
/// # Errors
///
/// Returns an error for a missing/invalid URL, network failure, or body read failure.
pub async fn html(input: &Value) -> Result<String, String> {
    let url = parse_url(input)?;
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(HTML_TIMEOUT)
        .redirect(reqwest::redirect::Policy::limited(10))
        .user_agent(format!("catbus-agent/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|error| format!("build HTTP client: {error}"))?;
    let response = client
        .get(&url)
        .send()
        .await
        .map_err(|error| format!("GET {url}: {error}"))?;
    let status = response.status();
    let final_url = response.url().to_string();
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("unknown")
        .to_owned();
    let body = response
        .text()
        .await
        .map_err(|error| format!("read response body from {url}: {error}"))?;
    let (body, truncated) = take_chars(&body, MAX_HTML_CHARS);
    let mut output = format!(
        "HTTP {}{}\nFinal URL: {final_url}\nContent-Type: {content_type}\n\n",
        status.as_u16(),
        status
            .canonical_reason()
            .map_or_else(String::new, |reason| format!(" {reason}"))
    );
    output.push_str(&body);
    if truncated {
        let _ = write!(output, "\n\n[truncated at {MAX_HTML_CHARS} characters]");
    }
    Ok(output)
}

/// Capture a screenshot with a headless browser and return the saved PNG path.
///
/// # Errors
///
/// Returns an error for invalid input, a missing browser, navigation/CDP failure, an invalid PNG,
/// or a file write failure.
pub async fn screenshot(input: &Value, cwd: &Path) -> Result<String, String> {
    let url = parse_url(input)?;
    let viewport = parse_viewport(input)?;
    let wait_ms = parse_wait_ms(input)?;
    let full_page = input.get("full_page").and_then(Value::as_bool).unwrap_or(true);
    let destination = screenshot_path(input, cwd, &url)?;
    let browser = Browser::launch(viewport).await?;
    let result = capture_in_browser(&browser, &url, viewport, wait_ms, full_page).await;
    browser.close().await;
    let png = result?;
    if let Some(parent) = destination.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|error| format!("create screenshot directory {}: {error}", parent.display()))?;
    }
    tokio::fs::write(&destination, &png)
        .await
        .map_err(|error| format!("write screenshot {}: {error}", destination.display()))?;
    Ok(format!(
        "Screenshot saved: {}\nURL: {url}\nViewport: {}x{}\nBytes: {}",
        destination.display(),
        viewport.width,
        viewport.height,
        png.len()
    ))
}

async fn capture_in_browser(
    browser: &Browser,
    url: &str,
    viewport: Viewport,
    wait_ms: u32,
    full_page: bool,
) -> Result<Vec<u8>, String> {
    browser.cdp.set_viewport(viewport).await;
    browser.cdp.navigate(url, wait_ms).await?;
    browser.cdp.capture_png(full_page).await
}

/// Render the visible page layout as an ASCII wireframe.
///
/// # Errors
///
/// Returns an error for invalid input, a missing browser, navigation/CDP failure, or a page script
/// that does not return a layout.
pub async fn wireframe(input: &Value) -> Result<String, String> {
    let url = parse_url(input)?;
    let viewport = parse_viewport(input)?;
    let wait_ms = parse_wait_ms(input)?;
    let browser = Browser::launch(viewport).await?;
    let result = wireframe_in_browser(&browser, &url, viewport, wait_ms).await;
    browser.close().await;
    let layout = result?;
    Ok(render_wireframe(&layout, &url))
}

async fn wireframe_in_browser(
    browser: &Browser,
    url: &str,
    viewport: Viewport,
    wait_ms: u32,
) -> Result<Layout, String> {
    browser.cdp.set_viewport(viewport).await;
    browser.cdp.navigate(url, wait_ms).await?;
    let value = browser.cdp.evaluate(WIREFRAME_JS).await?;
    let serialized = value
        .as_str()
        .ok_or_else(|| "page layout script returned a non-string value".to_owned())?;
    serde_json::from_str::<Layout>(serialized).map_err(|error| format!("parse page layout: {error}"))
}

fn parse_url(input: &Value) -> Result<String, String> {
    let raw = input
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "`url` is required and may not be empty".to_owned())?;
    let candidate = if raw.contains("://") {
        raw.to_owned()
    } else {
        format!("https://{raw}")
    };
    let parsed = reqwest::Url::parse(&candidate).map_err(|error| format!("invalid `url` `{raw}`: {error}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!("`url` must use http or https, not `{}`", parsed.scheme()));
    }
    if parsed.host_str().is_none() {
        return Err(format!("`url` `{raw}` has no host"));
    }
    Ok(parsed.to_string())
}

#[derive(Clone, Copy, Debug)]
struct Viewport {
    width: u32,
    height: u32,
}

fn parse_viewport(input: &Value) -> Result<Viewport, String> {
    let width = parse_dimension(input, "width", DEFAULT_WIDTH)?;
    let height = parse_dimension(input, "height", DEFAULT_HEIGHT)?;
    Ok(Viewport { width, height })
}

fn parse_dimension(input: &Value, field: &str, default: u32) -> Result<u32, String> {
    let Some(value) = input.get(field) else {
        return Ok(default);
    };
    let number = value.as_u64().ok_or_else(|| format!("`{field}` must be an integer"))?;
    let bounded =
        u32::try_from(number).map_err(|_| format!("`{field}` must be between {MIN_DIMENSION} and {MAX_DIMENSION}"))?;
    if !(MIN_DIMENSION..=MAX_DIMENSION).contains(&bounded) {
        return Err(format!("`{field}` must be between {MIN_DIMENSION} and {MAX_DIMENSION}"));
    }
    Ok(bounded)
}

fn parse_wait_ms(input: &Value) -> Result<u32, String> {
    let Some(value) = input.get("wait_ms") else {
        return Ok(0);
    };
    let number = value
        .as_u64()
        .ok_or_else(|| "`wait_ms` must be an integer".to_owned())?;
    let bounded = u32::try_from(number).map_err(|_| format!("`wait_ms` must be at most {MAX_WAIT_MS}"))?;
    if bounded > MAX_WAIT_MS {
        return Err(format!("`wait_ms` must be at most {MAX_WAIT_MS}"));
    }
    Ok(bounded)
}

fn screenshot_path(input: &Value, cwd: &Path, url: &str) -> Result<PathBuf, String> {
    if let Some(raw) = input
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let relative = super::inside(cwd, "path", Some(raw))?;
        let mut path = cwd.join(relative);
        if path.is_dir() {
            return Err(format!("`path` `{raw}` is a directory; give a PNG filename"));
        }
        if path.extension().is_none() {
            path.set_extension("png");
        }
        return Ok(path);
    }
    let base = super::tasks::state_base()?;
    let stamp = jiff::Timestamp::now().as_second();
    Ok(base
        .join("tab-atelier")
        .join("website-screenshots")
        .join(format!("{}-{stamp}.png", url_slug(url))))
}

fn url_slug(url: &str) -> String {
    let without_scheme = url.split_once("://").map_or(url, |(_, rest)| rest);
    let without_query = without_scheme
        .split_once(['?', '#'])
        .map_or(without_scheme, |(head, _)| head);
    let mut slug = String::new();
    for ch in without_query.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
        } else if !slug.ends_with('-') && !slug.is_empty() {
            slug.push('-');
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() {
        slug.push_str("page");
    }
    slug.truncate(80);
    slug
}

fn take_chars(text: &str, max: usize) -> (String, bool) {
    match text.char_indices().nth(max) {
        Some((index, _)) => (text[..index].to_owned(), true),
        None => (text.to_owned(), false),
    }
}

// --- layout wireframe ------------------------------------------------------

#[derive(Debug, Deserialize)]
struct Layout {
    viewport: LayoutViewport,
    #[serde(default)]
    boxes: Vec<LayoutBox>,
}

#[derive(Debug, Deserialize)]
struct LayoutViewport {
    width: f64,
    height: f64,
}

#[derive(Debug, Deserialize)]
struct LayoutBox {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    tag: String,
    #[serde(default)]
    label: String,
}

fn render_wireframe(layout: &Layout, url: &str) -> String {
    let viewport_width = layout.viewport.width;
    let viewport_height = layout.viewport.height;
    if !viewport_width.is_finite() || !viewport_height.is_finite() || viewport_width < 1.0 || viewport_height < 1.0 {
        return format!(
            "Website wireframe: {}\nThe browser reported an invalid viewport.",
            ascii_clean(url)
        );
    }
    let columns: usize = 96;
    let requested_rows = (viewport_height / viewport_width * 96.0 / 2.0).ceil();
    let rows_u32 = if requested_rows.is_finite() {
        requested_rows.clamp(10.0, 48.0) as u32
    } else {
        24
    };
    let rows = usize::try_from(rows_u32).map_or(48, |value| value);
    let col_scale = 96.0 / viewport_width;
    let row_scale = f64::from(rows_u32) / viewport_height;
    let mut grid = vec![vec![' '; columns]; rows];
    let mut boxes: Vec<&LayoutBox> = layout
        .boxes
        .iter()
        .filter(|item| {
            item.x.is_finite()
                && item.y.is_finite()
                && item.w.is_finite()
                && item.h.is_finite()
                && item.w > 0.0
                && item.h > 0.0
        })
        .collect();
    boxes.sort_by(|left, right| {
        let left_area = left.w * left.h;
        let right_area = right.w * right.h;
        right_area.partial_cmp(&left_area).unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut seen = HashSet::new();
    let mut drawn = 0usize;
    for item in boxes.into_iter().take(100) {
        let left = (item.x.max(0.0) * col_scale).floor();
        let top = (item.y.max(0.0) * row_scale).floor();
        let right = ((item.x + item.w).min(viewport_width) * col_scale).ceil() - 1.0;
        let bottom = ((item.y + item.h).min(viewport_height) * row_scale).ceil() - 1.0;
        if !left.is_finite() || !top.is_finite() || !right.is_finite() || !bottom.is_finite() {
            continue;
        }
        let mut c0 = left.clamp(0.0, 95.0) as usize;
        let mut c1 = right.clamp(0.0, 95.0) as usize;
        let max_row = f64::from(rows_u32) - 1.0;
        let mut r0 = top.clamp(0.0, max_row) as usize;
        let mut r1 = bottom.clamp(0.0, max_row) as usize;
        if c1 < c0 {
            c1 = c0;
        }
        if r1 < r0 {
            r1 = r0;
        }
        let label = ascii_label(&item.tag, &item.label);
        let min_width = label.chars().count().saturating_add(2).max(5);
        if c1 - c0 + 1 < min_width {
            c1 = (c0 + min_width - 1).min(columns - 1);
            if c1 - c0 + 1 < min_width {
                c0 = c1 + 1 - min_width.min(columns);
            }
        }
        let min_height = if label.is_empty() { 2 } else { 3 };
        if r1 - r0 + 1 < min_height {
            r1 = (r0 + min_height - 1).min(rows - 1);
            if r1 - r0 + 1 < min_height {
                r0 = r1 + 1 - min_height.min(rows);
            }
        }
        if c1 <= c0 || r1 <= r0 || !seen.insert((c0, c1, r0, r1)) {
            continue;
        }
        draw_box(&mut grid, c0, c1, r0, r1, &label);
        drawn += 1;
    }
    let mut output = String::new();
    let _ = writeln!(output, "Website wireframe: {}", ascii_clean(url));
    let _ = writeln!(
        output,
        "Viewport: {}x{} | boxes: {} drawn of {}",
        viewport_width.round() as u32,
        viewport_height.round() as u32,
        drawn,
        layout.boxes.len()
    );
    if drawn == 0 {
        output.push_str("(no visible layout boxes found)\n");
        return output;
    }
    for row in grid {
        let line: String = row.into_iter().collect();
        output.push_str(line.trim_end());
        output.push('\n');
    }
    output
}

fn draw_box(grid: &mut [Vec<char>], c0: usize, c1: usize, r0: usize, r1: usize, label: &str) {
    for col in c0..=c1 {
        put(grid, r0, col, '-');
        put(grid, r1, col, '-');
    }
    for row in r0..=r1 {
        put(grid, row, c0, '|');
        put(grid, row, c1, '|');
    }
    put(grid, r0, c0, '+');
    put(grid, r0, c1, '+');
    put(grid, r1, c0, '+');
    put(grid, r1, c1, '+');
    if label.is_empty() || c1 <= c0 + 1 {
        return;
    }
    let width = c1 - c0 - 1;
    let text = clip_ascii(label, width);
    if r1 >= r0 + 2 {
        for (offset, ch) in text.chars().enumerate() {
            put(grid, r0 + 1, c0 + 1 + offset, ch);
        }
    } else {
        for (offset, ch) in text.chars().enumerate() {
            let col = c0 + 1 + offset;
            if col < c1 {
                put(grid, r0, col, ch);
            }
        }
    }
}

fn put(grid: &mut [Vec<char>], row: usize, col: usize, ch: char) {
    if let Some(line) = grid.get_mut(row)
        && let Some(cell) = line.get_mut(col)
    {
        *cell = ch;
    }
}

fn ascii_label(tag: &str, label: &str) -> String {
    let tag = ascii_clean(tag);
    let label = ascii_clean(label.trim());
    if tag.is_empty() {
        label
    } else if label.is_empty() {
        format!("[{tag}]")
    } else {
        format!("[{tag}] {label}")
    }
}

fn ascii_clean(text: &str) -> String {
    text.chars()
        .map(|ch| {
            if ch.is_ascii() && !ch.is_control() {
                ch
            } else if ch.is_whitespace() {
                ' '
            } else {
                '?'
            }
        })
        .collect()
}

fn clip_ascii(text: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    let length = text.chars().count();
    if length <= max {
        return text.to_owned();
    }
    if max <= 3 {
        return text.chars().take(max).collect();
    }
    let mut clipped: String = text.chars().take(max - 3).collect();
    clipped.push_str("...");
    clipped
}

/// JavaScript that walks visible blocks and returns their viewport boxes plus short labels.
const WIREFRAME_JS: &str = r#"
(function () {
  var vw = window.innerWidth || document.documentElement.clientWidth || 1280;
  var vh = window.innerHeight || document.documentElement.clientHeight || 800;
  var viewportArea = vw * vh;
  var semanticSelector = "header,nav,main,footer,aside,section,article,form,table,dialog,h1,h2,h3,h4,h5,h6,p,button,a,input,textarea,select,img,figure,fieldset,[role]";
  var genericSelector = "ul,ol,div";
  function compact(value, max) {
    var text = String(value || "").replace(/\s+/g, " ").trim();
    if (!text) return "";
    if (text.length > max) return text.slice(0, max - 3) + "...";
    return text;
  }
  function directText(el) {
    var out = "";
    for (var i = 0; i < el.childNodes.length; i++) {
      var node = el.childNodes[i];
      if (node.nodeType === 3) out += " " + (node.nodeValue || "");
    }
    return compact(out, 72);
  }
  function hasBoxStyle(style) {
    if (style.backgroundColor && style.backgroundColor !== "rgba(0, 0, 0, 0)" && style.backgroundColor !== "transparent") return true;
    if (style.backgroundImage && style.backgroundImage !== "none") return true;
    if (style.boxShadow && style.boxShadow !== "none") return true;
    var sides = ["borderTopWidth", "borderRightWidth", "borderBottomWidth", "borderLeftWidth"];
    for (var i = 0; i < sides.length; i++) {
      if (parseFloat(style[sides[i]] || "0") > 0) return true;
    }
    return false;
  }
  function labelFor(el, tag) {
    if (tag === "img") return compact(el.getAttribute("alt") || el.getAttribute("title") || "image", 72);
    if (tag === "input" || tag === "textarea" || tag === "select") {
      return compact(el.getAttribute("placeholder") || el.getAttribute("aria-label") || el.getAttribute("name") || el.getAttribute("type") || tag, 72);
    }
    var leaf = { h1: 1, h2: 1, h3: 1, h4: 1, h5: 1, h6: 1, p: 1, button: 1, a: 1, label: 1, figcaption: 1, summary: 1, td: 1, th: 1, li: 1 };
    if (leaf[tag]) return compact(el.innerText || el.textContent || el.getAttribute("aria-label") || el.getAttribute("title"), 72);
    return compact(directText(el) || el.getAttribute("aria-label") || el.getAttribute("title") || el.getAttribute("role") || "", 72);
  }
  var nodes = Array.prototype.slice.call(document.querySelectorAll(semanticSelector));
  nodes = nodes.concat(Array.prototype.slice.call(document.querySelectorAll(genericSelector)));
  var out = [];
  var seen = {};
  for (var i = 0; i < nodes.length; i++) {
    var el = nodes[i];
    var tag = String(el.tagName || "").toLowerCase();
    if (!tag || tag === "script" || tag === "style" || tag === "noscript" || tag === "meta" || tag === "link") continue;
    var style;
    try { style = window.getComputedStyle(el); } catch (e) { continue; }
    if (!style || style.display === "none" || style.visibility === "hidden" || parseFloat(style.opacity || "1") === 0) continue;
    var rect = el.getBoundingClientRect();
    if (!rect || rect.width < 6 || rect.height < 4) continue;
    var x = Math.max(0, rect.left);
    var y = Math.max(0, rect.top);
    var x2 = Math.min(vw, rect.right);
    var y2 = Math.min(vh, rect.bottom);
    var w = x2 - x;
    var h = y2 - y;
    if (w < 8 || h < 6) continue;
    var area = w * h;
    if (tag === "a") {
      var display = String(style.display || "");
      if (area < viewportArea * 0.006 && display !== "block" && display !== "flex" && display !== "grid") continue;
    }
    if (tag === "div" || tag === "ul" || tag === "ol") {
      if (area < viewportArea * 0.004) continue;
      if (tag === "div" && el.children.length === 1 && !directText(el) && !el.getAttribute("role") && !el.getAttribute("aria-label") && !hasBoxStyle(style)) continue;
    }
    if ((tag === "section" || tag === "article" || tag === "aside") && area < viewportArea * 0.002) continue;
    var key = Math.round(x) + "," + Math.round(y) + "," + Math.round(w) + "," + Math.round(h);
    var box = { x: Math.round(x), y: Math.round(y), w: Math.round(w), h: Math.round(h), tag: tag, label: labelFor(el, tag) };
    if (seen[key] !== undefined) {
      if (!out[seen[key]].label && box.label) out[seen[key]] = box;
      continue;
    }
    seen[key] = out.length;
    out.push(box);
  }
  out.sort(function (left, right) { return (right.w * right.h) - (left.w * left.h); });
  return JSON.stringify({ viewport: { width: vw, height: vh }, boxes: out.slice(0, 60) });
})()
"#;

// --- CDP client ------------------------------------------------------------

struct Cdp {
    outbound: mpsc::UnboundedSender<Message>,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>>,
    session: Arc<Mutex<Option<String>>>,
    next_id: Arc<AtomicU64>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for Cdp {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

impl Cdp {
    async fn connect_auto(port: u16) -> Result<Self, String> {
        let mut attempts = Vec::new();
        let direct = format!("ws://127.0.0.1:{port}/devtools/browser");
        if let Ok(cdp) = Self::connect(&direct).await {
            match cdp.open_page().await {
                Ok(()) => return Ok(cdp),
                Err(error) => attempts.push(format!("{direct}: {error}")),
            }
        }
        let base = format!("http://127.0.0.1:{port}");
        let mut advertised = None;
        if let Ok(version) = http_json(&format!("{base}/json/version")).await
            && let Some(url) = version.get("webSocketDebuggerUrl").and_then(Value::as_str)
        {
            advertised = Some(url.to_owned());
            if url != direct
                && let Ok(cdp) = Self::connect(url).await
            {
                match cdp.open_page().await {
                    Ok(()) => return Ok(cdp),
                    Err(error) => attempts.push(format!("{url}: {error}")),
                }
            }
        }
        if let Ok(list) = http_json(&format!("{base}/json/list")).await
            && let Some(targets) = list.as_array()
        {
            for target in targets {
                if let Some(url) = target.get("webSocketDebuggerUrl").and_then(Value::as_str) {
                    if advertised.as_deref() == Some(url) {
                        continue;
                    }
                    match Self::connect(url).await {
                        Ok(cdp) => {
                            let _ = cdp.call("Page.enable", json!({})).await;
                            return Ok(cdp);
                        }
                        Err(error) => attempts.push(format!("{url}: {error}")),
                    }
                }
            }
        }
        Err(if attempts.is_empty() {
            format!("no CDP endpoint answered on 127.0.0.1:{port}")
        } else {
            attempts.join("; ")
        })
    }

    async fn connect(url: &str) -> Result<Self, String> {
        let (stream, _response) = tokio::time::timeout(Duration::from_secs(5), connect_async(url))
            .await
            .map_err(|_| format!("connect to {url}: timed out"))?
            .map_err(|error| format!("connect to {url}: {error}"))?;
        let (sink, source) = stream.split();
        let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>> = Arc::new(Mutex::new(HashMap::new()));
        let session: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let next_id = Arc::new(AtomicU64::new(1));
        let (outbound, mut inbox) = mpsc::unbounded_channel::<Message>();
        let dialog_sender = outbound.clone();
        let writer = tokio::spawn(async move {
            let mut sink = sink;
            while let Some(message) = inbox.recv().await {
                if sink.send(message).await.is_err() {
                    break;
                }
            }
            let _ = sink.close().await;
        });
        let pending_reader = Arc::clone(&pending);
        let session_reader = Arc::clone(&session);
        let next_id_reader = Arc::clone(&next_id);
        let reader = tokio::spawn(async move {
            let mut source = source;
            while let Some(frame) = source.next().await {
                let Ok(Message::Text(text)) = frame else {
                    continue;
                };
                let Ok(value) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                if let Some(id) = value.get("id").and_then(Value::as_u64) {
                    let waiter = pending_reader.lock().await.remove(&id);
                    if let Some(waiter) = waiter {
                        let _ = waiter.send(value);
                    }
                    continue;
                }
                if value.get("method").and_then(Value::as_str) == Some("Page.javascriptDialogOpening") {
                    let session_id = match value.get("sessionId").and_then(Value::as_str) {
                        Some(id) => Some(id.to_owned()),
                        None => session_reader.lock().await.clone(),
                    };
                    let mut command = json!({
                        "id": next_id_reader.fetch_add(1, Ordering::Relaxed),
                        "method": "Page.handleJavaScriptDialog",
                        "params": { "accept": true }
                    });
                    if let Some(session_id) = session_id {
                        command["sessionId"] = Value::String(session_id);
                    }
                    if let Ok(text) = serde_json::to_string(&command) {
                        let _ = dialog_sender.send(Message::Text(text.into()));
                    }
                }
            }
        });
        Ok(Self {
            outbound,
            pending,
            session,
            next_id,
            tasks: vec![writer, reader],
        })
    }

    async fn open_page(&self) -> Result<(), String> {
        let target = self
            .call("Target.createTarget", json!({ "url": "about:blank" }))
            .await?;
        let target_id = target
            .get("targetId")
            .and_then(Value::as_str)
            .ok_or_else(|| "Target.createTarget returned no targetId".to_owned())?;
        let attached = self
            .call(
                "Target.attachToTarget",
                json!({ "targetId": target_id, "flatten": true }),
            )
            .await?;
        let session_id = attached
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| "Target.attachToTarget returned no sessionId".to_owned())?;
        *self.session.lock().await = Some(session_id.to_owned());
        let _ = self.call("Page.enable", json!({})).await;
        Ok(())
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (waiter, receiver) = oneshot::channel();
        self.pending.lock().await.insert(id, waiter);
        let session = self.session.lock().await.clone();
        let mut message = json!({ "id": id, "method": method, "params": params });
        if let Some(session_id) = session {
            message["sessionId"] = Value::String(session_id);
        }
        let text = serde_json::to_string(&message).map_err(|error| format!("encode CDP command: {error}"))?;
        if self.outbound.send(Message::Text(text.into())).is_err() {
            self.pending.lock().await.remove(&id);
            return Err("browser connection closed".to_owned());
        }
        let reply = tokio::time::timeout(COMMAND_TIMEOUT, receiver)
            .await
            .map_err(|_| {
                format!(
                    "browser did not answer `{method}` within {}s",
                    COMMAND_TIMEOUT.as_secs()
                )
            })?
            .map_err(|_| format!("browser closed before answering `{method}`"))?;
        if let Some(error) = reply.get("error") {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown CDP error");
            return Err(format!("CDP `{method}` failed: {message}"));
        }
        Ok(reply.get("result").cloned().unwrap_or(Value::Null))
    }

    async fn evaluate(&self, expression: &str) -> Result<Value, String> {
        let reply = self
            .call(
                "Runtime.evaluate",
                json!({ "expression": expression, "returnByValue": true, "awaitPromise": true }),
            )
            .await?;
        if let Some(details) = reply.get("exceptionDetails") {
            let text = details
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("JavaScript exception");
            let description = details
                .get("exception")
                .and_then(|exception| exception.get("description"))
                .and_then(Value::as_str);
            return Err(description.map_or_else(
                || format!("page script failed: {text}"),
                |description| format!("page script failed: {text}: {description}"),
            ));
        }
        Ok(reply
            .get("result")
            .and_then(|result| result.get("value"))
            .cloned()
            .unwrap_or(Value::Null))
    }

    async fn set_viewport(&self, viewport: Viewport) {
        let _ = self
            .call(
                "Emulation.setDeviceMetricsOverride",
                json!({
                    "width": viewport.width,
                    "height": viewport.height,
                    "deviceScaleFactor": 1,
                    "mobile": false
                }),
            )
            .await;
    }

    async fn navigate(&self, url: &str, wait_ms: u32) -> Result<(), String> {
        let result = self.call("Page.navigate", json!({ "url": url })).await?;
        if let Some(error) = result.get("errorText").and_then(Value::as_str)
            && !error.is_empty()
            && error != "net::ERR_ABORTED"
        {
            return Err(format!("navigation to {url} failed: {error}"));
        }
        let hard_deadline = Instant::now() + NAVIGATION_TIMEOUT;
        let mut settle_deadline = None;
        loop {
            match self.evaluate("document.readyState").await {
                Ok(value) => {
                    let state = value.as_str().unwrap_or("");
                    if state == "complete" {
                        break;
                    }
                    if state == "interactive" && settle_deadline.is_none() {
                        settle_deadline = Some(Instant::now() + PAGE_SETTLE_TIMEOUT);
                    }
                    if let Some(deadline) = settle_deadline
                        && Instant::now() >= deadline
                    {
                        break;
                    }
                }
                Err(error) => {
                    if Instant::now() >= hard_deadline {
                        return Err(format!("page {url} did not become ready: {error}"));
                    }
                }
            }
            if Instant::now() >= hard_deadline {
                return Err(format!(
                    "page {url} did not load within {}s",
                    NAVIGATION_TIMEOUT.as_secs()
                ));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let pause = u64::from(wait_ms).saturating_add(75);
        tokio::time::sleep(Duration::from_millis(pause)).await;
        Ok(())
    }

    async fn capture_png(&self, full_page: bool) -> Result<Vec<u8>, String> {
        if full_page
            && let Ok(metrics) = self.call("Page.getLayoutMetrics", json!({})).await
            && let Some(clip) = layout_clip(&metrics)
        {
            let params = json!({
                "format": "png",
                "fromSurface": true,
                "captureBeyondViewport": true,
                "clip": clip
            });
            if let Ok(result) = self.call("Page.captureScreenshot", params).await {
                return decode_png(&result);
            }
        }
        let result = self
            .call(
                "Page.captureScreenshot",
                json!({ "format": "png", "fromSurface": true }),
            )
            .await?;
        decode_png(&result)
    }
}

fn layout_clip(metrics: &Value) -> Option<Value> {
    let content = metrics.get("cssContentSize").or_else(|| metrics.get("contentSize"))?;
    let width = content.get("width")?.as_f64()?;
    let height = content.get("height")?.as_f64()?;
    if !width.is_finite() || !height.is_finite() || width < 1.0 || height < 1.0 {
        return None;
    }
    Some(json!({
        "x": 0.0,
        "y": 0.0,
        "width": width.clamp(1.0, 4096.0),
        "height": height.clamp(1.0, 12_000.0),
        "scale": 1.0
    }))
}

fn decode_png(result: &Value) -> Result<Vec<u8>, String> {
    let encoded = result
        .get("data")
        .and_then(Value::as_str)
        .ok_or_else(|| "browser returned no screenshot data".to_owned())?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|error| format!("decode screenshot PNG: {error}"))?;
    if !bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Err("browser returned invalid PNG data".to_owned());
    }
    Ok(bytes)
}

async fn http_json(url: &str) -> Result<Value, String> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(2))
        .build()
        .map_err(|error| format!("build local CDP HTTP client: {error}"))?;
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|error| format!("GET {url}: {error}"))?;
    response
        .json::<Value>()
        .await
        .map_err(|error| format!("decode {url}: {error}"))
}

// --- browser process -------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Engine {
    Lightpanda,
    Obscura,
    Moli,
    Chromium,
}

struct EngineBinary {
    path: PathBuf,
    kind: Engine,
}

struct Browser {
    child: tokio::process::Child,
    profile: PathBuf,
    cdp: Cdp,
}

impl Browser {
    async fn launch(viewport: Viewport) -> Result<Self, String> {
        let binary = find_browser()?;
        let port = free_port()?;
        let profile = create_profile_dir()?;
        let log_path = profile.join("browser.log");
        let log_file = std::fs::File::create(&log_path)
            .map_err(|error| format!("create browser log {}: {error}", log_path.display()))?;
        let args = engine_args(binary.kind, port, &profile, viewport);
        let mut command = tokio::process::Command::new(&binary.path);
        command
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(log_file))
            .kill_on_drop(true);
        crate::agent_env::mark(&mut command);
        let mut child = command.spawn().map_err(|error| {
            let _ = std::fs::remove_dir_all(&profile);
            format!("start browser {}: {error}", binary.path.display())
        })?;
        let deadline = Instant::now() + CDP_START_TIMEOUT;
        let mut last_error: Option<String>;
        let cdp = loop {
            if let Ok(Some(status)) = child.try_wait() {
                let log = log_tail(&log_path);
                cleanup_failed_browser(&mut child, &profile).await;
                return Err(format!(
                    "browser {} exited before opening CDP ({status}){log}",
                    binary.path.display()
                ));
            }
            match tokio::time::timeout(Duration::from_secs(3), Cdp::connect_auto(port)).await {
                Ok(Ok(cdp)) => break cdp,
                Ok(Err(error)) => last_error = Some(error),
                Err(_) => last_error = Some("timed out connecting to CDP".to_owned()),
            }
            if Instant::now() >= deadline {
                let log = log_tail(&log_path);
                cleanup_failed_browser(&mut child, &profile).await;
                let reason = last_error.as_deref().unwrap_or("no CDP response");
                return Err(format!(
                    "browser {} did not expose CDP on port {port} within {}s ({reason}){log}",
                    binary.path.display(),
                    CDP_START_TIMEOUT.as_secs()
                ));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        Ok(Self { child, profile, cdp })
    }

    async fn close(mut self) {
        let _ = self.child.start_kill();
        let _ = tokio::time::timeout(Duration::from_secs(2), self.child.wait()).await;
        let _ = std::fs::remove_dir_all(&self.profile);
        self.profile = PathBuf::new();
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
        if !self.profile.as_os_str().is_empty() {
            let _ = std::fs::remove_dir_all(&self.profile);
        }
    }
}

async fn cleanup_failed_browser(child: &mut tokio::process::Child, profile: &Path) {
    let _ = child.start_kill();
    let _ = child.wait().await;
    let _ = std::fs::remove_dir_all(profile);
}

fn log_tail(path: &Path) -> String {
    let Ok(contents) = std::fs::read_to_string(path) else {
        return String::new();
    };
    let trimmed = contents.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let start = crate::text::tail_start(trimmed, 800);
    format!("\n{}", trimmed[start..].trim())
}

fn find_browser() -> Result<EngineBinary, String> {
    if let Some(raw) = std::env::var_os("CATBUS_BROWSER") {
        let raw = raw.to_string_lossy();
        let raw = raw.trim();
        if !raw.is_empty() {
            let path =
                resolve_executable(raw).ok_or_else(|| format!("CATBUS_BROWSER=`{raw}` is not an executable file"))?;
            let kind = engine_kind(&path);
            return Ok(EngineBinary { path, kind });
        }
    }
    for name in [
        "lightpanda",
        "obscura",
        "moli",
        "chromium",
        "chromium-browser",
        "google-chrome",
        "google-chrome-stable",
        "chrome",
    ] {
        if let Some(path) = find_in_path(name) {
            let kind = engine_kind(&path);
            return Ok(EngineBinary { path, kind });
        }
    }
    if let Some(path) = find_playwright_chromium() {
        let kind = engine_kind(&path);
        return Ok(EngineBinary { path, kind });
    }
    Err(
        "no headless browser found for the website tools. Install lightpanda, obscura, moli, or \
         chromium, or set CATBUS_BROWSER to a browser executable."
            .to_owned(),
    )
}

fn resolve_executable(raw: &str) -> Option<PathBuf> {
    if raw.contains(std::path::MAIN_SEPARATOR) || raw.contains('/') {
        let path = PathBuf::from(raw);
        return is_executable_file(&path).then_some(path);
    }
    find_in_path(raw)
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    for directory in std::env::split_paths(&paths) {
        let candidate = directory.join(name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

fn find_playwright_chromium() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    let cache = PathBuf::from(home).join(".cache").join("ms-playwright");
    let entries = std::fs::read_dir(cache).ok()?;
    let mut directories: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("chromium-"))
        })
        .collect();
    directories.sort();
    for directory in directories.iter().rev() {
        for relative in [
            "chrome-linux64/chrome",
            "chrome-linux/chrome",
            "chrome-linux/headless_shell",
        ] {
            let candidate = directory.join(relative);
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

fn engine_kind(path: &Path) -> Engine {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if name.contains("lightpanda") {
        Engine::Lightpanda
    } else if name.contains("obscura") {
        Engine::Obscura
    } else if name.contains("moli") {
        Engine::Moli
    } else {
        Engine::Chromium
    }
}

fn engine_args(kind: Engine, port: u16, profile: &Path, viewport: Viewport) -> Vec<String> {
    match kind {
        Engine::Lightpanda => vec![
            "serve".to_owned(),
            "--host".to_owned(),
            "127.0.0.1".to_owned(),
            "--port".to_owned(),
            port.to_string(),
        ],
        Engine::Obscura => vec![
            "serve".to_owned(),
            "--port".to_owned(),
            port.to_string(),
            "--allow-private-network".to_owned(),
        ],
        Engine::Moli => vec!["serve".to_owned(), "--port".to_owned(), port.to_string()],
        Engine::Chromium => vec![
            "--headless=new".to_owned(),
            "--no-sandbox".to_owned(),
            "--disable-gpu".to_owned(),
            "--disable-dev-shm-usage".to_owned(),
            "--hide-scrollbars".to_owned(),
            "--mute-audio".to_owned(),
            "--no-first-run".to_owned(),
            "--no-default-browser-check".to_owned(),
            "--disable-background-networking".to_owned(),
            "--disable-component-update".to_owned(),
            "--disable-extensions".to_owned(),
            format!("--window-size={},{}", viewport.width, viewport.height),
            format!("--remote-debugging-port={port}"),
            format!("--user-data-dir={}", profile.display()),
            "about:blank".to_owned(),
        ],
    }
}

fn free_port() -> Result<u16, String> {
    let listener =
        std::net::TcpListener::bind(("127.0.0.1", 0)).map_err(|error| format!("reserve local port: {error}"))?;
    listener
        .local_addr()
        .map(|address| address.port())
        .map_err(|error| format!("read reserved local port: {error}"))
}

fn create_profile_dir() -> Result<PathBuf, String> {
    let base = std::env::temp_dir();
    for _ in 0..16 {
        let id = NEXT_PROFILE.fetch_add(1, Ordering::Relaxed);
        let directory = base.join(format!("catbus-browser-{}-{id}", std::process::id()));
        match std::fs::create_dir(&directory) {
            Ok(()) => return Ok(directory),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(format!("create browser profile {}: {error}", directory.display()));
            }
        }
    }
    Err("could not create a unique browser profile directory".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalises_urls_and_rejects_other_schemes() {
        let bare = parse_url(&json!({ "url": "example.com/path" })).unwrap();
        assert_eq!(bare, "https://example.com/path");
        let http = parse_url(&json!({ "url": "http://127.0.0.1:8080/" })).unwrap();
        assert_eq!(http, "http://127.0.0.1:8080/");
        assert!(parse_url(&json!({ "url": "file:///etc/passwd" })).is_err());
        assert!(parse_url(&json!({ "url": "javascript:alert(1)" })).is_err());
        assert!(parse_url(&json!({})).is_err());
    }

    #[test]
    fn bounds_dimensions_and_waits() {
        let viewport = parse_viewport(&json!({ "width": 1440, "height": 900 })).unwrap();
        assert_eq!((viewport.width, viewport.height), (1440, 900));
        assert!(parse_viewport(&json!({ "width": 100 })).is_err());
        assert!(parse_viewport(&json!({ "height": 5000 })).is_err());
        assert_eq!(parse_wait_ms(&json!({ "wait_ms": 500 })).unwrap(), 500);
        assert!(parse_wait_ms(&json!({ "wait_ms": 20_000 })).is_err());
    }

    #[test]
    fn truncates_by_characters_not_bytes() {
        let (text, truncated) = take_chars("a\u{e9}bc", 2);
        assert_eq!(text, "a\u{e9}");
        assert!(truncated);
        let (text, truncated) = take_chars("abc", 4);
        assert_eq!(text, "abc");
        assert!(!truncated);
    }

    #[test]
    fn renders_ascii_wireframe_from_layout_boxes() {
        let layout = Layout {
            viewport: LayoutViewport {
                width: 1280.0,
                height: 800.0,
            },
            boxes: vec![
                LayoutBox {
                    x: 0.0,
                    y: 0.0,
                    w: 1280.0,
                    h: 900.0,
                    tag: "body".to_owned(),
                    label: String::new(),
                },
                LayoutBox {
                    x: 40.0,
                    y: 40.0,
                    w: 500.0,
                    h: 80.0,
                    tag: "h1".to_owned(),
                    label: "Bienvenue \u{e9}".to_owned(),
                },
                LayoutBox {
                    x: 40.0,
                    y: 160.0,
                    w: 300.0,
                    h: 60.0,
                    tag: "button".to_owned(),
                    label: "Sign up".to_owned(),
                },
            ],
        };
        let wireframe = render_wireframe(&layout, "https://example.com/");
        assert!(wireframe.contains("Website wireframe: https://example.com/"));
        assert!(wireframe.contains("[h1] Bienvenue ?"));
        assert!(wireframe.contains("[button] Sign up"));
        assert!(wireframe.lines().all(str::is_ascii));
        assert!(wireframe.lines().any(|line| line.contains('+')));
    }

    #[test]
    fn engine_args_cover_supported_engines() {
        let viewport = Viewport {
            width: 1280,
            height: 800,
        };
        let profile = Path::new("/tmp/profile");
        assert_eq!(
            engine_args(Engine::Lightpanda, 9222, profile, viewport),
            ["serve", "--host", "127.0.0.1", "--port", "9222"]
        );
        assert!(
            engine_args(Engine::Obscura, 9222, profile, viewport)
                .iter()
                .any(|arg| arg == "--allow-private-network")
        );
        let chromium = engine_args(Engine::Chromium, 9222, profile, viewport);
        assert!(chromium.iter().any(|arg| arg == "--headless=new"));
        assert!(chromium.iter().any(|arg| arg == "--remote-debugging-port=9222"));
    }

    fn serve_test_page(
        body: &'static str,
    ) -> (
        String,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
        std::thread::JoinHandle<()>,
    ) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_thread = std::sync::Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            while !stop_thread.load(std::sync::atomic::Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _peer)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                        let mut buffer = [0u8; 2048];
                        let _ = std::io::Read::read(&mut stream, &mut buffer);
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = std::io::Write::write_all(&mut stream, response.as_bytes());
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        (format!("http://{address}/"), stop, handle)
    }

    #[tokio::test]
    async fn html_returns_status_and_body() {
        let (url, stop, server) = serve_test_page("<html><body><h1>Hello</h1></body></html>");
        let result = html(&json!({ "url": url })).await.unwrap();
        stop.store(true, Ordering::Relaxed);
        server.join().unwrap();
        assert!(result.starts_with("HTTP 200"));
        assert!(result.contains("<h1>Hello</h1>"));
    }

    #[tokio::test]
    #[ignore = "requires a headless browser"]
    async fn browser_capture_and_wireframe_smoke() {
        let body = "<!doctype html><html><head><style>body{font-family:sans-serif;margin:32px}h1{font-size:42px}button{padding:16px 24px}</style></head><body><header><h1>Smoke Test</h1></header><main><p>Hello world</p><button>Click me</button></main><footer>Footer</footer></body></html>";
        let (url, stop, server) = serve_test_page(body);
        let dir = tempfile::tempdir().unwrap();
        let shot = screenshot(
            &json!({ "url": url, "path": "shot.png", "width": 900, "height": 600 }),
            dir.path(),
        )
        .await
        .unwrap();
        assert!(shot.contains("Screenshot saved:"));
        let png = std::fs::read(dir.path().join("shot.png")).unwrap();
        assert!(png.starts_with(&[0x89, b'P', b'N', b'G']));
        let frame = wireframe(&json!({ "url": url, "width": 900, "height": 600 }))
            .await
            .unwrap();
        stop.store(true, Ordering::Relaxed);
        server.join().unwrap();
        assert!(frame.contains("[h1] Smoke Test"), "{frame}");
        assert!(frame.contains("[button] Click me"), "{frame}");
        assert!(frame.lines().any(|line| line.contains("+-")) || frame.contains('|'));
    }
}
