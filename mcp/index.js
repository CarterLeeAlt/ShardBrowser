#!/usr/bin/env node
// MCP server for the ShardX Launcher.
//
// Bridges an MCP client (Claude, Cursor, …) to:
//   1. the launcher's local automation HTTP API (profiles, proxies,
//      fingerprints, cookies, folders), and
//   2. a launched profile's browser over CDP — driven with **patchright**
//      (a stealth-patched Playwright) so the automation stays undetected.
//
// Config via env:
//   SHARDX_API    base URL of the launcher API  (default http://127.0.0.1:30325)
//   SHARDX_TOKEN  Bearer token from Settings → Automation API  (required)

import { McpServer } from "@modelcontextprotocol/sdk/server/mcp.js";
import { StdioServerTransport } from "@modelcontextprotocol/sdk/server/stdio.js";
import { z } from "zod";
import { chromium } from "patchright";

const API = (process.env.SHARDX_API || "http://127.0.0.1:30325").replace(/\/+$/, "");
const TOKEN = process.env.SHARDX_TOKEN || "";
const API_TIMEOUT_MS = 30_000;
const MAX_HTTP_BODY_BYTES = 4 * 1024 * 1024;
const MAX_CAPTURE_LOG_ENTRIES = 5_000;

// ---------- HTTP API helper ----------

function apiPath(...segments) {
  if (segments.some(segment => !segment || segment === "." || segment === "..")) {
    throw new Error("Invalid launcher API path segment");
  }
  return `/${segments.map(encodeURIComponent).join("/")}`;
}

async function api(path, { method = "GET", body } = {}) {
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), API_TIMEOUT_MS);
  try {
    const res = await fetch(API + path, {
      method,
      headers: {
        ...(TOKEN ? { Authorization: `Bearer ${TOKEN}` } : {}),
        ...(body !== undefined ? { "Content-Type": "application/json" } : {}),
      },
      body: body !== undefined ? JSON.stringify(body) : undefined,
      signal: controller.signal,
    });
    const responseText = await res.text();
    let data;
    try { data = responseText ? JSON.parse(responseText) : null; } catch { data = responseText; }
    if (!res.ok) {
      const msg = data && data.error ? data.error : `HTTP ${res.status}`;
      throw new Error(`${method} ${path} → HTTP ${res.status}: ${msg}`);
    }
    return data;
  } finally {
    clearTimeout(timer);
  }
}

// ---------- CDP (patchright) connection cache ----------

const browsers = new Map(); // profile_id → patchright Browser
const activePage = new Map(); // profile_id → active Page
const dialogHandlers = new Map(); // profile_id → { page, handler }
const captures = new Map(); // profile_id → { page, handler, log }
const mocks = new Map(); // profile_id → Map(pattern → { page, handler })

async function cleanupProfileState(profileId) {
  const capture = captures.get(profileId);
  if (capture) capture.page.off("requestfinished", capture.handler);
  captures.delete(profileId);

  const dialog = dialogHandlers.get(profileId);
  if (dialog) dialog.page.off("dialog", dialog.handler);
  dialogHandlers.delete(profileId);

  const routes = mocks.get(profileId);
  if (routes) {
    for (const [pattern, route] of routes) {
      await route.page.unroute(pattern, route.handler).catch(() => {});
    }
  }
  mocks.delete(profileId);
  activePage.delete(profileId);
}

async function cdpEndpoint(profileId, { autostart = true, headless = false } = {}) {
  const running = await api("/running");
  let entry = running.find((r) => r.profile_id === profileId);
  if (!entry && autostart) {
    const started = await api(apiPath("profiles", profileId, "start"), {
      method: "POST",
      body: { headless },
    });
    entry = { cdp: started.cdp };
  }
  const cdp = entry?.cdp;
  if (!cdp?.http_url) {
    throw new Error(entry
      ? `profile ${profileId} is running without an available CDP endpoint: ${entry.cdp_error || "stop it, then start it through the API or MCP to enable CDP"}`
      : `profile ${profileId} is not running (start it first)`);
  }
  return cdp;
}

async function browserFor(profileId, opts) {
  let b = browsers.get(profileId);
  if (!b || !b.isConnected()) {
    const cdp = await cdpEndpoint(profileId, opts);
    b = await chromium.connectOverCDP(cdp.http_url);
    browsers.set(profileId, b);
  }
  return b;
}

async function contextFor(profileId, opts) {
  const b = await browserFor(profileId, opts);
  return b.contexts()[0] ?? (await b.newContext());
}

// The "active" page for a profile — the one tab tools/actions operate on.
// Persists across calls; falls back to the first real page (or a new one).
async function pageFor(profileId, opts) {
  const ctx = await contextFor(profileId, opts);
  const cur = activePage.get(profileId);
  if (cur && !cur.isClosed() && cur.context() === ctx) return cur;
  const pages = ctx.pages().filter((p) => !p.url().startsWith("devtools://"));
  const p = pages[0] ?? (await ctx.newPage());
  activePage.set(profileId, p);
  return p;
}

// Locator with a default timeout, shared by element actions.
const loc = (page, selector) => page.locator(selector).first();
const TIMEOUT = 15000;

// ---------- helpers ----------

const text = (v) => ({
  content: [{ type: "text", text: typeof v === "string" ? v : JSON.stringify(v, null, 2) }],
});

const toolDefinitions = [];
const registerTool = (...definition) => toolDefinitions.push(definition);

function createMcpServer() {
  const server = new McpServer({ name: "shardx", version: "0.1.0" });
  for (const definition of toolDefinitions) server.tool(...definition);
  return server;
}

// ================= API tools =================

registerTool(
  "list_profiles",
  "List persistent profiles with their running state and CDP endpoint.",
  {},
  async () => text(await api("/profiles")),
);

registerTool(
  "get_profile",
  "Get a profile's full stored config by id.",
  { id: z.string() },
  async ({ id }) => text(await api(apiPath("profiles", id))),
);

registerTool(
  "new_fingerprint",
  "Generate a fresh uniquified fingerprint (random platform_version, host-aware CPU/RAM, clamped screen). Not persisted.",
  { platform: z.enum(["Windows", "macOS", "Linux"]).optional() },
  async ({ platform }) =>
    text(await api(platform ? apiPath("fingerprint", "new", platform) : "/fingerprint/new")),
);

const manualDisplayName = z.string().describe("Use only English letters, digits, spaces, and . - _ ( ). Leading and trailing ordinary spaces are removed.");

registerTool(
  "create_profile",
  "Create a persistent profile. If `fingerprint` is omitted, a new one is generated for `platform` (or the host OS). `proxy` is a string added to the store; `folder` files it.",
  {
    name: manualDisplayName.optional(),
    notes: z.string().optional(),
    folder: z.string().optional(),
    proxy: z.string().optional(),
    proxy_id: z.string().optional(),
    platform: z.enum(["Windows", "macOS", "Linux"]).optional(),
    fingerprint: z.any().optional(),
    extensions: z.array(z.string()).optional(),
  },
  async ({ name, notes, folder, proxy, proxy_id, platform, fingerprint, extensions }) => {
    if (!fingerprint) {
      const fp = await api(platform ? apiPath("fingerprint", "new", platform) : "/fingerprint/new");
      fingerprint = fp.fingerprint;
    }
    const path = folder ? apiPath("folders", folder, "profiles") : "/profiles";
    const body = { name, notes, proxy, proxy_id, fingerprint, extensions };
    if (folder) delete body.folder; // folder comes from the path
    return text(await api(path, { method: "POST", body }));
  },
);

registerTool(
  "create_temporary_profile",
  "Create a TEMPORARY profile (hidden from the list, auto-deleted on close). Random/specified fingerprint, optional inline proxy string.",
  {
    fingerprint_id: z.string().optional(),
    platform: z.enum(["Windows", "macOS", "Linux"]).optional(),
    proxy: z.string().optional(),
    name: manualDisplayName.optional(),
    folder: z.string().optional(),
    extensions: z.array(z.string()).optional(),
  },
  async (args) => text(await api("/profiles/temporary", { method: "POST", body: args })),
);

registerTool(
  "edit_profile",
  "Edit a profile. Only provided fields change; `fingerprint` replaces it verbatim; folder:'' unfiles; proxy_id:'' unbinds.",
  {
    id: z.string(),
    name: manualDisplayName.optional(),
    notes: z.string().optional(),
    folder: z.string().optional(),
    proxy_id: z.string().optional(),
    proxy: z.string().optional(),
    fingerprint: z.any().optional(),
    extensions: z.array(z.string()).optional(),
  },
  async ({ id, ...body }) => text(await api(apiPath("profiles", id), { method: "PATCH", body })),
);

registerTool(
  "delete_profile",
  "Move a stopped persistent profile and its complete browser data to the 7-day recycle bin. Temporary profiles are permanently deleted.",
  { id: z.string() },
  async ({ id }) => text(await api(apiPath("profiles", id), { method: "DELETE" })),
);

registerTool(
  "start_profile",
  "Launch a profile with CDP. Returns { pid, cdp:{ web_socket_debugger_url, http_url } }. Set headless to run without a window.",
  { id: z.string(), headless: z.boolean().optional() },
  async ({ id, headless }) =>
    text(await api(apiPath("profiles", id, "start"), { method: "POST", body: { headless: !!headless } })),
);

registerTool(
  "stop_profile",
  "Stop a profile's browser (graceful).",
  { id: z.string() },
  async ({ id }) => {
    await cleanupProfileState(id);
    const b = browsers.get(id);
    if (b) { try { await b.close(); } catch {} browsers.delete(id); }
    return text(await api(apiPath("profiles", id, "stop"), { method: "POST" }));
  },
);

registerTool(
  "list_running",
  "List running profiles with pid and CDP endpoint.",
  {},
  async () => text(await api("/running")),
);

registerTool("list_fingerprints", "List the fingerprint library entries.", {}, async () =>
  text(await api("/fingerprints")),
);

registerTool("list_folders", "List folder tags.", {}, async () => text(await api("/folders")));

registerTool(
  "rename_folder",
  "Rename a folder (retags its profiles).",
  { folder: z.string(), name: z.string() },
  async ({ folder, name }) =>
    text(await api(apiPath("folders", folder), { method: "PATCH", body: { name } })),
);

registerTool(
  "delete_folder",
  "Delete a folder. delete_profiles=true moves persistent profiles to the 7-day recycle bin and deletes temporary profiles; false unfiles them.",
  { folder: z.string(), delete_profiles: z.boolean().optional() },
  async ({ folder, delete_profiles }) =>
    text(
      await api(
        `${apiPath("folders", folder)}?delete_profiles=${delete_profiles ? "true" : "false"}`,
        { method: "DELETE" },
      ),
    ),
);

registerTool("list_proxies", "List stored proxies with the latest test snapshot for each current connection. Credentials are omitted.", {}, async () =>
  text(await api("/proxies")),
);

registerTool(
  "add_proxy",
  "Add a proxy to the store. Pass `proxy` as a string (scheme://user:pass@host:port) or explicit fields. Omit or leave `name` blank to use host:port.",
  {
    proxy: z.string().optional(),
    kind: z.enum(["socks5", "http", "https"]).optional(),
    host: z.string().optional(),
    port: z.number().optional(),
    username: z.string().optional(),
    password: z.string().optional(),
    name: manualDisplayName.optional(),
    country: z.string().optional(),
    notes: z.string().optional(),
  },
  async (args) => text(await api("/proxies", { method: "POST", body: args })),
);

registerTool(
  "delete_proxy",
  "Delete a stored proxy by id.",
  { id: z.string() },
  async ({ id }) => text(await api(apiPath("proxies", id), { method: "DELETE" })),
);

registerTool(
  "export_cookies",
  "Export a profile's cookies (decrypted).",
  { id: z.string() },
  async ({ id }) => text(await api(apiPath("profiles", id, "cookies"))),
);

registerTool(
  "import_cookies",
  "Import cookies into a STOPPED profile.",
  { id: z.string(), cookies: z.array(z.any()) },
  async ({ id, cookies }) =>
    text(await api(apiPath("profiles", id, "cookies"), { method: "POST", body: { cookies } })),
);

registerTool("list_extensions", "List library extensions, reference counts, and per-item errors.", {}, async () => text(await api("/extensions")));
registerTool("import_extension", "Import a Manifest V3 folder, CRX, or ZIP from a local path on the launcher host.", { path: z.string() }, async body => text(await api("/extensions", { method: "POST", body })));
registerTool("delete_extension", "Delete an extension only when no profile or recycle-bin item references it.", { id: z.string() }, async ({ id }) => text(await api(apiPath("extensions", id), { method: "DELETE" })));
registerTool("list_trash", "List recycled profiles and their 7-day expiry dates.", {}, async () => text(await api("/trash")));
registerTool("restore_trash", "Restore a recycled profile with its original identity and complete browser data.", { id: z.string() }, async ({ id }) => text(await api(apiPath("trash", id, "restore"), { method: "POST" })));
registerTool("purge_trash", "Permanently delete one recycle-bin item and its browser data. This cannot be undone.", { id: z.string() }, async ({ id }) => text(await api(apiPath("trash", id), { method: "DELETE" })));
registerTool("empty_trash", "Permanently delete all recycle-bin items and their browser data. This cannot be undone.", {}, async () => text(await api("/trash", { method: "DELETE" })));

// ================= CDP browser tools (patchright) =================

registerTool(
  "browser_navigate",
  "Open a URL in the profile's browser (starts it with CDP if needed). Set headless to launch without a window.",
  { profile_id: z.string(), url: z.string(), headless: z.boolean().optional() },
  async ({ profile_id, url, headless }) => {
    const page = await pageFor(profile_id, { headless: !!headless });
    await page.goto(url, { waitUntil: "domcontentloaded", timeout: 60000 });
    return text({ url: page.url(), title: await page.title() });
  },
);

registerTool(
  "browser_evaluate",
  "Run a JavaScript expression in the active page and return the result.",
  { profile_id: z.string(), expression: z.string() },
  async ({ profile_id, expression }) => {
    const page = await pageFor(profile_id);
    const result = await page.evaluate(expression);
    return text(result === undefined ? "undefined" : result);
  },
);

registerTool(
  "browser_content",
  "Return the active page's full HTML.",
  { profile_id: z.string() },
  async ({ profile_id }) => text(await (await pageFor(profile_id)).content()),
);

registerTool(
  "browser_screenshot",
  "Screenshot the active page (PNG).",
  { profile_id: z.string(), full_page: z.boolean().optional() },
  async ({ profile_id, full_page }) => {
    const page = await pageFor(profile_id);
    const buf = await page.screenshot({ fullPage: !!full_page });
    return { content: [{ type: "image", data: buf.toString("base64"), mimeType: "image/png" }] };
  },
);

registerTool(
  "browser_click",
  "Click the first element matching a CSS selector.",
  { profile_id: z.string(), selector: z.string() },
  async ({ profile_id, selector }) => {
    const page = await pageFor(profile_id);
    await page.click(selector, { timeout: 15000 });
    return text(`clicked ${selector}`);
  },
);

registerTool(
  "browser_fill",
  "Fill an input/textarea matching a CSS selector with text.",
  { profile_id: z.string(), selector: z.string(), text: z.string() },
  async ({ profile_id, selector, text: value }) => {
    const page = await pageFor(profile_id);
    await page.fill(selector, value, { timeout: 15000 });
    return text(`filled ${selector}`);
  },
);

registerTool(
  "browser_current_url",
  "Return the active page's current URL and title.",
  { profile_id: z.string() },
  async ({ profile_id }) => {
    const page = await pageFor(profile_id);
    return text({ url: page.url(), title: await page.title() });
  },
);

// ---- navigation ----

registerTool("browser_back", "Go back in history.", { profile_id: z.string() }, async ({ profile_id }) => {
  const page = await pageFor(profile_id);
  await page.goBack({ waitUntil: "domcontentloaded" }).catch(() => {});
  return text({ url: page.url() });
});

registerTool("browser_forward", "Go forward in history.", { profile_id: z.string() }, async ({ profile_id }) => {
  const page = await pageFor(profile_id);
  await page.goForward({ waitUntil: "domcontentloaded" }).catch(() => {});
  return text({ url: page.url() });
});

registerTool(
  "browser_reload",
  "Reload the active page.",
  { profile_id: z.string() },
  async ({ profile_id }) => {
    const page = await pageFor(profile_id);
    await page.reload({ waitUntil: "domcontentloaded" });
    return text({ url: page.url() });
  },
);

// ---- waiting ----

registerTool(
  "browser_wait_for_selector",
  "Wait until an element matching the selector reaches a state.",
  {
    profile_id: z.string(),
    selector: z.string(),
    state: z.enum(["attached", "detached", "visible", "hidden"]).optional(),
    timeout_ms: z.number().optional(),
  },
  async ({ profile_id, selector, state, timeout_ms }) => {
    const page = await pageFor(profile_id);
    await page.waitForSelector(selector, { state: state ?? "visible", timeout: timeout_ms ?? 30000 });
    return text(`ready: ${selector}`);
  },
);

registerTool(
  "browser_wait_for_load",
  "Wait for a page load state (load | domcontentloaded | networkidle).",
  { profile_id: z.string(), state: z.enum(["load", "domcontentloaded", "networkidle"]).optional() },
  async ({ profile_id, state }) => {
    const page = await pageFor(profile_id);
    await page.waitForLoadState(state ?? "load");
    return text(`load state: ${state ?? "load"}`);
  },
);

registerTool(
  "browser_wait",
  "Wait a fixed number of milliseconds.",
  { profile_id: z.string(), ms: z.number() },
  async ({ profile_id, ms }) => {
    const page = await pageFor(profile_id);
    await page.waitForTimeout(ms);
    return text(`waited ${ms}ms`);
  },
);

// ---- reading ----

registerTool(
  "browser_get_text",
  "Return innerText of the first element matching the selector.",
  { profile_id: z.string(), selector: z.string() },
  async ({ profile_id, selector }) => {
    const page = await pageFor(profile_id);
    return text(await loc(page, selector).innerText({ timeout: TIMEOUT }));
  },
);

registerTool(
  "browser_get_attribute",
  "Return an attribute of the first element matching the selector.",
  { profile_id: z.string(), selector: z.string(), name: z.string() },
  async ({ profile_id, selector, name }) => {
    const page = await pageFor(profile_id);
    const v = await loc(page, selector).getAttribute(name, { timeout: TIMEOUT });
    return text(v ?? "null");
  },
);

registerTool(
  "browser_get_html",
  "Return outerHTML of a selector (or the whole document when omitted).",
  { profile_id: z.string(), selector: z.string().optional() },
  async ({ profile_id, selector }) => {
    const page = await pageFor(profile_id);
    if (!selector) return text(await page.content());
    return text(await loc(page, selector).evaluate((el) => el.outerHTML));
  },
);

registerTool(
  "browser_exists",
  "Whether at least one element matches the selector.",
  { profile_id: z.string(), selector: z.string() },
  async ({ profile_id, selector }) => {
    const page = await pageFor(profile_id);
    return text({ exists: (await page.locator(selector).count()) > 0 });
  },
);

registerTool(
  "browser_count",
  "Count elements matching the selector.",
  { profile_id: z.string(), selector: z.string() },
  async ({ profile_id, selector }) => {
    const page = await pageFor(profile_id);
    return text({ count: await page.locator(selector).count() });
  },
);

registerTool(
  "browser_links",
  "List anchor links on the page as { text, href }.",
  { profile_id: z.string() },
  async ({ profile_id }) => {
    const page = await pageFor(profile_id);
    return text(
      await page.evaluate(() =>
        Array.from(document.querySelectorAll("a[href]"))
          .map((a) => ({ text: a.innerText.trim().slice(0, 120), href: a.href }))
          .filter((l) => l.href),
      ),
    );
  },
);

// ---- interaction ----

registerTool(
  "browser_type",
  "Type text into an element key-by-key (good for inputs that watch keystrokes).",
  { profile_id: z.string(), selector: z.string(), text: z.string(), delay_ms: z.number().optional() },
  async ({ profile_id, selector, text: value, delay_ms }) => {
    const page = await pageFor(profile_id);
    await loc(page, selector).pressSequentially(value, { delay: delay_ms ?? 20, timeout: TIMEOUT });
    return text(`typed into ${selector}`);
  },
);

registerTool(
  "browser_press",
  "Press a keyboard key on the active page (e.g. Enter, Escape, Control+A, ArrowDown).",
  { profile_id: z.string(), key: z.string() },
  async ({ profile_id, key }) => {
    const page = await pageFor(profile_id);
    await page.keyboard.press(key);
    return text(`pressed ${key}`);
  },
);

registerTool(
  "browser_hover",
  "Hover the first element matching the selector.",
  { profile_id: z.string(), selector: z.string() },
  async ({ profile_id, selector }) => {
    const page = await pageFor(profile_id);
    await loc(page, selector).hover({ timeout: TIMEOUT });
    return text(`hovered ${selector}`);
  },
);

registerTool(
  "browser_select_option",
  "Select an option in a <select> by value (or label).",
  { profile_id: z.string(), selector: z.string(), value: z.string(), by: z.enum(["value", "label"]).optional() },
  async ({ profile_id, selector, value, by }) => {
    const page = await pageFor(profile_id);
    const arg = by === "label" ? { label: value } : { value };
    const picked = await loc(page, selector).selectOption(arg, { timeout: TIMEOUT });
    return text({ selected: picked });
  },
);

registerTool(
  "browser_set_checkbox",
  "Check or uncheck a checkbox/radio.",
  { profile_id: z.string(), selector: z.string(), checked: z.boolean() },
  async ({ profile_id, selector, checked }) => {
    const page = await pageFor(profile_id);
    await loc(page, selector).setChecked(checked, { timeout: TIMEOUT });
    return text(`${checked ? "checked" : "unchecked"} ${selector}`);
  },
);

registerTool(
  "browser_focus",
  "Focus the first element matching the selector.",
  { profile_id: z.string(), selector: z.string() },
  async ({ profile_id, selector }) => {
    const page = await pageFor(profile_id);
    await loc(page, selector).focus({ timeout: TIMEOUT });
    return text(`focused ${selector}`);
  },
);

registerTool(
  "browser_scroll",
  "Scroll: to an element (selector) or by a pixel delta (dy / dx).",
  { profile_id: z.string(), selector: z.string().optional(), dy: z.number().optional(), dx: z.number().optional() },
  async ({ profile_id, selector, dy, dx }) => {
    const page = await pageFor(profile_id);
    if (selector) {
      await loc(page, selector).scrollIntoViewIfNeeded({ timeout: TIMEOUT });
      return text(`scrolled to ${selector}`);
    }
    await page.mouse.wheel(dx ?? 0, dy ?? 600);
    return text(`scrolled by (${dx ?? 0}, ${dy ?? 600})`);
  },
);

registerTool(
  "browser_set_files",
  "Set files on a file <input> (upload).",
  { profile_id: z.string(), selector: z.string(), paths: z.array(z.string()) },
  async ({ profile_id, selector, paths }) => {
    const page = await pageFor(profile_id);
    await loc(page, selector).setInputFiles(paths, { timeout: TIMEOUT });
    return text(`set ${paths.length} file(s) on ${selector}`);
  },
);

registerTool(
  "browser_element_screenshot",
  "Screenshot a single element (PNG).",
  { profile_id: z.string(), selector: z.string() },
  async ({ profile_id, selector }) => {
    const page = await pageFor(profile_id);
    const buf = await loc(page, selector).screenshot({ timeout: TIMEOUT });
    return { content: [{ type: "image", data: buf.toString("base64"), mimeType: "image/png" }] };
  },
);

registerTool(
  "browser_set_viewport",
  "Set the page viewport size.",
  { profile_id: z.string(), width: z.number(), height: z.number() },
  async ({ profile_id, width, height }) => {
    const page = await pageFor(profile_id);
    await page.setViewportSize({ width, height });
    return text({ width, height });
  },
);

registerTool(
  "browser_pdf",
  "Render the active page to PDF (headless Chromium only). Returns base64.",
  { profile_id: z.string() },
  async ({ profile_id }) => {
    const page = await pageFor(profile_id);
    const buf = await page.pdf({ printBackground: true });
    return { content: [{ type: "text", text: buf.toString("base64") }] };
  },
);

registerTool(
  "browser_get_cookies",
  "Return the browser context's cookies (live, from the running browser).",
  { profile_id: z.string() },
  async ({ profile_id }) => text(await (await contextFor(profile_id)).cookies()),
);

// ---- tabs ----

registerTool(
  "browser_list_tabs",
  "List open tabs as { index, url, title, active }.",
  { profile_id: z.string() },
  async ({ profile_id }) => {
    const ctx = await contextFor(profile_id);
    const cur = activePage.get(profile_id);
    const pages = ctx.pages();
    const out = [];
    for (let i = 0; i < pages.length; i++) {
      out.push({ index: i, url: pages[i].url(), title: await pages[i].title().catch(() => ""), active: pages[i] === cur });
    }
    return text(out);
  },
);

registerTool(
  "browser_open_tab",
  "Open a new tab (optionally navigating to a URL) and make it active.",
  { profile_id: z.string(), url: z.string().optional() },
  async ({ profile_id, url }) => {
    const ctx = await contextFor(profile_id);
    const page = await ctx.newPage();
    if (url) await page.goto(url, { waitUntil: "domcontentloaded", timeout: 60000 });
    activePage.set(profile_id, page);
    return text({ url: page.url(), title: await page.title() });
  },
);

registerTool(
  "browser_switch_tab",
  "Make the tab at `index` (from browser_list_tabs) the active one.",
  { profile_id: z.string(), index: z.number() },
  async ({ profile_id, index }) => {
    const ctx = await contextFor(profile_id);
    const page = ctx.pages()[index];
    if (!page) throw new Error(`no tab at index ${index}`);
    await page.bringToFront().catch(() => {});
    activePage.set(profile_id, page);
    return text({ url: page.url(), title: await page.title() });
  },
);

registerTool(
  "browser_close_tab",
  "Close a tab by index (defaults to the active tab).",
  { profile_id: z.string(), index: z.number().optional() },
  async ({ profile_id, index }) => {
    const ctx = await contextFor(profile_id);
    const pages = ctx.pages();
    const page = index === undefined ? activePage.get(profile_id) : pages[index];
    if (!page) throw new Error(`no tab to close`);
    await page.close();
    activePage.delete(profile_id);
    return text(`closed tab`);
  },
);

// ---- more reading ----

registerTool(
  "browser_text",
  "Return the page's visible text (document.body.innerText) — cheap way to read content.",
  { profile_id: z.string() },
  async ({ profile_id }) => {
    const page = await pageFor(profile_id);
    return text(await page.evaluate(() => document.body?.innerText ?? ""));
  },
);

registerTool(
  "browser_element_state",
  "Element state: count, visible, enabled, checked.",
  { profile_id: z.string(), selector: z.string() },
  async ({ profile_id, selector }) => {
    const page = await pageFor(profile_id);
    const l = page.locator(selector).first();
    const count = await page.locator(selector).count();
    if (count === 0) return text({ count: 0, visible: false, enabled: false, checked: false });
    return text({
      count,
      visible: await l.isVisible().catch(() => false),
      enabled: await l.isEnabled().catch(() => false),
      checked: await l.isChecked().catch(() => false),
    });
  },
);

registerTool(
  "browser_bounding_box",
  "Bounding box {x,y,width,height} of an element (or null if not visible).",
  { profile_id: z.string(), selector: z.string() },
  async ({ profile_id, selector }) => {
    const page = await pageFor(profile_id);
    return text(await loc(page, selector).boundingBox());
  },
);

// ---- more waiting ----

registerTool(
  "browser_wait_for_url",
  "Wait until the page URL matches (glob/substring).",
  { profile_id: z.string(), url: z.string(), timeout_ms: z.number().optional() },
  async ({ profile_id, url, timeout_ms }) => {
    const page = await pageFor(profile_id);
    await page.waitForURL(url, { timeout: timeout_ms ?? 30000 });
    return text({ url: page.url() });
  },
);

registerTool(
  "browser_wait_for_function",
  "Wait until a JS expression evaluates truthy in the page.",
  { profile_id: z.string(), expression: z.string(), timeout_ms: z.number().optional() },
  async ({ profile_id, expression, timeout_ms }) => {
    const page = await pageFor(profile_id);
    await page.waitForFunction(expression, undefined, { timeout: timeout_ms ?? 30000 });
    return text("condition met");
  },
);

// ---- more interaction ----

registerTool(
  "browser_double_click",
  "Double-click an element.",
  { profile_id: z.string(), selector: z.string() },
  async ({ profile_id, selector }) => {
    await loc(await pageFor(profile_id), selector).dblclick({ timeout: TIMEOUT });
    return text(`double-clicked ${selector}`);
  },
);

registerTool(
  "browser_right_click",
  "Right-click (context-menu) an element.",
  { profile_id: z.string(), selector: z.string() },
  async ({ profile_id, selector }) => {
    await loc(await pageFor(profile_id), selector).click({ button: "right", timeout: TIMEOUT });
    return text(`right-clicked ${selector}`);
  },
);

registerTool(
  "browser_drag",
  "Drag one element onto another.",
  { profile_id: z.string(), from: z.string(), to: z.string() },
  async ({ profile_id, from, to }) => {
    const page = await pageFor(profile_id);
    await loc(page, from).dragTo(loc(page, to), { timeout: TIMEOUT });
    return text(`dragged ${from} → ${to}`);
  },
);

registerTool(
  "browser_mouse_click",
  "Click at absolute viewport coordinates (for canvas/maps).",
  { profile_id: z.string(), x: z.number(), y: z.number() },
  async ({ profile_id, x, y }) => {
    await (await pageFor(profile_id)).mouse.click(x, y);
    return text(`clicked at (${x}, ${y})`);
  },
);

registerTool(
  "browser_scroll_to_bottom",
  "Scroll to the bottom of the page (triggers lazy/infinite load).",
  { profile_id: z.string() },
  async ({ profile_id }) => {
    const page = await pageFor(profile_id);
    await page.evaluate(() => window.scrollTo(0, document.body.scrollHeight));
    return text("scrolled to bottom");
  },
);

// ---- storage / network ----

registerTool(
  "browser_set_cookies",
  "Add cookies to the browser context (Playwright format: name, value, and domain+path or url).",
  { profile_id: z.string(), cookies: z.array(z.any()) },
  async ({ profile_id, cookies }) => {
    await (await contextFor(profile_id)).addCookies(cookies);
    return text(`added ${cookies.length} cookie(s)`);
  },
);

registerTool(
  "browser_clear_cookies",
  "Clear all cookies in the browser context.",
  { profile_id: z.string() },
  async ({ profile_id }) => {
    await (await contextFor(profile_id)).clearCookies();
    return text("cookies cleared");
  },
);

registerTool(
  "browser_local_storage",
  "Read/write the page's localStorage. action: get | set | remove | clear.",
  {
    profile_id: z.string(),
    action: z.enum(["get", "set", "remove", "clear"]),
    key: z.string().optional(),
    value: z.string().optional(),
  },
  async ({ profile_id, action, key, value }) => {
    const page = await pageFor(profile_id);
    const r = await page.evaluate(
      ({ action, key, value }) => {
        if (action === "get") {
          if (key) return localStorage.getItem(key);
          return Object.fromEntries(Object.keys(localStorage).map((k) => [k, localStorage.getItem(k)]));
        }
        if (action === "set") { localStorage.setItem(key, value ?? ""); return "ok"; }
        if (action === "remove") { localStorage.removeItem(key); return "ok"; }
        localStorage.clear();
        return "ok";
      },
      { action, key, value },
    );
    return text(r);
  },
);

registerTool(
  "browser_set_extra_headers",
  "Set extra HTTP headers sent on every request (e.g. Authorization). Empty object clears.",
  { profile_id: z.string(), headers: z.record(z.string()) },
  async ({ profile_id, headers }) => {
    await (await pageFor(profile_id)).setExtraHTTPHeaders(headers);
    return text({ headers: Object.keys(headers) });
  },
);

registerTool(
  "browser_dialog",
  "Auto-handle native dialogs (alert/confirm/prompt). action: accept | dismiss | off.",
  { profile_id: z.string(), action: z.enum(["accept", "dismiss", "off"]), prompt_text: z.string().optional() },
  async ({ profile_id, action, prompt_text }) => {
    const page = await pageFor(profile_id);
    const prev = dialogHandlers.get(profile_id);
    if (prev) { prev.page.off("dialog", prev.handler); dialogHandlers.delete(profile_id); }
    if (action !== "off") {
      const handler = async (d) => {
        try { action === "accept" ? await d.accept(prompt_text) : await d.dismiss(); } catch {}
      };
      page.on("dialog", handler);
      dialogHandlers.set(profile_id, { page, handler });
    }
    return text(`dialog handling: ${action}`);
  },
);

registerTool(
  "browser_block_resources",
  "Abort matching resource types for speed (image, media, font, stylesheet, script, …). Empty list unblocks.",
  { profile_id: z.string(), types: z.array(z.string()) },
  async ({ profile_id, types }) => {
    const page = await pageFor(profile_id);
    await page.unroute("**/*").catch(() => {});
    if (types.length) {
      const blocked = new Set(types);
      await page.route("**/*", (route) =>
        blocked.has(route.request().resourceType()) ? route.abort() : route.continue(),
      );
    }
    return text(`blocking: ${types.join(", ") || "none"}`);
  },
);

// ---- frames ----

registerTool(
  "browser_frames",
  "List the page's frames as { index, name, url }.",
  { profile_id: z.string() },
  async ({ profile_id }) => {
    const page = await pageFor(profile_id);
    return text(page.frames().map((f, i) => ({ index: i, name: f.name(), url: f.url() })));
  },
);

registerTool(
  "browser_frame_evaluate",
  "Evaluate JS inside a frame matched by URL substring or name.",
  { profile_id: z.string(), frame: z.string(), expression: z.string() },
  async ({ profile_id, frame, expression }) => {
    const page = await pageFor(profile_id);
    const fr = page.frames().find((f) => f.url().includes(frame) || f.name() === frame);
    if (!fr) throw new Error(`no frame matching "${frame}"`);
    const r = await fr.evaluate(expression);
    return text(r === undefined ? "undefined" : r);
  },
);

// ---- scraping helpers ----

registerTool(
  "browser_get_texts",
  "innerText of ALL elements matching the selector (scrape lists/tables).",
  { profile_id: z.string(), selector: z.string() },
  async ({ profile_id, selector }) =>
    text(await (await pageFor(profile_id)).locator(selector).allInnerTexts()),
);

registerTool(
  "browser_input_value",
  "Current value of an input / textarea / select.",
  { profile_id: z.string(), selector: z.string() },
  async ({ profile_id, selector }) =>
    text(await loc(await pageFor(profile_id), selector).inputValue({ timeout: TIMEOUT })),
);

registerTool(
  "browser_insert_text",
  "Insert text into the focused element (fast; no per-key events).",
  { profile_id: z.string(), text: z.string() },
  async ({ profile_id, text: value }) => {
    await (await pageFor(profile_id)).keyboard.insertText(value);
    return text("inserted");
  },
);

registerTool(
  "browser_aria_snapshot",
  "Accessibility-tree snapshot of the page (or a selector) — a compact, agent-friendly view of the UI.",
  { profile_id: z.string(), selector: z.string().optional() },
  async ({ profile_id, selector }) => {
    const page = await pageFor(profile_id);
    const target = selector ? page.locator(selector).first() : page.locator("body");
    return text(await target.ariaSnapshot());
  },
);

// ---- network: wait / capture / mock ----

registerTool(
  "browser_wait_for_response",
  "Wait for a response whose URL matches (glob/substring); returns { url, status }.",
  { profile_id: z.string(), url_pattern: z.string(), timeout_ms: z.number().optional() },
  async ({ profile_id, url_pattern, timeout_ms }) => {
    const page = await pageFor(profile_id);
    const resp = await page.waitForResponse(url_pattern, { timeout: timeout_ms ?? 30000 });
    return text({ url: resp.url(), status: resp.status() });
  },
);

registerTool(
  "browser_capture_start",
  "Start logging finished network requests for the profile.",
  { profile_id: z.string() },
  async ({ profile_id }) => {
    const page = await pageFor(profile_id);
    const prev = captures.get(profile_id);
    if (prev) prev.page.off("requestfinished", prev.handler);
    const log = [];
    const handler = async (req) => {
      try {
        const r = await req.response();
        log.push({ method: req.method(), url: req.url(), status: r ? r.status() : null, type: req.resourceType() });
        if (log.length > MAX_CAPTURE_LOG_ENTRIES) log.shift();
      } catch {}
    };
    page.on("requestfinished", handler);
    captures.set(profile_id, { page, handler, log });
    return text("capturing network");
  },
);

registerTool(
  "browser_capture_stop",
  "Stop logging and return the captured requests.",
  { profile_id: z.string() },
  async ({ profile_id }) => {
    const c = captures.get(profile_id);
    if (!c) return text([]);
    c.page.off("requestfinished", c.handler);
    captures.delete(profile_id);
    return text(c.log);
  },
);

registerTool(
  "browser_mock",
  "Fulfill requests matching a URL glob with a canned response (status/body/content_type).",
  {
    profile_id: z.string(),
    url_pattern: z.string(),
    status: z.number().optional(),
    body: z.string().optional(),
    content_type: z.string().optional(),
  },
  async ({ profile_id, url_pattern, status, body, content_type }) => {
    const page = await pageFor(profile_id);
    const handler = (route) =>
      route.fulfill({
        status: status ?? 200,
        contentType: content_type ?? "application/json",
        body: body ?? "",
      });
    await page.route(url_pattern, handler);
    let m = mocks.get(profile_id);
    if (!m) { m = new Map(); mocks.set(profile_id, m); }
    const previous = m.get(url_pattern);
    if (previous) await previous.page.unroute(url_pattern, previous.handler).catch(() => {});
    m.set(url_pattern, { page, handler });
    return text(`mocking ${url_pattern}`);
  },
);

registerTool(
  "browser_unmock",
  "Remove a mock for a pattern (or all mocks when omitted).",
  { profile_id: z.string(), url_pattern: z.string().optional() },
  async ({ profile_id, url_pattern }) => {
    const page = await pageFor(profile_id);
    const m = mocks.get(profile_id);
    if (url_pattern) {
      const route = m?.get(url_pattern);
      if (route) await route.page.unroute(url_pattern, route.handler).catch(() => {});
      else await page.unroute(url_pattern).catch(() => {});
      m?.delete(url_pattern);
    } else {
      for (const [pattern, route] of m ?? []) {
        await route.page.unroute(pattern, route.handler).catch(() => {});
      }
      mocks.delete(profile_id);
    }
    return text("unmocked");
  },
);

// ---- downloads ----

registerTool(
  "browser_wait_for_download",
  "Wait for a download to start, save it into `dir`, and return the saved path.",
  { profile_id: z.string(), dir: z.string(), timeout_ms: z.number().optional() },
  async ({ profile_id, dir, timeout_ms }) => {
    const page = await pageFor(profile_id);
    const dl = await page.waitForEvent("download", { timeout: timeout_ms ?? 60000 });
    const out = `${dir.replace(/[/\\]+$/, "")}/${dl.suggestedFilename()}`;
    await dl.saveAs(out);
    return text({ path: out, url: dl.url() });
  },
);

registerTool(
  "browser_press_on",
  "Press a key while a specific element is focused (e.g. Enter in a search box).",
  { profile_id: z.string(), selector: z.string(), key: z.string() },
  async ({ profile_id, selector, key }) => {
    await loc(await pageFor(profile_id), selector).press(key, { timeout: TIMEOUT });
    return text(`pressed ${key} on ${selector}`);
  },
);

registerTool(
  "browser_intercept",
  "Modify matching requests in flight: override/add request headers, replace POST data, or abort. Remove with browser_unmock.",
  {
    profile_id: z.string(),
    url_pattern: z.string(),
    headers: z.record(z.string()).optional(),
    post_data: z.string().optional(),
    abort: z.boolean().optional(),
  },
  async ({ profile_id, url_pattern, headers, post_data, abort }) => {
    const page = await pageFor(profile_id);
    const handler = (route) => {
      if (abort) return route.abort();
      const overrides = {};
      if (headers) overrides.headers = { ...route.request().headers(), ...headers };
      if (post_data !== undefined) overrides.postData = post_data;
      return route.continue(overrides);
    };
    await page.route(url_pattern, handler);
    let m = mocks.get(profile_id);
    if (!m) { m = new Map(); mocks.set(profile_id, m); }
    const previous = m.get(url_pattern);
    if (previous) await previous.page.unroute(url_pattern, previous.handler).catch(() => {});
    m.set(url_pattern, { page, handler });
    return text(`intercepting ${url_pattern}`);
  },
);

registerTool(
  "browser_set_network_conditions",
  "Emulate network via CDP: offline, latency, and throughput (kbps). Omit/false/0 to reset to unlimited.",
  {
    profile_id: z.string(),
    offline: z.boolean().optional(),
    latency_ms: z.number().optional(),
    download_kbps: z.number().optional(),
    upload_kbps: z.number().optional(),
  },
  async ({ profile_id, offline, latency_ms, download_kbps, upload_kbps }) => {
    const page = await pageFor(profile_id);
    const client = await page.context().newCDPSession(page);
    await client.send("Network.enable");
    await client.send("Network.emulateNetworkConditions", {
      offline: !!offline,
      latency: latency_ms ?? 0,
      downloadThroughput: download_kbps ? Math.round((download_kbps * 1024) / 8) : -1,
      uploadThroughput: upload_kbps ? Math.round((upload_kbps * 1024) / 8) : -1,
    });
    await client.detach().catch(() => {});
    return text({ offline: !!offline, latency_ms: latency_ms ?? 0, download_kbps: download_kbps ?? 0, upload_kbps: upload_kbps ?? 0 });
  },
);

// ---------- run ----------
//
// Two transports:
//   * stdio (default) — the MCP client spawns this process and talks over
//     stdin/stdout.  Standard, works with any client.
//   * HTTP (when MCP_HTTP_PORT is set) — listens on 127.0.0.1:<port>/mcp so
//     the ShardX app can host it as a managed child and clients connect by
//     URL.  Used by the launcher's "embed MCP" option.

const httpPort = process.env.MCP_HTTP_PORT ? Number(process.env.MCP_HTTP_PORT) : 0;

if (httpPort) {
  const { StreamableHTTPServerTransport } = await import(
    "@modelcontextprotocol/sdk/server/streamableHttp.js"
  );
  const { isInitializeRequest } = await import("@modelcontextprotocol/sdk/types.js");
  const { randomUUID } = await import("node:crypto");
  const http = await import("node:http");

  const sessions = new Map();

  function respondWithError(res, status, code, message) {
    res.writeHead(status, { "Content-Type": "application/json" });
    res.end(JSON.stringify({ jsonrpc: "2.0", error: { code, message }, id: null }));
  }

  http
    .createServer((req, res) => {
      if (req.url?.split("?", 1)[0] !== "/mcp") {
        respondWithError(res, 404, -32001, "MCP endpoint not found");
        return;
      }
      const declaredLength = Number(req.headers["content-length"] ?? 0);
      if (Number.isFinite(declaredLength) && declaredLength > MAX_HTTP_BODY_BYTES) {
        res.writeHead(413, { "Content-Type": "application/json", Connection: "close" });
        res.end(JSON.stringify({ error: "request body exceeds the 4 MiB limit" }));
        req.resume();
        return;
      }
      const chunks = [];
      let received = 0;
      let rejected = false;
      req.on("data", (c) => {
        if (rejected) return;
        received += c.length;
        if (received > MAX_HTTP_BODY_BYTES) {
          rejected = true;
          chunks.length = 0;
          res.writeHead(413, { "Content-Type": "application/json", Connection: "close" });
          res.end(JSON.stringify({ error: "request body exceeds the 4 MiB limit" }));
          return;
        }
        chunks.push(c);
      });
      req.on("end", async () => {
        if (rejected) return;
        let parsed;
        try {
          const raw = Buffer.concat(chunks).toString("utf8");
          parsed = raw ? JSON.parse(raw) : undefined;
        } catch {
          respondWithError(res, 400, -32700, "Invalid JSON");
          return;
        }
        const sessionId = req.headers["mcp-session-id"];
        let transport = sessions.get(sessionId);
        let initializing = false;
        try {
          if (!transport) {
            if (sessionId !== undefined) {
              respondWithError(res, 404, -32001, "Session not found");
              return;
            }
            if (req.method !== "POST" || !isInitializeRequest(parsed)) {
              respondWithError(res, 400, -32000, "MCP initialization required");
              return;
            }
            initializing = true;
            transport = new StreamableHTTPServerTransport({
              sessionIdGenerator: randomUUID,
              onsessioninitialized: id => sessions.set(id, transport),
            });
            transport.onclose = () => sessions.delete(transport.sessionId);
            await createMcpServer().connect(transport);
          }
          await transport.handleRequest(req, res, parsed);
          if (initializing && !transport.sessionId) await transport.close();
        } catch (e) {
          if (initializing) await transport?.close();
          if (!res.headersSent) {
            res.writeHead(500, { "Content-Type": "application/json" });
            res.end(JSON.stringify({ error: String(e) }));
          }
        }
      });
    })
    .listen(httpPort, "127.0.0.1", () => {
      console.error(`[shardx-mcp] HTTP transport on http://127.0.0.1:${httpPort}/mcp`);
    });
} else {
  await createMcpServer().connect(new StdioServerTransport());
}
