import {
  useEffect,
  useId,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type CSSProperties,
  type ComponentPropsWithoutRef,
  type KeyboardEvent as ReactKeyboardEvent,
  type MouseEvent as ReactMouseEvent,
  type PointerEvent as ReactPointerEvent,
  type ReactNode,
} from "react";
import { createPortal } from "react-dom";
import {
  DndContext,
  DragOverlay,
  KeyboardSensor,
  PointerSensor,
  pointerWithin,
  useDndContext,
  useDroppable,
  useSensor,
  useSensors,
  type DragEndEvent,
  type CollisionDetection,
  type KeyboardCoordinateGetter,
  type UniqueIdentifier,
} from "@dnd-kit/core";
import {
  SortableContext,
  useSortable,
  verticalListSortingStrategy,
} from "@dnd-kit/sortable";
import { CSS } from "@dnd-kit/utilities";
import { getVersion } from "@tauri-apps/api/app";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import { openUrl } from "@tauri-apps/plugin-opener";
import {
  AppWindow, Building2, CircleAlert, CircleCheck, Clock, Copy, CopyPlus, Download,
  EllipsisVertical, FileUp, FingerprintPattern, Folder, FolderOpen, Globe, GripVertical, Info,
  LoaderCircle, Maximize, Minus, Moon, Network, Pencil, Play, Plus, Puzzle, RefreshCw,
  Save, Settings as SettingsIcon, Square, Sun, Trash, Upload, X,
} from "./assets/icons/Lucide";
import flagCodes from "./assets/icons/flag-codes.json";
import { ListState, PageToolbar, SelectionBar } from "./Workspace";
import "./fonts.css";
import "./App.css";
import { planAssignment } from "./proxy-assignment";
import { useStoreChanged } from "./useStoreChanged";
import { mergeProfileEdits } from "./profileEdit";
import { AUTO_LANG, AUTO_TZ, defaultForm, fromStored, toStored, type GeoMode, type NoiseMode, type ProfileForm, type WebRtcMode } from "./profileForm";
import { tr } from "./i18n";
import { ExtensionsView, ExtensionPicker, type ExtensionSyncStatus } from "./Extensions";
import { TrashView } from "./Trash";
import { PortableLoginCard, PortableLoginForm, usePortableLogin } from "./PortableLogin";
import { updateWorkspaceFolders, useWorkspaceBackup, useWorkspaceFolders, WorkspaceBackup, WorkspaceRestoreDetails } from "./WorkspaceBackup";

const OS_PLATFORMS = ["Windows", "macOS", "Linux", "Android"] as const;
type OsPlatform = (typeof OS_PLATFORMS)[number];

// Host OS of the launcher window (never spoofed) — drives default OS tab + titlebar.
function detectHostOs(): OsPlatform {
  const ua = navigator.userAgent;
  if (/Windows/i.test(ua)) return "Windows";
  if (/Macintosh|Mac OS X/i.test(ua)) return "macOS";
  if (/Linux|X11|CrOS/i.test(ua)) return "Linux";
  return "macOS";
}
const HOST_OS = detectHostOs();

// OS clipboard via Tauri plugin (webview navigator.clipboard throws).
const clip = {
  write: (text: string) => invoke("clipboard_write", { text }),
  read: () => invoke<string>("clipboard_read"),
};
const MAX_JSON_IMPORT_BYTES = 16 * 1024 * 1024;

/// Read a JSON file selected by the user without exposing an arbitrary path to
/// the Rust backend. The file contents stay in-memory until they are imported.
const pickJsonText = () => new Promise<string | null>((resolve, reject) => {
  const input = document.createElement("input");
  input.type = "file";
  input.accept = ".json,application/json";
  input.style.display = "none";
  input.addEventListener("change", async () => {
    const file = input.files?.[0];
    if (!file) {
      input.remove();
      resolve(null);
      return;
    }
    try {
      if (file.size > MAX_JSON_IMPORT_BYTES) {
        throw new Error(tr("JSON import files must not exceed 16 MiB"));
      }
      resolve(await file.text());
    } catch (e) {
      reject(e);
    } finally {
      input.remove();
    }
  }, { once: true });
  input.addEventListener("cancel", () => {
    input.remove();
    resolve(null);
  }, { once: true });
  document.body.appendChild(input);
  input.click();
});

type ProfileBackupSummary = { profileCount: number; fileCount: number; dataBytes: number };

/// Profile backups are binary ZIP containers and may be many gigabytes, so
/// pass native file paths directly to Rust instead of reading them into the
/// webview as text/base64.
const pickProfileBackupFiles = async (): Promise<string[] | null> => {
  const selected = await openDialog({
    multiple: true,
    directory: false,
    filters: [{ name: tr("ShardX profile backup"), extensions: ["shardx-backup"] }],
  });
  if (!selected) return null;
  return Array.isArray(selected) ? selected : [selected];
};

// Single UTM tag appended to every outbound proxyshard.com link.
const UTM_QS = "utm_source=shardx&utm_medium=referral&utm_campaign=shardx-launcher";
const withUtm = (url: string) => url + (url.includes("?") ? "&" : "?") + UTM_QS;
// Docs URL behind the proxy UDP/No-UDP pill.
const UDP_DOCS_URL = withUtm("https://docs.proxyshard.com/eng/our-products/about-udp");

// ---- toasts (global queue, auto-expiry; push via toast.ok / toast.err) ----

type ToastItem = { id: number; kind: "ok" | "err" | "info" | "warn"; text: string; closing: boolean };
const MAX_VISIBLE_TOASTS = 5;
const TOAST_DURATION_MS = 3000;
const TOAST_EXIT_MS = 140;
let toastSeq = 0;
const toastSubs = new Set<(items: ToastItem[]) => void>();
let toastList: ToastItem[] = [];
let pendingToastList: ToastItem[] = [];
let toastOverflowTransition = false;
const publishToasts = () => toastSubs.forEach((cb) => cb(toastList));

const closeToast = (id: number, onRemoved?: () => void) => {
  const target = toastList.find((item) => item.id === id);
  if (!target || target.closing) return;
  toastList = toastList.map((item) => item.id === id ? { ...item, closing: true } : item);
  publishToasts();
  setTimeout(() => {
    const next = toastList.filter((item) => item.id !== id);
    if (next.length === toastList.length) return;
    toastList = next;
    publishToasts();
    onRemoved?.();
    pumpPendingToasts();
  }, TOAST_EXIT_MS);
};

const mountToast = (item: ToastItem) => {
  toastList = [...toastList, item];
  publishToasts();
  setTimeout(() => closeToast(item.id), TOAST_DURATION_MS - TOAST_EXIT_MS);
};

function pumpPendingToasts() {
  if (toastOverflowTransition) return;

  while (pendingToastList.length > 0 && toastList.length < MAX_VISIBLE_TOASTS) {
    const next = pendingToastList.shift();
    if (!next) break;
    mountToast(next);
  }

  if (pendingToastList.length === 0 || toastList.length < MAX_VISIBLE_TOASTS) return;
  // A naturally expiring toast will create the next slot; do not start a
  // competing removal animation while any item is already leaving.
  if (toastList.some((item) => item.closing)) return;

  toastOverflowTransition = true;
  closeToast(toastList[0].id, () => {
    toastOverflowTransition = false;
    pumpPendingToasts();
  });
}

const pushToast = (kind: ToastItem["kind"], text: string) => {
  pendingToastList = [...pendingToastList, {
    id: ++toastSeq,
    kind,
    text,
    closing: false,
  }];
  pumpPendingToasts();
};
const toast = {
  ok: (t: string) => pushToast("ok", t),
  err: (t: string) => pushToast("err", tr(t)),
  info: (t: string) => pushToast("info", t),
  warn: (t: string) => pushToast("warn", t),
};

function ToastGlyph({ kind }: { kind: ToastItem["kind"] }) {
  const Glyph = kind === "ok" ? CircleCheck : kind === "info" ? Info : CircleAlert;
  return <Glyph />;
}

function ToastHost() {
  const [items, setItems] = useState<ToastItem[]>(toastList);
  useEffect(() => {
    toastSubs.add(setItems);
    return () => { toastSubs.delete(setItems); };
  }, []);
  if (items.length === 0) return null;
  return (
    <div className="toast-host">
      {items.map((t) => (
        <div
          key={t.id}
          className={`toast toast-${t.kind}${t.closing ? " toast-closing" : ""}`}
          role={t.kind === "err" ? "alert" : "status"}
          aria-atomic="true"
        >
          <span className="toast-icon"><ToastGlyph kind={t.kind} /></span>
          <span className="toast-message">{t.text}</span>
        </div>
      ))}
    </div>
  );
}

// ---- confirm modal (replaces unreliable native confirm) ----

type ConfirmButton = { label: string; value: any; danger?: boolean; primary?: boolean };
type ConfirmReq = {
  title?: string;
  message: string;
  details?: ReactNode;
  buttons: ConfirmButton[];
  resolve: (v: any) => void;
};
let confirmSub: ((req: ConfirmReq | null) => void) | null = null;

function confirmModal(opts: {
  title?: string;
  message: string;
  details?: ReactNode;
  buttons?: ConfirmButton[];
  danger?: boolean;
  confirmLabel?: string;
}): Promise<any> {
  return new Promise((resolve) => {
    const buttons =
      opts.buttons ?? [
        { label: tr("Cancel"), value: false },
        { label: opts.confirmLabel ?? (opts.danger ? tr("Delete") : tr("OK")), value: true, danger: opts.danger, primary: !opts.danger },
      ];
    confirmSub?.({ title: opts.title, message: opts.message, details: opts.details, buttons, resolve });
  });
}

function DialogBackdrop({
  children,
  onClose,
  dismissOnBackdrop = true,
}: {
  children: ReactNode;
  onClose: () => void;
  dismissOnBackdrop?: boolean;
}) {
  // Judge the press origin instead of the synthesized click target. A text
  // selection that starts inside a dialog and ends on the backdrop can retarget
  // its final click to the backdrop even though the user never clicked it.
  const handlePointerDown = (event: ReactPointerEvent<HTMLDivElement>) => {
    if (
      dismissOnBackdrop &&
      event.isPrimary &&
      event.button === 0 &&
      event.target === event.currentTarget
    ) {
      onClose();
    }
  };

  return (
    <div className="dialog-bg" onPointerDown={handlePointerDown}>
      {children}
    </div>
  );
}

function ConfirmHost() {
  const [req, setReq] = useState<ConfirmReq | null>(null);
  useEffect(() => {
    confirmSub = setReq;
    return () => { if (confirmSub === setReq) confirmSub = null; };
  }, []);
  if (!req) return null;
  const done = (v: any) => { req.resolve(v); setReq(null); };
  return (
    <DialogBackdrop onClose={() => done(null)}>
      <div className={req.details ? "dialog dialog-wide" : "dialog dialog-confirm"}
        role="dialog" aria-modal="true" aria-labelledby="confirm-dialog-title"
        onKeyDown={(event) => { if (event.key === "Escape") done(null); }}>
        <header className="dialog-head">
          <h2 id="confirm-dialog-title">{req.title ?? tr("Confirm")}</h2>
          {!req.details && <button className="icon-btn" onClick={() => done(null)} aria-label={tr("Close")} title={tr("Close")}><X /></button>}
        </header>
        <div className="dialog-body">
          <p className="confirm-msg">{req.message}</p>
          {req.details}
        </div>
        <div className="confirm-actions">
          {req.buttons.map((b, i) => (
            <button
              key={i}
              className={`btn-sm ${b.primary ? "btn-primary" : "btn-ghost"} ${b.danger ? "danger" : ""}`}
              autoFocus={Boolean(req.details) && i === 0}
              onClick={() => done(b.value)}
            >
              {b.label}
            </button>
          ))}
        </div>
      </div>
    </DialogBackdrop>
  );
}

// ---- context menu ----

type ContextItem = {
  label: string;
  onClick: () => void;
  danger?: boolean;
  sep?: boolean;
  disabled?: boolean;
  title?: string;
};
function useContextMenu() {
  const [menu, setMenu] = useState<{ x: number; y: number; items: ContextItem[] } | null>(null);
  const close = () => setMenu(null);
  useEffect(() => {
    if (!menu) return;
    const dismiss = () => close();
    window.addEventListener("click", dismiss);
    window.addEventListener("scroll", dismiss, true);
    return () => {
      window.removeEventListener("click", dismiss);
      window.removeEventListener("scroll", dismiss, true);
    };
  }, [menu]);
  const open = (e: React.MouseEvent, items: ContextItem[]) => {
    e.preventDefault();
    setMenu({ x: e.clientX, y: e.clientY, items });
  };
  // Clamp menu into viewport post-layout.
  const ref = useRef<HTMLDivElement>(null);
  useLayoutEffect(() => {
    const el = ref.current;
    if (!menu || !el) return;
    const { width, height } = el.getBoundingClientRect();
    const pad = 8;
    let left = menu.x;
    let top = menu.y;
    if (left + width > window.innerWidth - pad) {
      left = Math.max(pad, window.innerWidth - width - pad);
    }
    if (top + height > window.innerHeight - pad) {
      top = Math.max(pad, window.innerHeight - height - pad);
    }
    el.style.left = `${left}px`;
    el.style.top = `${top}px`;
  }, [menu]);
  const node = menu ? (
    <div ref={ref} className="ctx-menu" style={{ left: menu.x, top: menu.y }} onClick={(e) => e.stopPropagation()}>
      {menu.items.map((it, i) =>
        it.sep ? (
          <div key={i} className="ctx-sep" />
        ) : (
          <button
            key={i}
            className={`ctx-item ${it.danger ? "ctx-danger" : ""}`}
            onClick={() => { it.onClick(); close(); }}
            disabled={it.disabled}
            title={it.title}
          >
            {it.label}
          </button>
        ),
      )}
    </div>
  ) : null;
  return { open, node };
}

// ---- backend types ----

type ProfileMeta = {
  id: string;
  name: string;
  notes: string;
  proxy_id: string | null;
  last_launched_at: string | null;
  launch_blocker?: string | null;
  created_at: string | null;
  folder: string;
  /// Cumulative engine uptime in ms across completed runs.
  total_runtime_ms: number;
};
type ProxyEntry = {
  id: string;
  name: string;
  kind: "socks5" | "http" | "https";
  host: string;
  port: number;
  username?: string;
  password?: string;
  credentials_configured?: boolean;
  credentials_unavailable?: boolean;
  country: string;
  notes: string;
};
type CatalogProxy = ProxyEntry & { latest_test: ProxyTestSnapshot | null };
type ProxyCredentialsUpdate =
  | { mode: "keep" }
  | { mode: "replace"; username: string; password: string }
  | { mode: "clear" };
type ProxySaveRequest = {
  id: string;
  name: string;
  kind: ProxyEntry["kind"];
  host: string;
  port: number;
  country: string;
  notes: string;
  credentials: ProxyCredentialsUpdate;
};
type Settings = {
  theme: string;
  geo_checker?: string | null;
  screen_resolution_mode?: string | null;
  minimize_to_tray?: boolean;
  api_enabled?: boolean;
  api_port?: number;
  download_proxy?: string;
};
type ApiInfo = {
  enabled: boolean;
  port: number;
  base_url: string;
  token: string;
  listener: { state: string; port: number | null; error: string | null };
};
type Section = "browsers" | "proxies" | "fingerprints" | "extensions" | "trash" | "settings";

/// Library fingerprint backing the editor GPU select; payload supplies the coherent base.
type FingerprintEntry = {
  id: string;
  label: string;
  platform: string;
  chrome: string;
  gpu: string;
  builtin: boolean;
  issues: string[];
  payload: any;
};

// ---- profile form ----

function displayNameError(name: string, original?: string, optional = false): string | null {
  if (name === original) return null;
  if (/[^A-Za-z0-9 ._()-]/.test(name)) {
    return tr("Use only English letters, digits, spaces, and . - _ ( )");
  }
  if (!optional && !name.trim()) return tr("Name is required");
  return null;
}

type HardwareConfig = {
  hardware_concurrency: number;
  device_memory: number;
};

type PresetEnrichPicks = HardwareConfig & {
  platform_version?: string;
  hardware_configs: HardwareConfig[];
};

const MEDIA_COUNT_OPTIONS = [0, 1, 2, 3];

const TIMEZONES = [
  AUTO_TZ,
  "America/Chicago", "America/Denver", "America/Los_Angeles", "America/New_York",
  "America/Sao_Paulo", "America/Toronto",
  "Asia/Bangkok", "Asia/Dubai", "Asia/Hong_Kong", "Asia/Jakarta", "Asia/Kolkata",
  "Asia/Seoul", "Asia/Shanghai", "Asia/Singapore", "Asia/Tokyo",
  "Australia/Sydney",
  "Europe/Amsterdam", "Europe/Athens", "Europe/Berlin", "Europe/Bucharest",
  "Europe/Helsinki", "Europe/Istanbul", "Europe/Kyiv", "Europe/Lisbon",
  "Europe/London", "Europe/Madrid", "Europe/Moscow", "Europe/Paris",
  "Europe/Prague", "Europe/Rome", "Europe/Stockholm", "Europe/Warsaw",
  "Europe/Vienna", "Europe/Zurich",
  "Pacific/Auckland", "UTC",
];

const LOCALES: { code: string; label: string }[] = [
  { code: AUTO_LANG, label: "Auto (from proxy geo)" },
  { code: "en-US", label: "English (US)" },
  { code: "en-GB", label: "English (UK)" },
  { code: "en-CA", label: "English (Canada)" },
  { code: "en-AU", label: "English (Australia)" },
  { code: "de-DE", label: "Deutsch (Deutschland)" },
  { code: "es-ES", label: "Español (España)" },
  { code: "es-MX", label: "Español (México)" },
  { code: "fr-FR", label: "Français (France)" },
  { code: "it-IT", label: "Italiano" },
  { code: "nl-NL", label: "Nederlands" },
  { code: "pl-PL", label: "Polski" },
  { code: "pt-BR", label: "Português (Brasil)" },
  { code: "pt-PT", label: "Português (Portugal)" },
  { code: "ro-RO", label: "Română" },
  { code: "ru-RU", label: "Русский" },
  { code: "uk-UA", label: "Українська" },
  { code: "tr-TR", label: "Türkçe" },
  { code: "el-GR", label: "Ελληνικά" },
  { code: "cs-CZ", label: "Čeština" },
  { code: "sv-SE", label: "Svenska" },
  { code: "fi-FI", label: "Suomi" },
  { code: "no-NO", label: "Norsk" },
  { code: "da-DK", label: "Dansk" },
  { code: "hu-HU", label: "Magyar" },
  { code: "zh-CN", label: "中文 (简体)" },
  { code: "zh-TW", label: "中文 (繁體)" },
  { code: "ja-JP", label: "日本語" },
  { code: "ko-KR", label: "한국어" },
  { code: "ar-SA", label: "العربية" },
  { code: "he-IL", label: "עברית" },
  { code: "id-ID", label: "Bahasa Indonesia" },
  { code: "vi-VN", label: "Tiếng Việt" },
  { code: "th-TH", label: "ไทย" },
  { code: "hi-IN", label: "हिन्दी" },
];

// ---- app shell ----

type Theme = "dark" | "light";

const TITLEBAR_HOVER_RESET_CLASS = "titlebar-hover-reset";

/**
 * Hiding a Tauri window preserves the WebView DOM. If the close button was
 * hovered when the window was hidden, Chromium can keep that stale :hover
 * state until it receives another pointer event. Blur the button immediately
 * and suppress that stale paint until the pointer really moves over the
 * restored window.
 */
function prepareTitlebarWindowHide(button: HTMLButtonElement) {
  button.blur();

  const root = document.documentElement;
  root.classList.add(TITLEBAR_HOVER_RESET_CLASS);
  const controller = new AbortController();
  const clearStaleHover = () => {
    root.classList.remove(TITLEBAR_HOVER_RESET_CLASS);
    controller.abort();
  };
  const options = { capture: true, once: true, signal: controller.signal };
  window.addEventListener("pointermove", clearStaleHover, options);
  window.addEventListener("pointerdown", clearStaleHover, options);
}

export default function App() {
  const storageViewProps = {
    confirm: async (title: string, message: string, confirmLabel?: string) => (await confirmModal({ title, message, confirmLabel, danger: true })) === true,
    onSuccess: toast.ok,
    onError: toast.err,
  };
  const [section, setSection] = useState<Section>("browsers");
  const portableLogin = usePortableLogin((pending) => {
    if (pending) {
      setSection("settings");
      toast.warn(tr("Browser data unlocked. {0} browsers need attention.", pending));
    } else {
      toast.ok(tr("Browser data unlocked"));
    }
  });
  const workspaceBackup = useWorkspaceBackup(async (preview, previous) => {
    setSection("settings");
    return (await confirmModal({
      title: tr("Restore complete backup"),
      message: previous
        ? tr("The restore preview has changed. Review the changes and confirm again.")
        : tr("Restore {0} profiles, {1} proxies and {2} folders?", preview.profiles, preview.proxies, preview.folders.length),
      details: <WorkspaceRestoreDetails preview={preview} previous={previous} />,
      confirmLabel: tr("Restore complete backup"),
    })) === true;
  });
  useEffect(() => { document.querySelector(".main")?.scrollTo({ top: 0, left: 0 }); }, [section]);
  const [theme, setTheme] = useState<Theme>(
    () => (localStorage.getItem("shardx-theme") as Theme) || "dark",
  );
  useEffect(() => {
    let disposed = false;
    let unlisten: undefined | (() => void);
    listen<{ running_count: number; busy: boolean }>("launcher:exit-blocked", ({ payload }) => {
      const count = Math.max(1, payload.running_count);
      const plural = count === 1 ? "browser is" : "browsers are";
      void confirmModal({
        title: payload.busy ? tr("Operation in progress") : tr("Close running browsers first"),
        message: payload.busy ? tr("Wait for storage or runtime operations to finish, and resolve incomplete browser recovery before exiting.") : tr("ShardX cannot exit while {0} launched {1} still running. Close {2} first, then try again.", count, plural, count === 1 ? "it" : "them"),
        buttons: [{ label: tr("OK"), value: true, primary: true }],
      });
    }).then((fn) => {
      if (disposed) fn();
      else unlisten = fn;
    });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, []);
  useEffect(() => {
    let disposed = false;
    let unlisten: undefined | (() => void);
    listen<ExtensionSyncStatus>("extensions:sync", ({ payload }) => {
      if (disposed || payload.throttled) return;
      if (payload.failures.length) {
        toast.err(tr("Extension sync failed: {0}", payload.failures.join("; ")));
      } else {
        const changed = [...payload.installed, ...payload.updated];
        if (changed.length) toast.ok(tr("Extensions updated: {0}", changed.join("; ")));
      }
    }).then((fn) => {
      if (disposed) fn();
      else unlisten = fn;
    });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, []);
  useEffect(() => {
    document.documentElement.setAttribute("data-theme", theme);
    localStorage.setItem("shardx-theme", theme);
  }, [theme]);
  return (
    <>
      {/* Custom title bar; drag-region outside .app stays clickable above modals. */}
      <div
        className={`titlebar ${HOST_OS === "macOS" ? "titlebar-mac" : "titlebar-custom"}`}
        data-tauri-drag-region
      >
        <span className="titlebar-title">ShardX Launcher</span>
        {/* Custom min/max/close on Win/Linux (macOS uses native traffic lights). */}
        {HOST_OS !== "macOS" && (
          <div className="titlebar-controls">
            <button
              className="tb-btn"
              aria-label={tr("Minimize")}
              onClick={() => getCurrentWindow().minimize()}
            >
              <Minus size={14} />
            </button>
            <button
              className="tb-btn"
              aria-label={tr("Maximize")}
              onClick={() => getCurrentWindow().toggleMaximize()}
            >
              <Maximize size={13} />
            </button>
            <button
              className="tb-btn tb-close"
              aria-label={tr("Close")}
              onClick={(event) => {
                prepareTitlebarWindowHide(event.currentTarget);
                void getCurrentWindow().close();
              }}
            >
              <X size={14} />
            </button>
          </div>
        )}
      </div>
      <FirstRunGate>
        <div className="app">
          <Sidebar
            section={section}
            onSelect={setSection}
            navigationLocked={workspaceBackup.status === "restore"}
            theme={theme}
            onToggleTheme={() => setTheme((t) => (t === "dark" ? "light" : "dark"))}
          />
          <main className="main" key={section}>
            <div className={`workspace-page${section === "browsers" || section === "proxies" ? " workspace-page-wide" : ""}`}>
              {section === "browsers" && <BrowsersView handlePortableLaunchError={portableLogin.handleLaunchError} />}
              {section === "proxies" && <ProxiesView />}
              {section === "fingerprints" && <FingerprintsView />}
              {section === "extensions" && <ExtensionsView {...storageViewProps} />}
              {section === "trash" && <TrashView {...storageViewProps} />}
              {section === "settings" && <SettingsView workspaceBackup={workspaceBackup} portableLogin={portableLogin} />}
            </div>
          </main>
          <ToastHost />
          <ConfirmHost />
          {portableLogin.mode && (
            <DialogBackdrop dismissOnBackdrop={false} onClose={() => portableLogin.setMode(undefined)}>
              <PortableLoginForm key={portableLogin.mode} mode={portableLogin.mode} directory={portableLogin.status?.directory}
                onClose={() => portableLogin.setMode(undefined)} onSubmit={portableLogin.submit} />
            </DialogBackdrop>
          )}
        </div>
      </FirstRunGate>
    </>
  );
}

function Sidebar({
  section, onSelect, navigationLocked, theme, onToggleTheme,
}: {
  section: Section;
  onSelect: (s: Section) => void;
  navigationLocked: boolean;
  theme: "dark" | "light";
  onToggleTheme: () => void;
}) {
  const sections: { label: string; items: { id: Section; label: string; svg: ReactNode }[] }[] = [
    {
      label: tr("Workspace"),
      items: [
        { id: "browsers", label: tr("Browsers"), svg: <AppWindow size={18} /> },
        { id: "proxies", label: tr("Proxies"), svg: <Network size={18} /> },
        { id: "trash", label: tr("Recycle bin"), svg: <Trash size={18} /> },
      ],
    },
    {
      label: tr("Library"),
      items: [
        { id: "fingerprints", label: tr("Template Library"), svg: <FingerprintPattern size={18} /> },
        { id: "extensions", label: tr("Extension Library"), svg: <Puzzle size={18} /> },
      ],
    },
    {
      label: tr("System"),
      items: [{ id: "settings", label: tr("Settings"), svg: <SettingsIcon size={18} /> }],
    },
  ];

  // Automation/MCP quick widget (fills the sidebar's lower space).
  const [autoUrl, setAutoUrl] = useState("");
  const [mcpBusy, setMcpBusy] = useState(false);
  const refreshListener = async () => {
    try { const info = await invoke<ApiInfo>("api_info"); setAutoUrl(info.listener.state === "listening" ? `http://127.0.0.1:${info.listener.port}` : ""); }
    catch (e) { toast.err(String(e)); }
  };
  useEffect(() => { void refreshListener(); }, []);
  useStoreChanged(refreshListener, ["api"]);
  const installMcp = async () => {
    setMcpBusy(true);
    try {
      const p = await invoke<string>("mcp_install");
      toast.ok(tr("MCP installed to {0}", p));
    } catch (e) { toast.err(tr("MCP installation failed: ") + String(e)); }
    finally { setMcpBusy(false); }
  };

  return (
    <aside className="sidebar">
      <div className="sidebar-brand">
        <svg className="sidebar-brand-shards" height="53" viewBox="0 0 62 53" fill="currentColor" aria-hidden="true" focusable="false">
          <path d="M0 -2.25 2.25 0 0 2.25 -2.25 0Z" transform="translate(17 16) rotate(-19)" fillOpacity=".23" />
          <path d="M0 -3.5 3.5 0 0 3.5 -3.5 0Z" transform="translate(36 33) rotate(12)" fillOpacity=".47" />
          <path d="M0 -1.75 1.75 0 0 1.75 -1.75 0Z" transform="translate(52 11) rotate(24)" fillOpacity=".25" />
        </svg>
        <span className="sidebar-wordmark" role="img" aria-label="ShardX">
          Shard
          <svg width=".75em" height=".85em" viewBox="0 0 16 18" aria-hidden="true" focusable="false">
            <path fill="currentColor" d="M.3 1h4.2l3.5 5.1L11.5 1h4.2l-5.6 8 5.6 8h-4.2L8 11.9 4.5 17H.3l5.6-8z" />
          </svg>
        </span>
        <svg className="sidebar-brand-shards" height="53" viewBox="0 0 62 53" fill="currentColor" aria-hidden="true" focusable="false">
          <path d="M0 -2 2 0 0 2 -2 0Z" transform="translate(9 35) rotate(-16)" fillOpacity=".27" />
          <path d="M0 -3.25 3.25 0 0 3.25 -3.25 0Z" transform="translate(28 16) rotate(16)" fillOpacity=".42" />
          <path d="M0 -1.75 1.75 0 0 1.75 -1.75 0Z" transform="translate(46 31) rotate(8)" fillOpacity=".25" />
        </svg>
      </div>
      <nav>
        {sections.map((sec) => (
          <div key={sec.label} className="nav-group">
            <div className="nav-group-label">{sec.label}</div>
            {sec.items.map((it) => (
              <button
                key={it.id}
                className={`nav-item ${section === it.id ? "active" : ""}`}
                aria-current={section === it.id ? "page" : undefined}
                disabled={navigationLocked && section !== it.id}
                onClick={() => onSelect(it.id)}
              >
                <span className="nav-icon">{it.svg}</span>
                <span>{it.label}</span>
                {section === it.id && <span className="nav-active-dot" />}
              </button>
            ))}
          </div>
        ))}
      </nav>
      <div className="sidebar-foot">
        <div className="side-auto">
          <div className="side-auto-head">{tr("Automation API")}</div>
          {autoUrl ? (
            <button
              className="side-auto-url"
              title={tr("Copy API base URL")}
              onClick={() => { clip.write(autoUrl); toast.ok(tr("Copied API URL")); }}
            >
              <span className="mono">{autoUrl.replace(/^https?:\/\//, "")}</span>
              <Icon.Clone size={16} />
            </button>
          ) : (
            <div className="side-auto-off">{tr("API is not listening")}</div>
          )}
          <button className="side-auto-btn" onClick={installMcp} disabled={mcpBusy}>
            <Icon.Download size={16} /> {mcpBusy ? tr("Installing…") : tr("Install MCP server")}
          </button>
          <button
            className="side-auto-btn"
            onClick={() => {
              openUrl(withUtm("https://docs.proxyshard.com/eng/shardx-launcher-api/binding-and-lifecycle?fallback=true")).catch(() => {});
            }}
            title={tr("Open the full Automation API reference on docs.proxyshard.com")}
          >
            <Icon.Info size={16} />  {tr("Documentation")} </button>
        </div>
        <button
          className="theme-toggle"
          onClick={onToggleTheme}
          title={theme === "dark" ? tr("Switch to light theme") : tr("Switch to dark theme")}
        >
          <span className={`theme-seg ${theme === "light" ? "active" : ""}`}>
            <Sun size={16} />  {tr("Light")} </span>
          <span className={`theme-seg ${theme === "dark" ? "active" : ""}`}>
            <Moon size={16} />  {tr("Dark")} </span>
        </button>
        <VersionPill />
      </div>
    </aside>
  );
}

/// Read-only value with inline copy glyph.
function CopyField({ value, secret }: { value: string; secret?: boolean }) {
  return (
    <div className="copy-field">
      <input readOnly type={secret ? "password" : "text"} value={value} />
      <button
        type="button"
        className="copy-icon"
        title={tr("Copy")}
        onClick={async () => { try { await clip.write(value); toast.ok(tr("Copied")); } catch (e) { toast.err(String(e)); } }}
      >
        <Copy size={16} />
      </button>
    </div>
  );
}
const Icon = {
  Edit: Pencil, Clone: CopyPlus, More: EllipsisVertical, Trash, Refresh: RefreshCw,
  Grip: GripVertical, Loader: LoaderCircle, Info, Folder, Upload, Download,
  Globe, Clock, Building: Building2, Stop: Square, Play,
};

type SortKind = "profile" | "proxy";
type SortPlacement = "before" | "after";

const listPointerCollision: CollisionDetection = (args) => {
  const pointer = args.pointerCoordinates;
  if (!pointer) return [];
  const items: string[] = args.active.data.current?.sortable?.items ?? [];

  // Untransformed row rects keep the insertion thresholds steady as rows move.
  // Hit-test the container as well: wide rows can extend behind the sidebar.
  const underPointer = document.elementFromPoint(pointer.x, pointer.y);
  const targetType = underPointer?.closest(".folder-tabs") ? "profile-folder"
    : underPointer?.closest(".rows") ? "sortable-row" : null;
  if (!targetType) return [];
  const [hit] = pointerWithin({
    ...args,
    droppableContainers: args.droppableContainers.filter(({ data }) => data.current?.type === targetType),
  });
  if (!hit) return [];
  if (targetType === "profile-folder" || hit.id === args.active.id) return [hit];

  const activeIndex = items.indexOf(String(args.active.id));
  const hitIndex = items.indexOf(String(hit.id));
  const rect = args.droppableRects.get(hit.id);
  if (!rect || activeIndex < 0 || hitIndex < 0) return [];
  const midpoint = rect.top + rect.height / 2;
  const index = hitIndex > activeIndex && pointer.y < midpoint ? hitIndex - 1
    : hitIndex < activeIndex && pointer.y > midpoint ? hitIndex + 1 : hitIndex;
  return [{ id: items[index] }];
};

function useListSort() {
  const keyboardTarget = useRef<UniqueIdentifier | null>(null);
  const coordinateGetter: KeyboardCoordinateGetter = (event, { context, currentCoordinates }) => {
    if (event.code !== "ArrowUp" && event.code !== "ArrowDown") return;
    event.preventDefault();
    const { active, droppableRects, collisionRect } = context;
    const items: string[] = active?.data.current?.sortable?.items ?? [];
    const currentIndex = items.indexOf(String(keyboardTarget.current ?? active?.id));
    if (currentIndex < 0 || !collisionRect) return;
    const nextId = items[currentIndex + (event.code === "ArrowDown" ? 1 : -1)];
    const next = nextId === undefined ? undefined : droppableRects.get(nextId);
    if (!next) return;
    keyboardTarget.current = nextId;
    // Coordinates scroll the target into view; the target ID resolves the drop.
    return { x: currentCoordinates.x, y: next.top + (next.height - collisionRect.height) / 2 };
  };
  const sensors = useSensors(
    useSensor(PointerSensor, { activationConstraint: { distance: 6 } }),
    useSensor(KeyboardSensor, { coordinateGetter, scrollBehavior: "auto" }),
  );
  const collisionDetection: CollisionDetection = (args) => {
    if (args.pointerCoordinates) return listPointerCollision(args);
    const target = keyboardTarget.current ?? args.active.id;
    return args.droppableRects.has(target) ? [{ id: target }] : [];
  };
  return { sensors, collisionDetection, onDragStart: () => { keyboardTarget.current = null; } };
}

function moveByAnchor<T extends { id: string }>(
  items: T[],
  id: string,
  anchorId: string,
  placement: SortPlacement,
): T[] {
  if (id === anchorId) return items;
  const sourceIndex = items.findIndex((item) => item.id === id);
  const anchorIndex = items.findIndex((item) => item.id === anchorId);
  if (sourceIndex < 0 || anchorIndex < 0) return items;
  const next = [...items];
  const [moving] = next.splice(sourceIndex, 1);
  const shiftedAnchorIndex = next.findIndex((item) => item.id === anchorId);
  next.splice(shiftedAnchorIndex + (placement === "after" ? 1 : 0), 0, moving);
  return next;
}

function listDrop<T extends { id: string }>(event: DragEndEvent, items: T[], kind: SortKind) {
  const { active, over } = event;
  if (over?.data.current?.type !== "sortable-row" || over.data.current.kind !== kind) return null;
  const id = String(active.id);
  const anchorId = String(over.id);
  const from = items.findIndex((item) => item.id === id);
  const to = items.findIndex((item) => item.id === anchorId);
  if (from < 0 || to < 0 || from === to) return null;
  // Same destination index as verticalListSortingStrategy uses for the placeholder.
  const placement: SortPlacement = from < to ? "after" : "before";
  return { id, anchorId, placement };
}

function ListSortOverlay() {
  const { active, over } = useDndContext();
  const row = active?.data.current;
  // Keep the overlay mounted for measurement; the actual row shows the insertion point.
  return (
    <DragOverlay
      dropAnimation={null}
      style={{ pointerEvents: "none" }}
      modifiers={[
        ({ transform, activeNodeRect, over }) => ({
          ...transform,
          x: 0,
          // Keep the highlighted folder above the full-width preview.
          y: over?.data.current?.type === "profile-folder" && activeNodeRect
            ? Math.max(transform.y, over.rect.bottom - activeNodeRect.top + 4)
            : transform.y,
        }),
      ]}
    >
      {row?.type === "sortable-row" && over?.data.current?.type !== "sortable-row" && (
        <div className={`sort-overlay ${row.kind === "profile" ? "browser-rows" : "proxy-rows"}`} inert>
          <div className={row.rowClassName}>
            <div className="sort-handle-cell"><span className="sort-handle"><Icon.Grip size={16} /></span></div>
            {row.children}
          </div>
        </div>
      )}
    </DragOverlay>
  );
}

function SortableRow({
  id,
  kind,
  disabledReason,
  className,
  rowClassName,
  onContextMenu,
  children,
  footer,
}: {
  id: string;
  kind: SortKind;
  disabledReason?: string;
  className: string;
  rowClassName: string;
  onContextMenu?: (event: ReactMouseEvent<HTMLDivElement>) => void;
  children: ReactNode;
  footer?: ReactNode;
}) {
  const disabled = !!disabledReason;
  const {
    attributes,
    listeners,
    setActivatorNodeRef,
    setNodeRef,
    transform,
    transition,
    isDragging,
    overIndex,
  } = useSortable({
    id,
    disabled,
    data: { type: "sortable-row", kind, rowClassName, children },
  });
  const placeholder = isDragging && overIndex >= 0;
  const style: CSSProperties = {
    transform: CSS.Transform.toString(transform),
    transition,
  };
  return (
    <div
      ref={setNodeRef}
      style={style}
      className={`${className}${placeholder ? " row-sort-placeholder" : isDragging ? " row-sort-source" : ""}`}
      onContextMenu={onContextMenu}
    >
      <div className={rowClassName}>
        <div className="sort-handle-cell">
          <button
            ref={setActivatorNodeRef}
            type="button"
            className="sort-handle"
            disabled={disabled}
            title={disabledReason || tr("Drag to reorder · Space + arrow keys also work")}
            aria-label={disabledReason || tr("Reorder {0}", kind)}
            {...attributes}
            {...listeners}
          >
            <Icon.Grip size={16} />
          </button>
        </div>
        {children}
      </div>
      {footer}
    </div>
  );
}

function FolderDropTab({
  dropId,
  folder,
  className,
  title,
  onClick,
  onContextMenu,
  children,
}: {
  dropId: string;
  folder: string;
  className: string;
  title?: string;
  onClick: () => void;
  onContextMenu?: (event: ReactMouseEvent<HTMLButtonElement>) => void;
  children: ReactNode;
}) {
  const { setNodeRef, isOver } = useDroppable({
    id: dropId,
    data: { type: "profile-folder", folder },
  });
  return (
    <button
      ref={setNodeRef}
      className={`${className} ${isOver ? "folder-tab-drop" : ""}`}
      title={title}
      onClick={onClick}
      onContextMenu={onContextMenu}
    >
      {children}
    </button>
  );
}

// ---- Browsers view ----

type LauncherProcessState = { running: string[]; starting: string[]; stopping: string[] };

function BrowsersView({ handlePortableLaunchError }: { handlePortableLaunchError: (error: unknown) => boolean }) {
  const [profiles, setProfiles] = useState<ProfileMeta[]>([]);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [loading, setLoading] = useState(true);
  const [proxies, setProxies] = useState<CatalogProxy[]>([]);
  const [search, setSearch] = useState("");
  const [folder, setFolder] = useState("all");
  const [expanded, setExpanded] = useState<string | null>(null);
  const [draft, setDraft] = useState<ProfileForm | null>(null);
  // Values captured when the inline editor opened. If the notes/proxy dialog
  // saves while the editor is open, an untouched field keeps the dialog's
  // change instead of the editor's stale snapshot overwriting it.
  const [draftBaseline, setDraftBaseline] = useState<ProfileForm | null>(null);
  const draftStoredBaseline = useRef<any>(null);
  const saveInFlight = useRef(false);
  const [saveBusy, setSaveBusy] = useState(false);
  const backupInFlight = useRef(false);
  const [backupBusy, setBackupBusy] = useState(false);
  const [operations, setOperations] = useState<{ profiles: string[]; runtime: boolean; jobs: number }>({ profiles: [], runtime: false, jobs: 0 });
  const [recovery, setRecovery] = useState<{ incomplete: boolean; error: string | null; attempts: number } | null>(null);
  const [recovering, setRecovering] = useState(false);
  const refreshRecovery = async () => { try { setRecovery(await invoke("process_recovery_status")); } catch (e) { toast.err(String(e)); } };
  useEffect(() => { void refreshRecovery(); }, []);
  useStoreChanged(refreshRecovery, ["recovery"]);
  const retryRecovery = async () => {
    setRecovering(true);
    try { await invoke("process_recovery_retry"); await reload(); }
    catch (e) { toast.err(String(e)); }
    finally { await refreshRecovery(); setRecovering(false); }
  };
  const [processState, setProcessState] = useState<LauncherProcessState | null>(null);
  const running = useMemo(() => new Set(processState?.running), [processState]);
  const backendStarting = useMemo(() => new Set(processState?.starting), [processState]);
  const backendStopping = useMemo(() => new Set(processState?.stopping), [processState]);
  const processPollRevision = useRef(0);
  const processPollApplied = useRef(0);
  const [startBusy, setStartBusy] = useState<Set<string>>(new Set());
  const [stopBusy, setStopBusy] = useState<Set<string>>(new Set());
  const stopRequests = useRef(new Set<string>());
  const [bulkStopping, setBulkStopping] = useState(false);
  const isStartingProfile = (id: string) => !running.has(id) && (startBusy.has(id) || backendStarting.has(id));
  const isStoppingProfile = (id: string) => stopBusy.has(id) || backendStopping.has(id);
  const activeIds = useMemo(() => new Set([...running, ...backendStarting, ...startBusy, ...stopBusy]), [running, backendStarting, startBusy, stopBusy]);
  const queuedLaunches = useRef(new Set<string>());
  const [assigning, setAssigning] = useState(false);
  const [selected, setSelected] = useState<Set<string>>(new Set());
  const [renaming, setRenaming] = useState<{ id: string; draft: string } | null>(null);
  const [fingerprints, setFingerprints] = useState<FingerprintEntry[]>([]);
  const [quickEdit, setQuickEdit] = useState<{ kind: "proxy" | "notes"; profile: ProfileMeta } | null>(null);
  // A profile may be launched while one of its editors is already open.
  // Close stale editors as soon as launch starts; the backend guard remains
  // authoritative for launches initiated outside this view.
  useEffect(() => {
    if (expanded && expanded !== "__new__" && activeIds.has(expanded)) {
      setExpanded(null);
      setDraft(null);
    }
    if (quickEdit && activeIds.has(quickEdit.profile.id)) setQuickEdit(null);
    if (renaming && activeIds.has(renaming.id)) setRenaming(null);
  }, [activeIds, expanded, quickEdit, renaming]);
  // Empty folders persist in localStorage until a profile lands in them.
  const folderRegistry = useWorkspaceFolders();
  const [folderModal, setFolderModal] = useState<{ profileId: string | null } | null>(null);
  const sort = useListSort();
  const rememberFolder = (f: string) => updateWorkspaceFolders((r) => r.includes(f) ? r : [...r, f]);
  const forgetFolder = (f: string) => updateWorkspaceFolders((r) => r.filter((x) => x !== f));
  const ctx = useContextMenu();

  const listRequest = useRef(0);
  const reload = async () => {
    const request = ++listRequest.current;
    const [browserResult, proxyResult] = await Promise.allSettled([
      invoke<ProfileMeta[]>("profile_list"),
      invoke<CatalogProxy[]>("proxy_list"),
    ]);
    if (request !== listRequest.current) return;
    if (browserResult.status === "fulfilled") setProfiles(browserResult.value);
    if (proxyResult.status === "fulfilled") setProxies(proxyResult.value);
    const failure = [browserResult, proxyResult].find((result) => result.status === "rejected");
    setLoadError(failure ? String(failure.reason) : null);
    setLoading(false);
  };
  useEffect(() => { reload(); }, []);
  // Pick up profiles/proxies created via the automation API or MCP live.
  useStoreChanged(reload, ["profiles", "proxies", "trash", "portable-login"]);
  useEffect(() => {
    invoke<FingerprintEntry[]>("fingerprint_list").then(setFingerprints).catch((e) => toast.err(tr("Unable to load template library: {0}", tr(String(e)))));
  }, []);

  // Scroll the expanded editor into view after expand animation.
  useEffect(() => {
    if (!expanded || expanded === "__new__") return;
    const t = setTimeout(() => {
      const el = document.querySelector<HTMLElement>(".row-wrap.row-expanded .inline-editor");
      el?.scrollIntoView({ behavior: "smooth", block: "center" });
    }, 60);
    return () => clearTimeout(t);
  }, [expanded]);

  const previousRunning = useRef<string[]>([]);
  const refreshProcessState = async () => {
    const revision = ++processPollRevision.current;
    const [processResult, operationResult] = await Promise.allSettled([
      invoke<LauncherProcessState>("launcher_process_state"),
      invoke<typeof operations>("operation_status"),
    ]);
    if (revision <= processPollApplied.current) return;
    processPollApplied.current = revision;
    if (operationResult.status === "fulfilled") setOperations(operationResult.value);
    if (processResult.status === "rejected" || operationResult.status === "rejected") {
      setProcessState(null);
      return;
    }
    const next = processResult.value;
    const exited = previousRunning.current.some((id) => !next.running.includes(id));
    previousRunning.current = next.running;
    setProcessState(next);
    if (exited) void reload();
  };
  useEffect(() => {
    void refreshProcessState();
    const handle = setInterval(refreshProcessState, 2000);
    return () => { processPollApplied.current = processPollRevision.current; clearInterval(handle); };
  }, []);

  const proxyMap = useMemo(() => Object.fromEntries(proxies.map((p) => [p.id, p])), [proxies]);

  // Folder tabs derived from profile assignments; "all" always first.
  const folders = useMemo(() => {
    const set = new Set<string>(folderRegistry);
    for (const p of profiles) if (p.folder) set.add(p.folder);
    return [...set].sort((a, b) => a.localeCompare(b));
  }, [profiles, folderRegistry]);

  const visible = useMemo(
    () =>
      profiles.filter(
        (p) =>
          (folder === "all" || p.folder === folder) &&
          p.name.toLowerCase().includes(search.toLowerCase()),
      ),
    [profiles, search, folder],
  );

  // Native non-passive wheel handler turns vertical scroll into horizontal tab scroll.
  const folderTabsRef = useRef<HTMLDivElement>(null);
  useEffect(() => {
    const el = folderTabsRef.current;
    if (!el) return;
    const onWheel = (e: WheelEvent) => {
      if (el.scrollWidth <= el.clientWidth || e.deltaY === 0) return;
      e.preventDefault();
      el.scrollLeft += e.deltaY;
    };
    el.addEventListener("wheel", onWheel, { passive: false });
    return () => el.removeEventListener("wheel", onWheel);
  }, []);

  // Fall back to "all" when the active folder tab becomes empty.
  useEffect(() => {
    if (folder !== "all" && !folders.includes(folder)) setFolder("all");
  }, [folders, folder]);

  const runningCount = running.size;
  const selectedCanStop = [...selected].some((id) => running.has(id) && !isStoppingProfile(id));
  const selectedHasRunning = [...selected].some((id) => running.has(id));
  const selectedHasStarting = [...selected].some(isStartingProfile);
  const selectedHasActive = !processState || operations.runtime || !!recovery?.incomplete || [...selected].some(id => activeIds.has(id) || operations.profiles.includes(id));
  const moveToTrashTitle = operations.runtime
    ? tr("Runtime update in progress. Profile changes will be available when it finishes.")
    : recovery?.incomplete
      ? tr("Browser process recovery needs attention")
      : !processState
        ? tr("Browser status unavailable")
        : selectedHasRunning || selectedHasStarting
          ? tr("Close running or starting browsers before moving the selected profiles to the recycle bin")
          : selectedHasActive
            ? tr("Wait for the selected environments' operations to finish")
            : tr("Move selected profiles to the recycle bin");

  const cancelStart = async (id: string) => {
    if (queuedLaunches.current.delete(id)) {
      setStartBusy((current) => new Set([...current].filter((value) => value !== id)));
      toast.info(tr("Launch cancelled"));
      return;
    }
    try {
      const accepted = await invoke<boolean>("launch_cancel", { profileId: id });
      if (!accepted) toast.info(tr("The browser is already starting its process; use Stop once it is running"));
      // Keep the profile locked until the launch future has actually unwound.
    } catch (e) { toast.err(String(e)); }
  };

  const stopProfile = async (id: string) => {
    if (stopRequests.current.has(id)) return false;
    stopRequests.current.add(id);
    setStopBusy((ids) => new Set([...ids, id]));
    try { await invoke<boolean>("process_kill", { profileId: id }); return true; }
    finally {
      await refreshProcessState();
      stopRequests.current.delete(id);
      setStopBusy((ids) => new Set([...ids].filter((value) => value !== id)));
    }
  };

  const startStop = async (p: ProfileMeta) => {
    if (isStoppingProfile(p.id)) return;
    if (running.has(p.id)) {
      try {
        await stopProfile(p.id);
      } catch (e) {
        toast.err(String(e));
      }
      return;
    }
    if (isStartingProfile(p.id)) {
      await cancelStart(p.id);
      return;
    }
    if (!processState) return;
    setStartBusy((s) => new Set([...s, p.id]));
    try {
      const res = await invoke<{ pid: number; warnings: string[] }>("launch", { profileId: p.id });
      for (const warning of res.warnings ?? []) toast.warn(warning);
    } catch (e) {
      if (String(e) === "Launch cancelled") toast.info(tr("Launch cancelled"));
      else if (!handlePortableLaunchError(e)) toast.err(String(e));
    } finally {
      await refreshProcessState();
      setStartBusy((s) => {
        const n = new Set(s);
        n.delete(p.id);
        return n;
      });
    }
  };

  const remove = async (id: string) => {
    if (activeIds.has(id)) {
      toast.err(tr("Stop the browser before deleting this profile"));
      return;
    }
    const actionLabel = tr("Move to recycle bin");
    if ((await confirmModal({ title: actionLabel, message: tr("Move this profile and its browser data to the recycle bin? You can restore it within 7 days."), danger: true, confirmLabel: actionLabel })) !== true) return;
    try {
      await invoke("profile_delete", { id });
      toast.ok(tr("Moved {0} profiles to the recycle bin", 1));
      setSelected((prev) => {
        const next = new Set(prev);
        next.delete(id);
        return next;
      });
      reload();
    } catch (e) { toast.err(String(e)); }
  };

  const cloneProfile = async (id: string) => {
    if (activeIds.has(id)) {
      toast.err(tr("Stop the browser before cloning this profile"));
      return;
    }
    try {
      await invoke<ProfileMeta>("profile_clone", { id });
      reload();
    } catch (e) { toast.err(String(e)); }
  };

  const exportProfiles = async (ids: string[]) => {
    if (backupInFlight.current) return;
    if (ids.length === 0) return;
    const activeCount = ids.filter((id) => activeIds.has(id)).length;
    if (activeCount > 0) {
      toast.err(tr("Stop the {0} active browser{1} before exporting", activeCount, activeCount === 1 ? "" : "s"));
      return;
    }
    backupInFlight.current = true;
    setBackupBusy(true);
    try {
      const summary = await invoke<ProfileBackupSummary>("profile_backup_export", { profileIds: ids });
      // The backup intentionally carries the Chromium os-crypt key so it can
      // be restored for another Windows user — which means anyone holding the
      // file can decrypt every session cookie inside it. Say so loudly.
      toast.warn(
        tr("Exported {0} profile backup{1} ({2} files), excluding rebuildable caches. The backup contains the browser's cookie-decryption key: anyone with this file can sign in as these accounts. Store it offline, never upload it.", summary.profileCount, summary.profileCount === 1 ? "" : "s", summary.fileCount),
      );
      // Backups are written only inside the launcher's fixed portable exports
      // directory; no arbitrary destination path crosses the trust boundary.
      await invoke("open_exports_dir");
    } catch (e) { toast.err(String(e)); }
    finally { backupInFlight.current = false; setBackupBusy(false); }
  };

  // Per-profile action menu shared by right-click and ⋮ button.
  const profileMenu = (p: ProfileMeta) => [
    { label: tr("Launch"), onClick: () => startStop(p) },
    { label: tr("Edit"), onClick: () => expand(p.id) },
    { label: tr("Clone"), onClick: () => cloneProfile(p.id) },
    { sep: true, label: "", onClick: () => {} },
    { label: tr("Move to folder…"), onClick: () => setFolderModal({ profileId: p.id }) },
    ...(p.folder
      ? [{ label: tr("Remove from folder"), onClick: () => setProfileFolder(p.id, "") }]
      : []),
    { sep: true, label: "", onClick: () => {} },
    {
      label: tr("Export profile backup"),
      onClick: () => exportProfiles([p.id]),
      title: tr("Back up persistent browser data, fingerprint, extensions, and bound proxy; exclude rebuildable caches"),
    },
    { sep: true, label: "", onClick: () => {} },
    { label: tr("Move to recycle bin"), onClick: () => remove(p.id), danger: true },
  ];

  const beginRename = (p: ProfileMeta) => {
    if (activeIds.has(p.id)) return;
    if (expanded === p.id) {
      setExpanded(null);
      setDraft(null);
    }
    setRenaming({ id: p.id, draft: p.name });
  };

  const commitRename = async (id: string, value: string) => {
    const closeEditor = () => setRenaming((current) => current?.id === id ? null : current);
    const profile = profiles.find((p) => p.id === id);
    if (!profile) {
      closeEditor();
      return;
    }
    if (activeIds.has(id)) {
      closeEditor();
      toast.err(tr("Stop the browser or wait for it to finish starting before renaming"));
      return;
    }

    if (value === profile.name) {
      closeEditor();
      return;
    }
    const error = displayNameError(value);
    if (error) { toast.err(error); return; }

    try {
      await invoke("profile_rename", { id, name: value });
      closeEditor();
      await reload();
    } catch (e) {
      toast.err(String(e));
    }
  };

  const setProfileFolder = async (id: string, f: string) => {
    // Dropping a profile onto the folder it already lives in is a no-op —
    // tell the user instead of silently doing nothing.
    const p = profiles.find((x) => x.id === id);
    if (activeIds.has(id)) {
      toast.err(tr("Stop the browser before moving this profile"));
      return;
    }
    if (p && p.folder === f) {
      const who = p.name || id.slice(0, 8);
      toast.info(f ? tr("“{0}” is already in “{1}”", who, f) : tr("“{0}” isn’t in any folder", who));
      return;
    }
    try {
      await invoke("profile_set_folder", { id, folder: f });
      if (f) rememberFolder(f);
      reload();
    } catch (e) { toast.err(String(e)); }
  };

  const deleteFolder = async (f: string) => {
    const count = profiles.filter((p) => p.folder === f).length;
    const runningCount = profiles.filter((p) => p.folder === f && running.has(p.id)).length;
    if (runningCount > 0) {
      toast.err(tr("Stop the {0} running browser{1} in this folder first", runningCount, runningCount === 1 ? "" : "s"));
      return;
    }
    // Three outcomes: recycle profiles, unfile, cancel.
    const choice = await confirmModal({
      title: tr("Delete folder “{0}”", f),
      message:
        count > 0
          ? tr("This folder has {0} profile{1}. ", count, count === 1 ? "" : "s") +
            tr("Move them to the recycle bin for 7 days, or keep them in All?")
          : tr("Delete the empty folder “{0}”?", f),
      buttons:
        count > 0
          ? [
              { label: tr("Cancel"), value: "cancel" },
              { label: tr("Keep profiles"), value: "keep" },
              { label: tr("Move to recycle bin"), value: "delete", danger: true },
            ]
          : [
              { label: tr("Cancel"), value: "cancel" },
              { label: tr("Delete"), value: "keep", danger: true },
            ],
    });
    if (choice == null || choice === "cancel") return;
    const alsoDelete = choice === "delete";
    const deletedIds = alsoDelete
      ? profiles.filter((p) => p.folder === f).map((p) => p.id)
      : [];
    try {
      const n = await invoke<number>("folder_delete", { folder: f, deleteProfiles: alsoDelete });
      // The folder lives in two places: profile tags (cleared by folder_delete)
      // and the localStorage registry of empty folders.  Drop it from the
      // registry too, otherwise the tab lingers after every profile is gone.
      forgetFolder(f);
      if (deletedIds.length > 0) {
        setSelected((prev) => new Set([...prev].filter((id) => !deletedIds.includes(id))));
      }
      if (folder === f) setFolder("all");
      reload();
      toast.ok(
        alsoDelete
          ? tr("Deleted folder “{0}”; moved {1} profiles to the recycle bin", f, n)
          : tr("Removed folder “{0}” ({1} profile{2} kept)", f, n, n === 1 ? "" : "s"),
      );
    } catch (e) { toast.err(String(e)); }
  };

  const bulkLaunch = async () => {
    const ids = [...selected];
    if (ids.length === 0) return;
    const runningIds = ids.filter((id) => running.has(id));
    if (runningIds.length > 0) {
      toast.err(tr("Stop the {0} selected running browser{1} before launching", runningIds.length, runningIds.length === 1 ? "" : "s"));
      return;
    }
    const startingIds = ids.filter(isStartingProfile);
    if (startingIds.length > 0) {
      toast.err(tr("Wait for the selected browser to finish starting"));
      return;
    }

    setStartBusy((state) => new Set([...state, ...ids]));
    for (const id of ids) queuedLaunches.current.add(id);
    for (const id of ids) {
      if (!queuedLaunches.current.delete(id)) continue;
      try {
        const res = await invoke<{ pid: number; warnings: string[] }>("launch", { profileId: id });
        for (const warning of res.warnings ?? []) toast.warn(warning);
      } catch (e) {
        if (String(e) === "Launch cancelled") toast.info(tr("Launch cancelled"));
        else if (!handlePortableLaunchError(e)) toast.err(tr("Failed to launch {0}: {1}", id.slice(0, 8), tr(String(e))));
      } finally {
        await refreshProcessState();
        setStartBusy((state) => {
          const next = new Set(state);
          next.delete(id);
          return next;
        });
      }
    }
    setSelected(new Set());
  };

  const bulkStop = async () => {
    const ids = [...selected].filter((id) => running.has(id) && !isStoppingProfile(id));
    if (ids.length === 0) return;
    setBulkStopping(true);
    const stopped = new Set<string>();
    for (const id of ids) {
      try {
        if (await stopProfile(id)) stopped.add(id);
      } catch (e) {
        toast.err(tr("Failed to stop {0}: {1}", id.slice(0, 8), e));
      }
    }
    // Keep profiles that failed to stop selected so the batch context
    // survives; the 2s poll keeps showing their real running state.
    setSelected((prev) => new Set([...prev].filter((id) => !stopped.has(id))));
    setBulkStopping(false);
  };

  const bulkDelete = async () => {
    const ids = [...selected];
    if (ids.length === 0) return;
    const activeCount = ids.filter((id) => activeIds.has(id)).length;
    if (activeCount > 0) {
      toast.err(tr("Stop the {0} selected active browser{1} first", activeCount, activeCount === 1 ? "" : "s"));
      return;
    }
    const actionLabel = tr("Move to recycle bin");
    if ((await confirmModal({ title: actionLabel, message: tr("Move {0} profiles and their browser data to the recycle bin for 7 days?", ids.length), danger: true, confirmLabel: actionLabel })) !== true) return;
    try {
      const count = await invoke<number>("profile_trash_many", { ids });
      setSelected(new Set());
      await reload();
      toast.ok(tr("Moved {0} profiles to the recycle bin", count));
    } catch (e) { toast.err(String(e)); }
  };

  const bulkExport = async () => {
    const ids = [...selected];
    await exportProfiles(ids);
  };

  const bulkImport = async () => {
    if (backupInFlight.current) return;
    backupInFlight.current = true;
    setBackupBusy(true);
    try {
      const paths = await pickProfileBackupFiles();
      if (!paths) return;
      const summary = await invoke<ProfileBackupSummary>("profile_backup_import", { paths });
      await reload();
      toast.ok(
        tr("Restored {0} profile{1}, including bound proxy settings ({2} browser-data files)", summary.profileCount, summary.profileCount === 1 ? "" : "s", summary.fileCount),
      );
    } catch (e) {
      toast.err(tr("Import failed: ") + String(e));
    } finally { backupInFlight.current = false; setBackupBusy(false); }
  };

  const expand = async (id: string) => {
    if (activeIds.has(id)) {
      toast.err(tr("Stop the browser before editing this profile"));
      return;
    }
    setRenaming(null);
    setQuickEdit(null);
    if (expanded === id) { setExpanded(null); setDraft(null); setDraftBaseline(null); return; }
    try {
      const stored = await invoke<any>("profile_get", { id });
      draftStoredBaseline.current = stored;
      setDraft(fromStored(stored));
      setDraftBaseline(fromStored(stored));
      setExpanded(id);
    } catch (e) { toast.err(String(e)); }
  };

  const newProfile = () => {
    setRenaming(null);
    setDraft(defaultForm());
    setDraftBaseline(null);
    setExpanded("__new__");
  };

  const nameError = draft ? displayNameError(draft.name, draftBaseline?.name) : null;
  const saveDraft = async () => {
    if (!draft || saveInFlight.current) return;
    if (nameError) {
      toast.err(nameError);
      return;
    }
    saveInFlight.current = true;
    setSaveBusy(true);
    try {
      const fp = fingerprints.find((g) => g.id === draft.gpu_preset_id) ?? null;
      // Preserve the durable config when editing an existing profile. In
      // particular, its screen/window block was clamped to this display when
      // the profile was created and must not be replaced by donor dimensions
      // merely because NAME (or another unrelated field) changed.
      const existing = draft.id
        ? await invoke<any>("profile_get", { id: draft.id })
        : null;
      // Merge unchanged editor fields from the latest stored profile, including
      // extension choices changed through the API while this editor was open.
      const edited = toStored(draft, fp, draft.id ? draftStoredBaseline.current : null, draftBaseline);
      let payload = edited;
      if (draft.id) {
        try { payload = mergeProfileEdits(draftStoredBaseline.current, edited, existing); }
        catch (e) { throw tr("These fields changed elsewhere: {0}. Reopen the editor to review the latest values.", e instanceof Error ? e.message : String(e)); }
      }
      if (!draft.id && folder !== "all") payload._meta.folder = folder;
      const saved = await invoke<ProfileMeta>("profile_save", { payload });
      setExpanded(null);
      setDraft(null);
      setDraftBaseline(null);
      reload();
      toast.ok(draft.id ? tr("Profile saved") : tr("Created \"{0}\"", saved.name));
    } catch (e) { toast.err(String(e)); }
    finally { saveInFlight.current = false; setSaveBusy(false); }
  };

  const toggleSel = (id: string) => {
    setSelected((s) => {
      const n = new Set(s);
      if (n.has(id)) n.delete(id); else n.add(id);
      return n;
    });
  };

  const handleProfileDragEnd = async (event: DragEndEvent) => {
    const { over } = event;
    if (over?.data.current?.type === "profile-folder") {
      await setProfileFolder(String(event.active.id), String(over.data.current.folder ?? ""));
      return;
    }
    const drop = listDrop(event, visible, "profile");
    if (!drop) return;
    setProfiles(moveByAnchor(profiles, drop.id, drop.anchorId, drop.placement));
    try {
      await invoke("profile_move_order", drop);
    } catch (error) {
      // Reload instead of restoring the stale snapshot: a store-changed
      // reload may have landed while the move was in flight (e.g. an MCP
      // import), and overwriting it would drop those rows until the next
      // poll.
      await reload();
      toast.err(tr("Could not save profile order: {0}", String(error)));
    }
  };

  return (
    <DndContext
      {...sort}
      onDragEnd={handleProfileDragEnd}
    >
    <section className="page">
      <PageToolbar title={tr("Browsers")} search={{ value: search, onChange: setSearch }}>
        <button className="btn-ghost" disabled={backupBusy || operations.runtime} onClick={bulkImport} title={tr("Import one or more .shardx-backup files")}><Icon.Download size={16} /> {tr("Import profile backup")}</button>
        <button className="btn-primary" disabled={saveBusy || operations.runtime || !!recovery?.incomplete} onClick={newProfile}><Plus /> {tr("New profile")}</button>
      </PageToolbar>

      <dl className="metric-strip">
        <Metric label={tr("Profiles")} value={String(profiles.length)} accent />
        <Metric label={tr("Running")} value={processState ? String(runningCount) : "—"} running={runningCount > 0} />
        <Metric label={tr("Proxies")} value={String(proxies.length)} />
        <Metric label={tr("Templates")} value={String(fingerprints.length)} />
      </dl>

        <div className="folder-tabs" ref={folderTabsRef}>
            <FolderDropTab
              dropId="profile-folder:all"
              folder=""
              className={`folder-tab ${folder === "all" ? "active" : ""}`}
              onClick={() => setFolder("all")}
            >
               {tr("All")}<span className="tab-count">{profiles.length}</span>
            </FolderDropTab>
            {folders.map((f) => (
              <FolderDropTab
                key={f}
                dropId={`profile-folder:${f}`}
                folder={f}
                className={`folder-tab ${folder === f ? "active" : ""}`}
                onClick={() => setFolder(f)}
                title={tr("Right-click for folder actions · drop profiles to move them")}
                onContextMenu={(e) =>
                  ctx.open(e, [
                    { label: tr("Delete folder…"), onClick: () => deleteFolder(f), danger: true },
                  ])
                }
              >
                {f}
                <span className="tab-count">
                  {profiles.filter((p) => p.folder === f).length}
                </span>
              </FolderDropTab>
            ))}
            <button
                 className="folder-tab folder-tab-add"
                 title={tr("Create a new folder")}
                 aria-label={tr("Create a new folder")}
              onClick={() => setFolderModal({ profileId: null })}
            >
               <Plus />
            </button>
      </div>
      {recovery?.incomplete && <div className="operation-banner" role="alert"><div><strong>{tr("Browser process recovery needs attention")}</strong>{recovery.error && <p>{tr(recovery.error)}</p>}</div><button className="btn-ghost" disabled={recovering} onClick={() => void retryRecovery()}>{recovering ? tr("Recovering browser processes…") : tr("Retry browser process recovery")}</button></div>}
      {(backupBusy || operations.runtime || operations.profiles.length > 0) && <div className="operation-banner" role="status">{operations.runtime ? tr("Runtime update in progress. Profile changes will be available when it finishes.") : tr("Profile backup in progress. Keep the launcher open until it finishes.")}</div>}
      <SelectionBar count={selected.size}>
          <button
            className="btn-ghost btn-sm"
            onClick={bulkLaunch}
            disabled={selectedHasActive}
            title={selectedHasRunning ? tr("Stop selected running browsers before launching") : selectedHasStarting ? tr("Wait for selected browsers to finish starting") : tr("Launch selected profiles")}
          ><Icon.Play size={16} /> {tr("Launch")}</button>
          <button className="btn-ghost btn-sm" onClick={bulkStop} disabled={!selectedCanStop || bulkStopping}>
            {bulkStopping ? <Icon.Loader size={16} className="status-spinner" /> : <Icon.Stop size={16} />} {tr(bulkStopping ? "Stopping…" : "Stop")}
          </button>
          {selectedHasStarting && <button className="btn-ghost btn-sm" onClick={() => {
            for (const id of selected) if (isStartingProfile(id)) void cancelStart(id);
          }}>{tr("Cancel launch")}</button>}
          <button className="btn-ghost btn-sm" disabled={selectedHasActive} onClick={() => setAssigning(true)}>{tr("Assign proxies")}</button>
          <button
            className="btn-ghost btn-sm"
            onClick={bulkExport}
            disabled={selectedHasActive || backupBusy}
            title={selectedHasActive ? tr("Stop selected active browsers before exporting") : tr("Back up selected profiles, excluding rebuildable caches")}
          ><Icon.Upload size={16} /> {tr("Export profile backup")}</button>
          <button
            className="btn-ghost btn-sm"
            onClick={bulkDelete}
            disabled={selectedHasActive}
            title={moveToTrashTitle}
          ><Icon.Trash size={16} /> {tr("Move to recycle bin")}</button>
      </SelectionBar>
      {loadError !== null && <ListState kind="error" text={tr("Unable to load browsers: {0}", loadError)} />}
      {folderModal && (() => {
        const moving = folderModal.profileId
          ? profiles.find((p) => p.id === folderModal!.profileId) ?? null
          : null;
        // "move" mode: pick from other folders; "create" mode: just the input.
        const pickable = moving ? folders.filter((f) => f !== moving.folder) : [];
        const assign = (f: string) => {
          if (folderModal!.profileId) setProfileFolder(folderModal!.profileId, f);
          else rememberFolder(f);
          setFolder(f);
          setFolderModal(null);
        };
        return (
          <FolderModal
            mode={folderModal.profileId ? "move" : "create"}
            existing={pickable}
            onPick={assign}
            onCreate={(name) => { const f = name.trim(); if (f) assign(f); }}
            onClose={() => setFolderModal(null)}
          />
        );
      })()}

      {assigning && <AssignProxiesDialog
        profiles={profiles} proxies={proxies} selected={selected}
        activeIds={activeIds}
        onClose={() => setAssigning(false)} onSaved={reload}
      />}
      <div className="rows browser-rows">
        <div className="rows-head t-cols">
          <div className="sort-head" title={tr("Drag rows to reorder")}><Icon.Grip size={16} /></div>
          <div>
            <input
              type="checkbox"
              title={tr("Select all matching rows")}
              checked={visible.length > 0 && visible.every((p) => selected.has(p.id))}
              ref={(el) => {
                if (!el) return;
                const anySel = visible.some((p) => selected.has(p.id));
                const allSel = visible.every((p) => selected.has(p.id));
                el.indeterminate = anySel && !allSel;
              }}
              onChange={(e) => {
                setSelected((prev) => {
                  const next = new Set(prev);
                  if (e.target.checked) {
                    for (const p of visible) next.add(p.id);
                  } else {
                    for (const p of visible) next.delete(p.id);
                  }
                  return next;
                });
              }}
            />
          </div>
          <div>{tr("Name")}</div><div className="head-status">{tr("Status")}</div><div className="head-proxy">{tr("Proxy")}</div><div>{tr("Notes")}</div><div className="head-lastrun">{tr("Last run")}</div><div className="head-actions">{tr("Actions")}</div>
        </div>
        {expanded === "__new__" && draft && (
          <div className="row-wrap row-expanded row-new">
            <InlineEditor
              draft={draft}
              nameError={nameError}
              setDraft={setDraft}
              proxies={proxies}
              fingerprints={fingerprints}
              onSave={saveDraft}
              busy={saveBusy}
              onCancel={() => { setExpanded(null); setDraft(null); }}
            />
          </div>
        )}
        <SortableContext items={visible.map((profile) => profile.id)} strategy={verticalListSortingStrategy}>
        {visible.map((p) => {
          const px = p.proxy_id ? proxyMap[p.proxy_id] : null;
          const proxySnapshot = px ? measuredProxyExit(px) : null;
          const proxyCountry = proxySnapshot?.country_code.trim().toUpperCase() || "";
          const isRunning = running.has(p.id);
          const isStarting = isStartingProfile(p.id);
          const isStopping = isStoppingProfile(p.id);
          const isReserved = operations.runtime || !!recovery?.incomplete || operations.profiles.includes(p.id);
          const isActive = !processState || activeIds.has(p.id) || isReserved;
          const status = isStopping ? "stopping" : isRunning ? "running" : isStarting ? "starting" : isReserved ? "busy" : !processState ? "unknown" : "idle";
          const statusLabel = tr({ running: "Running", busy: "Busy", starting: "Starting…", stopping: "Stopping…", unknown: "Browser status unavailable", idle: "Idle" }[status]);
          const launchLabel = status === "running" ? tr("Stop browser") : status === "starting" ? tr("Cancel launch") : status === "idle" ? tr("Start browser") : statusLabel;
          const isExpanded = expanded === p.id;
          const isSel = selected.has(p.id);
          const edit = renaming?.id === p.id ? renaming : null;
          return (
            <SortableRow
              key={p.id}
              id={p.id}
              kind="profile"
              className={`row-wrap${isExpanded ? " row-expanded" : ""}`}
              rowClassName="row t-cols browser-data-row"
              disabledReason={isActive ? tr("Stop the browser before reordering this profile") : search.trim() ? tr("Clear search to reorder profiles") : isExpanded ? tr("Close the editor before reordering") : undefined}
              onContextMenu={(e) => {
                if (isActive) {
                  e.preventDefault();
                  return;
                }
                ctx.open(e, profileMenu(p));
              }}
              footer={isExpanded && draft ? (
                <InlineEditor
                  draft={draft}
                  nameError={nameError}
                  setDraft={setDraft}
                  proxies={proxies}
                  fingerprints={fingerprints}
                  onSave={saveDraft}
                  busy={saveBusy}
                  onCancel={() => { setExpanded(null); setDraft(null); }}
                />
              ) : undefined}
            >
                <div>
                  <input type="checkbox" aria-label={p.name} checked={isSel} onChange={() => toggleSel(p.id)} />
                </div>
                <div
                  className={`cell-name ${isActive ? "cell-locked" : ""}`}
                  onClick={isActive || edit ? undefined : () => beginRename(p)}
                  title={isActive ? tr("Stop the browser or wait for it to finish starting before renaming") : tr("Click to rename")}
                >
                  {edit ? (
                    <input
                      autoFocus
                      className="inline-rename profile-inline-rename"
                      value={edit.draft}
                      onChange={(e) => setRenaming({ id: p.id, draft: e.target.value })}
                      onBlur={(e) => commitRename(p.id, e.currentTarget.value)}
                      onKeyDown={(e) => {
                        if (e.key === "Enter") e.currentTarget.blur();
                        else if (e.key === "Escape") setRenaming(null);
                      }}
                      aria-label={tr("Rename {0}", p.name)}
                    />
                  ) : <div className="name-main" title={p.name}>{p.name}</div>}
                  <div className="name-sub table-detail">{p.id.slice(0, 8)}</div>
                </div>
                <div className="cell-status" data-state={status} role="img" aria-label={statusLabel} title={statusLabel}>
                  {isStarting || isStopping ? <Icon.Loader size={14} className="status-spinner" /> : status === "busy" ? <Clock size={14} /> : status === "unknown" ? <Icon.Info size={14} /> : (
                    <svg width="14" height="14" viewBox="0 0 14 14" aria-hidden="true" focusable="false">
                      <path d="M7 1.5 12.5 7 7 12.5 1.5 7Z" fill={isRunning ? "currentColor" : "none"} stroke="currentColor" strokeWidth="1.25" />
                    </svg>
                  )}
                </div>
                <div
                  className={`cell-proxy cell-click ${px ? "" : "cell-proxy-direct"} ${isActive ? "cell-locked" : ""}`}
                  onClick={isActive ? undefined : () => setQuickEdit({ kind: "proxy", profile: p })}
                  title={isActive ? tr("Stop the browser or wait for it to finish starting before changing proxy") : tr("Change proxy")}
                >
                  {px ? (
                    <>
                      <div className="proxy-main">
                        <span className={`badge badge-${px.kind}`}>{px.kind}</span>
                        {proxyCountry ? (
                          <>
                            <CountryFlag cc={proxyCountry} />
                            <span className="flag">{proxyCountry}</span>
                          </>
                        ) : proxySnapshot?.country.trim() ? <span className="flag">{proxySnapshot.country.trim()}</span> : null}
                      </div>
                      {proxySnapshot
                        ? <ProxyLocationDetail city={proxySnapshot.city} ip={proxySnapshot.ip} />
                        : <span className="muted table-detail">{proxyResultLabel(px)}</span>}
                    </>
                  ) : <span className="muted">{tr(p.proxy_id ? "Proxy not found" : "— direct —")}</span>}
                </div>
                <div
                  className={`cell-notes cell-click ${isActive ? "cell-locked" : ""} ${(p.notes || "").includes("\n") ? "notes-multi" : ""}`}
                  title={isActive ? tr("Stop the browser or wait for it to finish starting before editing notes") : p.notes || tr("Click to edit notes")}
                  onClick={isActive ? undefined : () => setQuickEdit({ kind: "notes", profile: p })}
                >
                  {p.notes ? <span className="notes-text profile-notes-text">{p.notes}</span> : <span className="muted">—</span>}
                </div>
                <div className="cell-lastrun">
                  {p.launch_blocker && !isRunning ? (
                    <span className="last-run-blocked" title={tr("{0}\nLast run · {1}", tr(p.launch_blocker), p.last_launched_at ? fmtTs(p.last_launched_at) : tr("never"))}>{tr("Cannot start")}</span>
                  ) : <span className="muted">{p.last_launched_at ? fmtTs(p.last_launched_at) : tr("never")}</span>}
                </div>
                <div className="row-actions">
                  <button
                    className="icon-btn btn-launch"
                    data-state={status}
                    onClick={() => startStop(p)}
                    disabled={isStopping || status === "busy" || status === "unknown"}
                    title={launchLabel}
                    aria-label={launchLabel}
                    aria-busy={isStarting || isStopping}
                  >
                    {isStarting || isStopping ? <Icon.Loader size={16} className="status-spinner" /> : isRunning ? <Icon.Stop size={16} /> : status === "busy" ? <Clock size={16} /> : status === "unknown" ? <Icon.Info size={16} /> : <Icon.Play size={16} />}
                  </button>
                  <button className="icon-btn" onClick={() => expand(p.id)} disabled={isActive} title={isActive ? tr("Stop browser before editing") : tr("Edit")}><Icon.Edit size={16} /></button>
                  <button className="icon-btn" onClick={() => cloneProfile(p.id)} disabled={isActive} title={isActive ? tr("Stop browser before cloning") : tr("Clone")}><Icon.Clone size={16} /></button>
                  <button className="icon-btn danger" onClick={() => remove(p.id)} disabled={isActive} title={isActive ? tr("Stop the browser before deleting this profile") : tr("Move to recycle bin")} aria-label={tr("Move to recycle bin")}><Icon.Trash size={16} /></button>
                  <button
                    className="icon-btn"
                    onClick={(e) => { e.stopPropagation(); ctx.open(e, profileMenu(p)); }}
                    disabled={isActive}
                    title={isActive ? tr("Stop browser before using more actions") : tr("More actions")}
                  ><Icon.More size={16} /></button>
                </div>
            </SortableRow>
          );
        })}
        </SortableContext>
        {visible.length === 0 && !expanded && loadError === null && (loading
          ? <ListState kind="loading" text={tr("Loading…")} />
          : <ListState kind="empty" text={tr(search.trim() ? "No matching browsers" : folder !== "all" ? "No browsers in this folder" : "No profiles yet")} />)}
      </div>
      {ctx.node}
      {quickEdit && (
        <QuickEditDialog
          kind={quickEdit.kind}
          profile={quickEdit.profile}
          proxies={proxies}
          onClose={() => setQuickEdit(null)}
          onSaved={() => { setQuickEdit(null); reload(); }}
        />
      )}
    </section>
    <ListSortOverlay />
    </DndContext>
  );
}

function ProxyLocationDetail({ city, ip }: { city?: string; ip?: string }) {
  const name = city?.trim();
  const address = ip?.trim();
  const detail = [name, address].filter(Boolean).join(" · ");
  return (
    <span className="proxy-location-detail muted table-detail" title={detail || undefined}>
      {(name || !address) && <span>{name || "—"}</span>}
      {name && address && <span className="proxy-detail-separator">·</span>}
      {address && <span className="proxy-detail-ip">{address}</span>}
    </span>
  );
}

function proxyBindingOption(proxy: CatalogProxy): CSOption<string> {
  const label = proxy.name || `${proxy.host}:${proxy.port}`;
  const snapshot = measuredProxyExit(proxy);
  if (!snapshot) return { value: proxy.id, label, detail: proxyResultLabel(proxy) };
  const locationParts = [
    snapshot.city,
    snapshot.region,
    snapshot.country_code || snapshot.country,
  ]
    .map((part) => (part || "").trim())
    .filter((part, index, all) => (
      !!part
      && all.findIndex((value) => value.toLowerCase() === part.toLowerCase()) === index
    ));
  const location = locationParts.join(", ") || tr("Exit location unknown");
  return { value: proxy.id, label, detail: `${location} · IP ${snapshot.ip.trim()}` };
}

function optionText(option: CSOption<string | number>) {
  return option.detail ? `${option.label} · ${option.detail}` : option.label;
}

function AssignProxiesDialog({ profiles, proxies, selected, activeIds, onClose, onSaved }: {
  profiles: ProfileMeta[]; proxies: CatalogProxy[]; selected: Set<string>; activeIds: Set<string>;
  onClose: () => void; onSaved: () => void | Promise<void>;
}) {
  const [chosen, setChosen] = useState(new Set<string>());
  const [sharing, setSharing] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const targets = profiles.filter((p) => selected.has(p.id));
  const usedBy: Record<string, string[]> = {};
  for (const p of profiles) if (p.proxy_id) (usedBy[p.proxy_id] ??= []).push(p.id);
  const plan = planAssignment(targets.map((p) => p.id), proxies.filter((p) => chosen.has(p.id)).map((p) => p.id), sharing, usedBy);
  const blocked = targets.some((p) => activeIds.has(p.id));
  const proxyName = (id: string | null) => {
    if (!id) return tr("Direct connection");
    const p = proxies.find((p) => p.id === id);
    return p ? optionText(proxyBindingOption(p)) : tr("Proxy not found");
  };
  const apply = async () => {
    setBusy(true);
    setError("");
    try {
      const applied = await invoke<number>("profile_assign_proxies", {
        pairs: plan.pairs.map((pair) => ({ ...pair, expectedProxyId: profiles.find((p) => p.id === pair.profileId)!.proxy_id })),
        allowSharing: sharing,
      });
      toast.ok(tr("Assigned proxies to {0} profiles", applied));
      onClose();
    } catch (e) {
      setError(tr(String(e)));
    } finally {
      await onSaved();
      setBusy(false);
    }
  };
  return (
    <DialogBackdrop onClose={() => { if (!busy) onClose(); }} dismissOnBackdrop={false}>
      <div className="dialog assign-dialog">
        <header className="dialog-head">
          <h2>{tr("Assign proxies")}</h2>
          <button className="icon-btn" disabled={busy} onClick={onClose} aria-label={tr("Close")} title={tr("Close")}><X /></button>
        </header>
        <div className="dialog-body">
          <p className="muted">{tr("Profiles and proxies are paired in list order. Profiles without a match keep their current binding.")}</p>
          <div className="assign-proxy-list">
            {proxies.length === 0 && <p>{tr("No proxies available")}</p>}
            {proxies.map((p) => <label className="row-inline" key={p.id}>
              <input type="checkbox" checked={chosen.has(p.id)} disabled={busy} onChange={(event) => {
                setChosen((current) => { const next = new Set(current); if (event.target.checked) next.add(p.id); else next.delete(p.id); return next; });
              }} />
              <span>{optionText(proxyBindingOption(p))}</span>
              <span className="muted small">{p.kind} · {usedBy[p.id]?.length ?? 0}  {tr("bindings")}</span>
            </label>)}
          </div>
          <label className="row-inline">
            <input type="checkbox" checked={sharing} disabled={busy} onChange={(e) => setSharing(e.target.checked)} />
            <span>{tr("Allow sharing proxies (round-robin)")}</span>
          </label>
          <p className="muted small">{plan.pairs.length}  {tr("assignments ·")} {plan.left.length}  {tr("unchanged ·")} {plan.skippedShared.length}  {tr("occupied proxies skipped")}</p>
          <div className="assign-preview">
            <table>
              <thead><tr><th>{tr("Profile")}</th><th>{tr("Current proxy")}</th><th>{tr("Assigned proxy")}</th></tr></thead>
              <tbody>{targets.map((p) => {
                const pair = plan.pairs.find((pair) => pair.profileId === p.id);
                return <tr key={p.id}><td>{p.name}</td><td>{proxyName(p.proxy_id)}</td><td>{pair ? proxyName(pair.proxyId) : tr("Unchanged")}</td></tr>;
              })}</tbody>
            </table>
          </div>
          {blocked && <p className="error">{tr("Stop the selected browsers before assigning proxies")}</p>}
          {error && <p className="error" role="alert">{error}</p>}
        </div>
        <footer className="dialog-foot">
          <button className="btn-ghost" disabled={busy} onClick={onClose}>{tr("Cancel")}</button>
          <button className="btn-primary" disabled={busy || blocked || plan.pairs.length === 0} onClick={apply}>{busy ? tr("Applying…") : tr("Apply assignment")}</button>
        </footer>
      </div>
    </DialogBackdrop>
  );
}

function QuickEditDialog({
  kind, profile, proxies, onClose, onSaved,
}: {
  kind: "proxy" | "notes";
  profile: ProfileMeta;
  proxies: CatalogProxy[];
  onClose: () => void;
  onSaved: () => void;
}) {
  const [proxyId, setProxyId] = useState<string | null>(profile.proxy_id);
  const [notes, setNotes] = useState(profile.notes);
  const [savingNotes, setSavingNotes] = useState(false);
  const proxyOptions = proxies.map(proxyBindingOption);
  const currentProxy = proxyOptions.find((option) => option.value === proxyId);

  const saveProxy = async () => {
    try {
      await invoke("profile_bind_proxy", { profileId: profile.id, proxyId });
      toast.ok(tr("Proxy updated"));
      onSaved();
    } catch (e) { toast.err(String(e)); }
  };

  const saveNotes = async () => {
    if (savingNotes) return;
    setSavingNotes(true);
    try {
      await invoke("profile_set_notes", { id: profile.id, notes });
      toast.ok(tr("Notes saved"));
      onSaved();
    } catch (e) {
      toast.err(String(e));
    } finally {
      setSavingNotes(false);
    }
  };

  return (
    <DialogBackdrop onClose={onClose} dismissOnBackdrop={false}>
      <div className="dialog">
        <header className="dialog-head">
          <h2>{kind === "proxy" ? tr("Bind proxy") : tr("Edit notes")} — {profile.name}</h2>
          <button className="icon-btn" disabled={savingNotes} onClick={onClose} aria-label={tr("Close")} title={tr("Close")}><X /></button>
        </header>
        <div className="dialog-body">
          {kind === "proxy" ? (
            <NativeSelectField label={tr("Proxy")} value={proxyId ?? ""} title={currentProxy && optionText(currentProxy)} onChange={(e) => setProxyId(e.target.value || null)}>
              <option value="">{tr("— direct connection —")}</option>
              {proxyId && !currentProxy && <option value={proxyId} disabled>{tr("Proxy not found")}</option>}
              {proxyOptions.map((option) => (
                <option key={option.value} value={option.value}>{optionText(option)}</option>
              ))}
            </NativeSelectField>
          ) : (
            <label>
              <span className="lbl">{tr("Notes")}</span>
              <textarea className="profile-notes-text" rows={6} value={notes} readOnly={savingNotes} onChange={(e) => setNotes(e.target.value)} autoFocus />
            </label>
          )}
        </div>
        <footer className="dialog-foot">
          <button className="btn-ghost" disabled={savingNotes} onClick={onClose}>{tr("Cancel")}</button>
          <button className="btn-primary" disabled={savingNotes} aria-busy={savingNotes} onClick={kind === "proxy" ? saveProxy : saveNotes}>
            <Save /> {savingNotes ? tr("Saving…") : tr("Save")} </button>
        </footer>
      </div>
    </DialogBackdrop>
  );
}

type IdentityPreview = {
  issues: string[];
  changes: { field: string; current: unknown; proposed: unknown }[];
  revision: string;
};

function ProfileIdentityNotice({ id }: { id: string }) {
  const [preview, setPreview] = useState<IdentityPreview | null>(null);
  const [error, setError] = useState<string | null>(null);
  useEffect(() => {
    let active = true;
    invoke<IdentityPreview>("profile_identity_preview", { id }).then(value => {
      if (active) setPreview(value);
    }).catch(reason => { if (active) setError(String(reason)); });
    return () => { active = false; };
  }, [id]);
  if (error) return <p className="field-error" role="alert">{error}</p>;
  if (!preview?.issues.length) return null;
  const display = (value: unknown) => value == null ? tr("Empty") : typeof value === "string" ? value : JSON.stringify(value);
  const repair = async () => {
    const title = tr("Repair browser identity");
    const details = preview.changes.map(({ field, current, proposed }) =>
      field + "\n" + tr("Current") + " " + display(current) + "\n" + tr("Proposed") + " " + display(proposed));
    if ((await confirmModal({ title, message: details.join("\n\n"), confirmLabel: title })) !== true) return;
    try {
      await invoke("profile_repair_identity", { id, expectedRevision: preview.revision });
      setPreview(null);
      toast.ok(tr("Browser identity repaired. Reopen the editor to load the updated values."));
    } catch (reason) { setError(String(reason)); }
  };
  return <div className="field-error">
    <strong>{tr("Browser identity conflict")}</strong>
    <ul>{preview.issues.map(issue => <li key={issue}>{issue}</li>)}</ul>
    {preview.changes.length > 0 && <button type="button" className="btn-sm btn-ghost" onClick={repair}>{tr("Repair browser identity")}</button>}
  </div>;
}

// ---- inline editor ----

function InlineEditor({
  draft, nameError, setDraft, proxies, fingerprints, onSave, onCancel, busy,
}: {
  draft: ProfileForm;
  nameError: string | null;
  setDraft: (f: ProfileForm) => void;
  proxies: CatalogProxy[];
  fingerprints: FingerprintEntry[];
  onSave: () => void;
  onCancel: () => void;
  busy: boolean;
}) {
  const f = draft;
  const [extensionsOpen, setExtensionsOpen] = useState(false);
  const extensionPickerId = useId();
  const u = <K extends keyof ProfileForm>(k: K, v: ProfileForm[K]) => setDraft({ ...f, [k]: v });
  const draftRef = useRef(f);
  draftRef.current = f;
  const gpuPickRequest = useRef(0);
  const gpuRecommendationRequest = useRef(0);
  const [hardwareSource, setHardwareSource] = useState<{
    presetId: string;
    configs: HardwareConfig[];
  } | null>(null);

  // OS filter init from bound fingerprint's platform; new profile uses host OS.
  const currentFp = fingerprints.find((x) => x.id === f.gpu_preset_id);
  const [osFilter, setOsFilter] = useState<OsPlatform>(
    (currentFp?.platform as OsPlatform) ?? HOST_OS
  );
  const gpusForOs = useMemo(
    () => fingerprints.filter((fp) => fp.platform === osFilter && !fp.issues.length),
    [fingerprints, osFilter],
  );

  /// Pick GPU = full fingerprint snap; toStored carries lib.payload at save.
  const setGpu = async (id: string, fromRecommendation = false) => {
    if (!fromRecommendation) gpuRecommendationRequest.current += 1;
    const fp = fingerprints.find((x) => x.id === id);
    if (!fp || fp.issues.length) return;
    const nav = fp.payload?.navigator ?? {};
    const request = ++gpuPickRequest.current;
    let picks: PresetEnrichPicks;
    try {
      picks = await invoke<PresetEnrichPicks>("enrich_picks_for_preset", { presetId: id });
    } catch (e) {
      toast.err(tr("Unable to load hardware configurations: {0}", String(e)));
      return;
    }
    if (request !== gpuPickRequest.current) return;
    const configs = picks.hardware_configs ?? [];
    const selectedIsValid = configs.some(
      (c) =>
        c.hardware_concurrency === picks.hardware_concurrency &&
        c.device_memory === picks.device_memory,
    );
    if (!selectedIsValid) {
      toast.err(tr("Backend returned an invalid hardware configuration"));
      return;
    }
    setHardwareSource({ presetId: id, configs });
    const current = draftRef.current;
    setDraft({
      ...current,
      gpu_preset_id: id,
      hardware_concurrency: picks.hardware_concurrency,
      device_memory: picks.device_memory,
      platform_version: picks.platform_version ?? nav.platform_version ?? current.platform_version,
      user_agent: nav.user_agent ?? current.user_agent,
    });
  };

  const setRecommendedGpu = async (os: OsPlatform, replaceCurrent: boolean) => {
    const request = ++gpuRecommendationRequest.current;
    const fallbackPool = fingerprints.filter((fp) => fp.platform === os && !fp.issues.length);
    try {
      const id = await invoke<string>("fingerprint_recommend", { platform: os });
      if (request !== gpuRecommendationRequest.current) return;
      const currentId = draftRef.current.gpu_preset_id;
      const currentExists = fingerprints.some((fp) => fp.id === currentId);
      if (!replaceCurrent && currentExists) return;
      if (fingerprints.some((fp) => fp.id === id)) {
        await setGpu(id, true);
        return;
      }
      console.warn(tr("Recommended template is missing from the library: {0}", id));
    } catch (e) {
      if (request !== gpuRecommendationRequest.current) return;
      console.warn("fingerprint recommendation failed:", e);
    }

    const fallback = fallbackPool[Math.floor(Math.random() * fallbackPool.length)];
    if (fallback && request === gpuRecommendationRequest.current) {
      await setGpu(fallback.id, true);
    }
  };

  // Existing profiles did not pass through setGpu in this editor session.
  // Load the same backend-owned combinations without changing their values.
  useEffect(() => {
    const presetId = f.gpu_preset_id;
    if (!presetId || hardwareSource?.presetId === presetId) return;
    let disposed = false;
    invoke<PresetEnrichPicks>("enrich_picks_for_preset", { presetId })
      .then((picks) => {
        if (!disposed) {
          setHardwareSource({ presetId, configs: picks.hardware_configs ?? [] });
        }
      })
      .catch((e) => {
        if (!disposed) console.warn("hardware configuration load failed:", e);
      });
    return () => { disposed = true; };
  }, [f.gpu_preset_id, hardwareSource?.presetId]);

  // Pick an unused or least-used template only for a fresh identity. An
  // existing legacy profile with no match must keep its stored fingerprint.
  useEffect(() => {
    if (fingerprints.length === 0 || f.id) return;
    const exists = fingerprints.some((g) => g.id === f.gpu_preset_id);
    if (!exists) {
      void setRecommendedGpu(osFilter, false);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [fingerprints, osFilter, f.gpu_preset_id]);

  const pickOs = (os: OsPlatform) => {
    setOsFilter(os);
    // An OS change is an automatic choice, so prefer its least-used template.
    if (!currentFp || currentFp.platform !== os) {
      void setRecommendedGpu(os, true);
    }
  };

  const templateError = (!f.id || (currentFp && currentFp.platform !== osFilter))
    && !gpusForOs.some((entry) => entry.id === f.gpu_preset_id)
    ? tr("Choose an available template for the selected platform")
    : null;
  const saveError = nameError ?? templateError;

  const hardwareConfigs =
    hardwareSource?.presetId === f.gpu_preset_id ? hardwareSource.configs : [];
  const cpuOptions = [...new Set(hardwareConfigs.map((c) => c.hardware_concurrency))]
    .sort((a, b) => a - b);
  if (!cpuOptions.includes(f.hardware_concurrency)) cpuOptions.push(f.hardware_concurrency);
  const memoryOptions = [...new Set(
    hardwareConfigs
      .filter((c) => c.hardware_concurrency === f.hardware_concurrency)
      .map((c) => c.device_memory),
  )].sort((a, b) => a - b);
  if (!memoryOptions.includes(f.device_memory)) memoryOptions.push(f.device_memory);

  const setCpu = (hardwareConcurrency: number) => {
    const allowedMemory = hardwareConfigs
      .filter((c) => c.hardware_concurrency === hardwareConcurrency)
      .map((c) => c.device_memory);
    const deviceMemory = allowedMemory.includes(f.device_memory)
      ? f.device_memory
      : allowedMemory[0] ?? f.device_memory;
    setDraft({
      ...f,
      hardware_concurrency: hardwareConcurrency,
      device_memory: deviceMemory,
    });
  };

  const setMemory = (deviceMemory: number) => {
    const valid = hardwareConfigs.length === 0 || hardwareConfigs.some(
      (c) =>
        c.hardware_concurrency === f.hardware_concurrency &&
        c.device_memory === deviceMemory,
    );
    if (valid) u("device_memory", deviceMemory);
  };

  return (
    <fieldset className="inline-editor" disabled={busy}>
      <div className="ie-stripe" />
      <div className="ie-grid">
        {/* ----- col 1: identity + hardware ----- */}
        <div className="ie-section">
          <div className="ie-section-title">{tr("Identity")}</div>
          <Field
            label={tr("Profile name")}
            value={f.name}
            onChange={(v) => u("name", v)}
            placeholder={tr("e.g. shop-pl-1")}
            error={nameError}
          />

          <ControlField label={tr("Operating system")}>
            {(captionId) => <div className="seg" role="group" aria-labelledby={captionId}>
              {OS_PLATFORMS.map((platform) => (
                <button
                  key={platform}
                  type="button"
                  className={`seg-btn ${osFilter === platform ? "active" : ""}`}
                  aria-pressed={osFilter === platform}
                  onClick={() => pickOs(platform)}
                >
                  {platform}
                </button>
              ))}
            </div>}
          </ControlField>

          <CSSelect
            label={tr("GPU / device (from Template Library)")}
            value={f.gpu_preset_id}
            onChange={(v) => setGpu(v)}
            placeholder={tr("No {0} templates in the library", osFilter)}
            options={gpusForOs.map((g) => ({ value: g.id, label: g.label }))}
          />

          <Field label={tr("User-Agent")} value={f.user_agent} mono />
          {f.id && <ProfileIdentityNotice id={f.id} />}

          <div className="form-row">
            <SelectField
              label={tr("Logical CPUs")}
              value={f.hardware_concurrency}
              onChange={setCpu}
              options={cpuOptions}
            />
            <SelectField
              label={tr("Memory (GB)")}
              value={f.device_memory}
              onChange={setMemory}
              options={memoryOptions}
            />
          </div>

          <CSSelect
            label={tr("Proxy")}
            value={f.proxy_id ?? ""}
            onChange={(v) => u("proxy_id", v ? v : null)}
            placeholder={tr("Proxy not found")}
            options={[
              { value: "", label: tr("— direct connection —") },
              ...proxies.map(proxyBindingOption),
            ]}
          />
        </div>

        {/* ----- col 2: locale + noise ----- */}
        <div className="ie-section">
          <div className="ie-section-title">{tr("Locale")}</div>
          <div className="form-row">
            <CSSelect
              label={tr("Timezone")}
              value={f.timezone}
              onChange={(v) => u("timezone", v)}
              options={TIMEZONES.map((tz) => ({
                value: tz,
                label: tz === AUTO_TZ ? tr("Auto (from proxy geo)") : tz,
              }))}
            />
            <CSSelect
              label={tr("Language")}
              value={f.language}
              onChange={(v) => u("language", v)}
              options={LOCALES.map((l) => ({ value: l.code, label: tr(l.label) }))}
            />
          </div>

          <div className="ie-section-title" style={{ marginTop: 6 }}>{tr("Noise")}</div>
          <div className="noise-grid noise-grid-3">
            <Pair label="Canvas"        value={f.noise_canvas}        on={(v) => u("noise_canvas", v)} />
            <Pair label="WebGL"         value={f.noise_webgl}         on={(v) => u("noise_webgl", v)} />
            <Pair label={tr("Audio")}         value={f.noise_audio}         on={(v) => u("noise_audio", v)} />
            <Pair label={tr("Client rects")}  value={f.noise_client_rects}  on={(v) => u("noise_client_rects", v)} />
            <Pair label={tr("Sensors")}       value={f.noise_sensors}       on={(v) => u("noise_sensors", v)} />
            <Pair label={tr("Fonts")}         value={f.noise_fonts}         on={(v) => u("noise_fonts", v)} />
          </div>

          <PortList
            label={tr("Ports to block")}
            value={f.blocked_ports}
            onChange={(v) => u("blocked_ports", v)}
          />
        </div>

        {/* ----- col 3: privacy + media + notes ----- */}
        <div className="ie-section">
          <div className="ie-section-title">{tr("Privacy")}</div>
          <div className="form-row">
            <CSSelect
              label="WebRTC"
              value={f.webrtc}
              onChange={(v) => u("webrtc", v as WebRtcMode)}
              options={[
                { value: "auto", label: tr("Auto") },
                { value: "tcp_only", label: tr("TCP only") },
                { value: "block", label: tr("Block") },
              ]}
            />
            <CSSelect
              label={tr("Do Not Track")}
              value={f.do_not_track ? "1" : "0"}
              onChange={(v) => u("do_not_track", v === "1")}
              options={[
                { value: "0", label: tr("Off") },
                { value: "1", label: tr("On (send DNT: 1)") },
              ]}
            />
          </div>

          <ControlField label={tr("Geolocation")}>
            {(captionId) => <div className="seg seg-2" role="group" aria-labelledby={captionId}>
              {(["auto", "manual"] as GeoMode[]).map((m) => (
                <button key={m} type="button" className={`seg-btn ${f.geo_mode === m ? "active" : ""}`} aria-pressed={f.geo_mode === m} onClick={() => u("geo_mode", m)}>
                  {m === "auto" ? tr("Auto (from proxy)") : tr("Manual coords")}
                </button>
              ))}
            </div>}
          </ControlField>
          {f.geo_mode === "manual" && (
            <div className="form-row form-row-3">
              <NumField label={tr("Latitude")} value={f.geo_lat} onChange={(v) => u("geo_lat", v)} step={0.0001} />
              <NumField label={tr("Longitude")} value={f.geo_lng} onChange={(v) => u("geo_lng", v)} step={0.0001} />
              <NumField label={tr("Accuracy m")} value={f.geo_accuracy} onChange={(v) => u("geo_accuracy", v)} />
            </div>
          )}

          <div className="ie-section-title" style={{ marginTop: 10 }}>{tr("Media devices")}</div>
          <div className="form-row form-row-3">
            <SelectField label={tr("Mic in")} value={f.media_audio_in} onChange={(v) => u("media_audio_in", v)} options={MEDIA_COUNT_OPTIONS} />
            <SelectField label={tr("Speakers")} value={f.media_audio_out} onChange={(v) => u("media_audio_out", v)} options={MEDIA_COUNT_OPTIONS} />
            <SelectField label={tr("Webcam")} value={f.media_video_in} onChange={(v) => u("media_video_in", v)} options={MEDIA_COUNT_OPTIONS} />
          </div>

          <label>
            <span className="lbl">{tr("Notes")}</span>
            <textarea className="profile-notes-text" rows={2} value={f.notes} onChange={(e) => u("notes", e.target.value)} placeholder={tr("Free-form notes…")} />
          </label>
        </div>
      </div>
      {f.id && <div id={extensionPickerId} hidden={!extensionsOpen}>
        {extensionsOpen && <ExtensionPicker value={f.extensions} onChange={(ids) => u("extensions", ids)} />}
      </div>}
      <div className="ie-foot">
        {f.id && <button
          className="btn-ghost ie-manage-extensions"
          type="button"
          aria-expanded={extensionsOpen}
          aria-controls={extensionPickerId}
          onClick={() => setExtensionsOpen((open) => !open)}
        >{tr("Manage extensions")}</button>}
        <button className="btn-ghost" onClick={onCancel}>{tr("Cancel")}</button>
        <button className="btn-primary" onClick={onSave} disabled={busy || saveError != null} title={saveError ?? undefined}>
          {f.id ? <Save /> : <Plus />} {busy ? tr("Saving…") : f.id ? tr("Save changes") : tr("Create profile")}
        </button>
      </div>
    </fieldset>
  );
}

function ShardMini() {
  return <svg width="12" height="12" viewBox="0 0 12 12"><path d="M6 1L11 6L6 11L1 6Z" fill="currentColor" /></svg>;
}

// ---- shared inputs ----

function ControlField({ label, children }: {
  label: string;
  children: (captionId: string) => ReactNode;
}) {
  const captionId = useId();
  return (
    <div className="control-field">
      <span id={captionId} className="lbl">{label}</span>
      {children(captionId)}
    </div>
  );
}

function NativeSelectField({ label, ...props }: ComponentPropsWithoutRef<"select"> & { label: string }) {
  return (
    <ControlField label={label}>
      {(captionId) => <select {...props} aria-labelledby={captionId} />}
    </ControlField>
  );
}

type FieldProps = {
  label: string;
  value: string;
  onChange?: (v: string) => void;
  type?: string;
  placeholder?: string;
  mono?: boolean;
  error?: string | null;
};
function Field({ label, value, onChange, type = "text", placeholder, mono, error }: FieldProps) {
  const className = [mono ? "mono" : "", error ? "input-invalid" : ""].filter(Boolean).join(" ");
  return (
    <label>
      <span className="lbl">{label}</span>
      <input
        className={className}
        type={type}
        value={value}
        placeholder={placeholder}
        aria-invalid={error ? true : undefined}
        readOnly={!onChange}
        onChange={onChange ? (e) => onChange(e.target.value) : undefined}
      />
      {error && <span className="field-error">{error}</span>}
    </label>
  );
}

function NumField({ label, value, onChange, step }: { label: string; value: number; onChange: (v: number) => void; step?: number }) {
  return (
    <label>
      <span className="lbl">{label}</span>
      <input type="number" step={step ?? 1} value={value} onChange={(e) => onChange(parseFloat(e.target.value) || 0)} />
    </label>
  );
}

function Pair({ label, value, on }: {
  label: string;
  value: NoiseMode;
  on: (v: NoiseMode) => void;
}) {
  const opts: NoiseMode[] = ["real", "auto"];
  return (
    <ControlField label={label}>
      {(captionId) => <div className="tri tri-2" role="group" aria-labelledby={captionId}>
        {opts.map((o) => (
          <button key={o} type="button" className={`tri-btn ${value === o ? "active" : ""}`} aria-pressed={value === o} onClick={() => on(o)}>
            {o === "real" ? tr("Real") : tr("Auto noise")}
          </button>
        ))}
      </div>}
    </ControlField>
  );
}

function PortList({
  label, value, onChange,
}: {
  label: string;
  value: number[];
  onChange: (v: number[]) => void;
}) {
  const [text, setText] = useState("");
  const commit = () => {
    // Accept "3389", "3389, 5900", "3389 5900"; drops non-numeric tokens.
    const toks = text.split(/[\s,]+/).filter(Boolean);
    if (toks.length === 0) return;
    const next = new Set(value);
    for (const t of toks) {
      const n = parseInt(t, 10);
      if (Number.isFinite(n) && n >= 1 && n <= 65535) next.add(n);
    }
    onChange([...next].sort((a, b) => a - b));
    setText("");
  };
  const remove = (p: number) => onChange(value.filter((x) => x !== p));
  return (
    <ControlField label={label}>
      {(captionId) => <div className="port-list">
        {value.map((p) => (
          <span key={p} className="port-chip">
            <span>{p}</span>
            <button type="button" className="port-chip-x" onClick={() => remove(p)} title={tr("Remove")} aria-label={`${tr("Remove")} ${p}`}><X size={14} /></button>
          </span>
        ))}
        <input
          type="text"
          inputMode="numeric"
          className="port-input"
          aria-labelledby={captionId}
          value={text}
          onChange={(e) => setText(e.target.value)}
          onKeyDown={(e) => { if (e.key === "Enter" || e.key === "," || e.key === " ") { e.preventDefault(); commit(); } }}
          onBlur={commit}
          placeholder={value.length === 0 ? tr("e.g. 3389, 5900, 8080") : tr("add port…")}
        />
      </div>}
    </ControlField>
  );
}

type CSOption<T> = { value: T; label: string; detail?: string };

/// Themed select shared by the environment editor fields.
function CSSelect<T extends string | number>({
  label, value, options, onChange, placeholder,
}: {
  label: string;
  value: T;
  options: CSOption<T>[];
  onChange: (v: T) => void;
  placeholder?: string;
}) {
  const menuId = useId();
  const [activeIndex, setActiveIndex] = useState<number | null>(null);
  const triggerRef = useRef<HTMLButtonElement>(null);
  const menuRef = useRef<HTMLDivElement>(null);
  const [anchor, setAnchor] = useState<CSSProperties>({});
  const open = activeIndex !== null;
  const selectedIndex = options.findIndex((option) => option.value === value);
  const current = options[selectedIndex];

  useLayoutEffect(() => {
    if (!open) return;
    const trigger = triggerRef.current;
    if (!trigger) return;
    const place = () => {
      const rect = trigger.getBoundingClientRect();
      const titlebarBottom = document.querySelector(".titlebar")?.getBoundingClientRect().bottom ?? 0;
      const rows = trigger.closest(".rows")?.getBoundingClientRect();
      if (rect.bottom <= titlebarBottom || rect.top >= window.innerHeight ||
          (rows && (rect.right <= rows.left || rect.left >= rows.right))) {
        setActiveIndex(null);
        return;
      }
      const above = Math.max(0, rect.top - titlebarBottom - 8);
      const below = Math.max(0, window.innerHeight - rect.bottom - 8);
      const openUp = below < (menuRef.current?.scrollHeight ?? 280) && above > below;
      const alignRight = window.innerWidth - rect.left < rect.right;
      setAnchor({
        left: alignRight ? undefined : Math.max(8, rect.left),
        right: alignRight ? Math.max(8, window.innerWidth - rect.right) : undefined,
        top: openUp ? undefined : rect.bottom + 4,
        bottom: openUp ? window.innerHeight - rect.top + 4 : undefined,
        minWidth: rect.width,
        maxWidth: alignRight ? rect.right - 8 : window.innerWidth - rect.left - 8,
        maxHeight: Math.min(280, openUp ? above : below),
      });
    };
    const onOutsidePress = (event: PointerEvent) => {
      const target = event.target as Node;
      if (!trigger.contains(target) && !menuRef.current?.contains(target)) setActiveIndex(null);
    };
    const onScroll = (event: Event) => {
      if (!menuRef.current?.contains(event.target as Node)) place();
    };

    place();
    document.addEventListener("pointerdown", onOutsidePress);
    window.addEventListener("resize", place);
    window.addEventListener("scroll", onScroll, true);
    return () => {
      document.removeEventListener("pointerdown", onOutsidePress);
      window.removeEventListener("resize", place);
      window.removeEventListener("scroll", onScroll, true);
    };
  }, [open, options.length]);

  useLayoutEffect(() => {
    if (activeIndex === null) return;
    const menu = menuRef.current;
    const option = menu?.children.item(activeIndex);
    if (!menu || !option) return;
    const menuRect = menu.getBoundingClientRect();
    const optionRect = option.getBoundingClientRect();
    if (optionRect.top < menuRect.top) menu.scrollTop -= menuRect.top - optionRect.top;
    if (optionRect.bottom > menuRect.bottom) menu.scrollTop += optionRect.bottom - menuRect.bottom;
  }, [activeIndex, anchor]);

  const choose = (option: CSOption<T>) => {
    setActiveIndex(null);
    onChange(option.value);
  };

  const onKeyDown = (event: ReactKeyboardEvent<HTMLButtonElement>) => {
    if (event.key === "Tab") {
      setActiveIndex(null);
    } else if (event.key === "Escape" && open) {
      event.preventDefault();
      event.stopPropagation();
      setActiveIndex(null);
    } else if (event.key === "ArrowDown" || event.key === "ArrowUp") {
      event.preventDefault();
      const step = event.key === "ArrowDown" ? 1 : -1;
      setActiveIndex(activeIndex === null
        ? (selectedIndex >= 0 ? selectedIndex : step > 0 ? 0 : options.length - 1)
        : Math.max(0, Math.min(options.length - 1, activeIndex + step)));
    } else if (open && (event.key === "Home" || event.key === "End")) {
      event.preventDefault();
      setActiveIndex(event.key === "Home" ? 0 : options.length - 1);
    } else if (open && (event.key === "Enter" || event.key === " ")) {
      event.preventDefault();
      const option = options[activeIndex];
      if (option) choose(option);
    }
  };

  const valueText = current ? optionText(current) : placeholder ?? "";
  return (
    <ControlField label={label}>
      {(captionId) => (
        <div className={`cs ${open ? "cs-open" : ""}`}>
          <button
            ref={triggerRef}
            type="button"
            className="cs-trigger"
            role="combobox"
            aria-labelledby={captionId}
            aria-expanded={open}
            aria-controls={open ? menuId : undefined}
            aria-activedescendant={activeIndex === null ? undefined : `${menuId}-${activeIndex}`}
            disabled={options.length === 0}
            onClick={() => setActiveIndex(open ? null : Math.max(0, selectedIndex))}
            onKeyDown={onKeyDown}
            onBlur={(event) => { if (event.relatedTarget) setActiveIndex(null); }}
            title={valueText}
          >
            <span className="cs-value">{valueText}</span>
            <span className="cs-caret" aria-hidden>▾</span>
          </button>
          {open && createPortal(
            <div ref={menuRef} id={menuId} className="cs-menu" role="listbox" aria-labelledby={captionId} style={anchor}>
              {options.map((option, index) => (
                <div
                  key={String(option.value)}
                  id={`${menuId}-${index}`}
                  role="option"
                  aria-selected={option.value === value}
                  data-highlighted={index === activeIndex || undefined}
                  className={`cs-opt ${option.value === value ? "active" : ""}`}
                  title={optionText(option)}
                  onMouseDown={(event) => event.preventDefault()}
                  onClick={() => choose(option)}
                >
                  <span className="cs-opt-label">{option.label}</span>
                  {option.detail && <span className="cs-opt-detail">{option.detail}</span>}
                </div>
              ))}
            </div>,
            document.body,
          )}
        </div>
      )}
    </ControlField>
  );
}

function SelectField<T extends string | number>({
  label, value, onChange, options, format,
}: {
  label: string;
  value: T;
  onChange: (v: T) => void;
  options: readonly T[];
  format?: (v: T) => string;
}) {
  const opts: CSOption<T>[] = options.map((option) => ({
    value: option,
    label: format ? format(option) : String(option),
  }));
  return <CSSelect label={label} value={value} options={opts} onChange={onChange} />;
}

function Metric({ label, value, accent, running }: { label: string; value: string; accent?: boolean; running?: boolean }) {
  return (
    <div className={`metric ${accent ? "metric-accent" : ""}`}>
      <dt className="m-k">{label}</dt>
      <dd className={`m-v ${running ? "m-v-running" : ""}`}>{value}</dd>
    </div>
  );
}

// ---- Proxies ----

type ProxyTestSnapshot = {
  first_seen: string;
  last_seen: string;
  ip: string;
  country_code: string;
  country: string;
  region: string;
  city: string;
  isp: string;
  timezone: string;
  latitude: number | null;
  longitude: number | null;
  tcp_ms: number | null;
  tcp_error: string | null;
  udp_ms: number | null;
  udp_error: string | null;
  provider: string;
};

type ProxyBatchTestResult = {
  index: number;
  snapshot: ProxyTestSnapshot | null;
  error: string | null;
};

function proxyTestFailureReason(snapshot: ProxyTestSnapshot): string | null {
  if (snapshot.tcp_ms == null) return tr("Proxy TCP test failed");
  if (!snapshot.ip.trim()) return tr("Proxy test did not return an exit IP");
  return null;
}

function measuredProxyExit(proxy: CatalogProxy): ProxyTestSnapshot | null {
  const snapshot = proxy.latest_test;
  return snapshot?.ip.trim() ? snapshot : null;
}

function proxyResultLabel(proxy: CatalogProxy) {
  if (!proxy.latest_test) return tr("Awaiting proxy test");
  return tr("Proxy test failed");
}

function proxyTestIsActive(snapshot: ProxyTestSnapshot): boolean {
  return proxyTestFailureReason(snapshot) == null;
}

/// Dispatch one command per proxy so completed rows can render immediately.
/// The backend's shared semaphore still limits all manual tests to five in
/// flight, including single-row tests started elsewhere in the UI.
async function testProxiesIncrementally(
  entries: ProxyEntry[],
  test: (entry: ProxyEntry) => Promise<ProxyTestSnapshot>,
  onResult: (result: ProxyBatchTestResult) => void,
): Promise<ProxyBatchTestResult[]> {
  return Promise.all(entries.map(async (entry, index) => {
    let result: ProxyBatchTestResult;
    try {
      result = { index, snapshot: await test(entry), error: null };
    } catch (error) {
      result = { index, snapshot: null, error: String(error) };
    }
    onResult(result);
    return result;
  }));
}

function ProxiesView() {
  const [proxies, setProxies] = useState<CatalogProxy[]>([]);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [loading, setLoading] = useState(true);
  const [editing, setEditing] = useState<ProxyEntry | null>(null);
  const [bulkOpen, setBulkOpen] = useState(false);
  const [busy, setBusy] = useState<Record<string, boolean>>({});
  const batchRunning = useRef(false);
  const [testProgress, setTestProgress] = useState<{ done: number; total: number } | null>(null);
  const [infoFor, setInfoFor] = useState<{ id: string; anchor: { x: number; y: number } } | null>(null);
  const infoProxy = infoFor && proxies.find((p) => p.id === infoFor.id);
  const [proxySel, setProxySel] = useState<Set<string>>(new Set());
  const [renaming, setRenaming] = useState<{ id: string; draft: string } | null>(null);
  const [profiles, setProfiles] = useState<ProfileMeta[]>([]);
  const [lockedProxyIds, setLockedProxyIds] = useState<Set<string>>(new Set());
  const [search, setSearch] = useState("");
  const sort = useListSort();
  const ctx = useContextMenu();

  // Match connection metadata and measured exit information; the saved
  // country tag is not a measurement and never drives the location filter.
  const filteredProxies = useMemo(() => {
    const q = search.trim().toLowerCase();
    if (!q) return proxies;
    return proxies.filter((p) => {
      const exit = measuredProxyExit(p);
      return [p.name, p.host, String(p.port), p.notes, p.username, exit?.ip,
        exit?.country_code, exit?.country, exit?.region, exit?.city, exit?.isp]
        .some((part) => part?.toLowerCase().includes(q));
    });
  }, [proxies, search]);

  const selectedHasLockedProxy = [...proxySel].some((id) => lockedProxyIds.has(id));

  // If a browser starts while a proxy editor or inline rename is open, close
  // the stale editor immediately. The backend lock remains authoritative
  // during the two-second process polling interval.
  useEffect(() => {
    if (editing && lockedProxyIds.has(editing.id)) setEditing(null);
    if (renaming && lockedProxyIds.has(renaming.id)) setRenaming(null);
  }, [lockedProxyIds, editing, renaming]);

  const commitRename = async () => {
    if (!renaming) return;
    const entry = proxies.find((p) => p.id === renaming.id);
    if (!entry) { setRenaming(null); return; }
    if (lockedProxyIds.has(entry.id)) {
      setRenaming(null);
      toast.err(tr("Stop the running browser using this proxy before renaming it"));
      return;
    }
    const newName = renaming.draft;
    if (newName === entry.name) { setRenaming(null); return; }
    const error = displayNameError(newName, entry.name, true);
    if (error) { toast.err(error); return; }
    try {
      const request: ProxySaveRequest = {
        id: entry.id,
        name: newName,
        kind: entry.kind,
        host: entry.host,
        port: entry.port,
        country: entry.country,
        notes: entry.notes,
        credentials: { mode: "keep" },
      };
      await invoke("proxy_save", { entry: request });
      setRenaming(null);
      reload();
    } catch (e) { toast.err(String(e)); }
  };

  const listRequest = useRef(0);
  const reload = async () => {
    const request = ++listRequest.current;
    try {
      const [entries, boundProfiles] = await Promise.all([
        invoke<CatalogProxy[]>("proxy_list"),
        invoke<ProfileMeta[]>("profile_list"),
      ]);
      if (request !== listRequest.current) return;
      setProxies(entries);
      setProfiles(boundProfiles);
      setLoadError(null);
    } catch (e) { if (request === listRequest.current) setLoadError(String(e)); }
    finally { if (request === listRequest.current) setLoading(false); }
  };
  useEffect(() => { reload(); }, []);
  // Pick up proxies/profiles added via the automation API or MCP live.
  useStoreChanged(reload);
  useEffect(() => {
    let cancelled = false;
    const tick = async () => {
      try {
        const locked = await invoke<string[]>("proxy_active_ids");
        if (!cancelled) setLockedProxyIds(new Set(locked));
      } catch {}
    };
    tick();
    const handle = setInterval(tick, 2000);
    return () => { cancelled = true; clearInterval(handle); };
  }, []);

  // proxy_id → bound-profile count (O(n) tally; n is small).
  const profileCountByProxy = useMemo(() => {
    const out: Record<string, number> = {};
    for (const p of profiles) {
      if (p.proxy_id) out[p.proxy_id] = (out[p.proxy_id] ?? 0) + 1;
    }
    return out;
  }, [profiles]);

  const fullTest = async (p: ProxyEntry) => {
    if (busy[p.id]) return;
    setBusy((s) => ({ ...s, [p.id]: true }));
    try {
      await invoke<ProxyTestSnapshot>("proxy_full_test", { id: p.id });
      await reload();
    } catch (e) {
      toast.err(`${p.name || p.host}: ${e}`);
    } finally {
      setBusy((s) => ({ ...s, [p.id]: false }));
    }
  };

  const remove = async (id: string) => {
    if (lockedProxyIds.has(id)) {
      toast.err(tr("Stop the running browser using this proxy before deleting it"));
      return;
    }
    if ((await confirmModal({ title: tr("Delete proxy"), message: tr("Delete this proxy?"), danger: true })) !== true) return;
    try { await invoke("proxy_delete", { id }); reload(); toast.ok(tr("Proxy deleted")); }
    catch (e) { toast.err(String(e)); }
  };

  // Each proxy reports independently while the backend keeps at most five
  // tests in flight. A slow timeout no longer withholds completed row results.
  const bulkTest = async (all: boolean) => {
    if (batchRunning.current) return;
    batchRunning.current = true;
    let targets: CatalogProxy[];
    try {
      const entries = await invoke<CatalogProxy[]>("proxy_list");
      targets = all ? entries : entries.filter((proxy) => proxySel.has(proxy.id));
    } catch (error) {
      toast.err(tr("Bulk test failed: {0}", tr(String(error))));
      batchRunning.current = false;
      return;
    }
    if (!targets.length) {
      batchRunning.current = false;
      return;
    }
    setTestProgress({ done: 0, total: targets.length });
    toast.info(tr("Testing {0} prox{1}…", targets.length, targets.length === 1 ? "y" : "ies"));
    setBusy((state) => {
      const next = { ...state };
      for (const target of targets) next[target.id] = true;
      return next;
    });
    try {
      const results = await testProxiesIncrementally(targets, (entry) =>
        invoke<ProxyTestSnapshot>("proxy_full_test", { id: entry.id }), (result) => {
        setTestProgress((progress) => progress ? { ...progress, done: progress.done + 1 } : null);
        const target = targets[result.index];
        if (!target) return;
        setBusy((state) => ({ ...state, [target.id]: false }));
      });
      let passed = 0;
      let failed = 0;
      let incomplete = 0;
      for (const result of results) {
        if (!result.snapshot) {
          incomplete += 1;
          continue;
        }
        if (proxyTestIsActive(result.snapshot)) passed += 1;
        else failed += 1;
      }
      await reload();
      const summary = tr("Bulk test done: {0} passed, {1} failed, {2} incomplete", passed, failed, incomplete);
      if (failed === 0 && incomplete === 0) toast.ok(summary);
      else toast.info(summary);
    } catch (e) {
      toast.err(tr("Bulk test failed: {0}", tr(String(e))));
    } finally {
      batchRunning.current = false;
      setTestProgress(null);
      setBusy((state) => {
        const next = { ...state };
        for (const target of targets) next[target.id] = false;
        return next;
      });
    }
  };

  const bulkDelete = async () => {
    const ids = [...proxySel];
    if (ids.length === 0) return;
    const lockedIds = ids.filter((id) => lockedProxyIds.has(id));
    if (lockedIds.length > 0) {
      toast.err(tr("Stop browsers using the {0} selected locked prox{1} before deleting", lockedIds.length, lockedIds.length === 1 ? "y" : "ies"));
      return;
    }
    if ((await confirmModal({ title: tr("Delete proxies"), message: tr("Delete {0} prox{1}?", ids.length, ids.length === 1 ? "y" : "ies"), danger: true })) !== true) return;
    const deleted = new Set<string>();
    for (const id of ids) {
      try {
        await invoke("proxy_delete", { id });
        deleted.add(id);
      } catch (e) {
        const proxy = proxies.find((entry) => entry.id === id);
        toast.err(tr("Could not delete proxy {0}: {1}", proxy?.name || id, tr(String(e))));
      }
    }
    setProxySel((current) => new Set([...current].filter((id) => !deleted.has(id))));
    reload();
    const failed = ids.length - deleted.size;
    if (failed) toast.err(tr("Deleted {0} proxies; {1} could not be deleted", deleted.size, failed));
    else toast.ok(tr("Deleted {0} proxies", deleted.size));
  };

  // Use the bulk-import format to preserve the country tag.
  const copySelectedProxies = () => {
    const targets = proxies.filter((p) => proxySel.has(p.id));
    if (targets.length === 0) return;
    const lines = targets.map((p) => {
      const auth = p.username || p.password ? `${p.username ?? ""}:${p.password ?? ""}@` : "";
      const base = `${p.kind}://${auth}${p.host}:${p.port}`;
      const tag = p.country ? `  # country=${p.country}` : "";
      return base + tag;
    });
    const text = lines.join("\n");
    clip.write(text).then(
      () => toast.ok(tr("Copied {0} to clipboard", targets.length)),
      (e) => toast.err(tr("Copy failed: ") + String(e)),
    );
  };

  // Import from clipboard (one proxy per line).
  const bulkImportClipboard = async () => {
    try {
      const text = await clip.read();
      if (!text.trim()) { toast.err(tr("Clipboard is empty")); return; }
      const n = await invoke<number>("proxy_bulk_import", { text, kind: "socks5" });
      reload();
      toast.ok(tr("Imported {0} prox{1}", n, n === 1 ? "y" : "ies"));
    } catch (e) { toast.err(tr("Import failed: ") + String(e)); }
  };

  const handleProxyDragEnd = async (event: DragEndEvent) => {
    const drop = listDrop(event, filteredProxies, "proxy");
    if (!drop) return;
    setProxies(moveByAnchor(proxies, drop.id, drop.anchorId, drop.placement));
    try {
      await invoke("proxy_move_order", drop);
    } catch (error) {
      await reload();
      toast.err(tr("Could not save proxy order: {0}", String(error)));
    }
  };

  const testAllLabel = testProgress
    ? tr("Proxies tested {0}/{1}", testProgress.done, testProgress.total)
    : tr("Test all proxies");

  return (
    <DndContext
      {...sort}
      onDragEnd={handleProxyDragEnd}
    >
    <section className="page">
      <PageToolbar title={tr("Proxies")} search={{ value: search, onChange: setSearch }}>
        <div className="proxy-test-all">
          <button
            type="button"
            className="btn-ghost"
            onClick={() => void bulkTest(true)}
            disabled={loading || !proxies.length || testProgress !== null}
            aria-label={testAllLabel}
            aria-busy={testProgress !== null}
          >{testProgress ? <Icon.Loader size={16} className="status-spinner" /> : <Icon.Refresh size={16} />}</button>
          <span className="proxy-test-all-tooltip" aria-hidden="true">{testAllLabel}</span>
        </div>
        <span className="sr-only" role="status">{testProgress ? testAllLabel : ""}</span>
        <button className="btn-ghost" onClick={bulkImportClipboard} title={tr("Import proxies from the clipboard")}><Icon.Download size={16} /> {tr("Import")}</button>
        <button className="btn-primary" onClick={() => setBulkOpen(true)}><Plus /> {tr("New proxy")}</button>
      </PageToolbar>
      <SelectionBar count={proxySel.size}>
        <button className="btn-ghost btn-sm" onClick={() => void bulkTest(false)} disabled={testProgress !== null}><Icon.Refresh size={16} /> {tr("Test")}</button>
        <button className="btn-ghost btn-sm" onClick={copySelectedProxies}><Copy size={16} /> {tr("Copy selected proxies")}</button>
        <button
          className="btn-ghost btn-sm danger"
          onClick={bulkDelete}
          disabled={selectedHasLockedProxy}
          title={selectedHasLockedProxy ? tr("Stop browsers using selected proxies before deleting") : tr("Delete selected proxies")}
        ><Icon.Trash size={16} /> {tr("Delete")}</button>
      </SelectionBar>
      {loadError !== null && <ListState kind="error" text={tr("Unable to load proxies: {0}", loadError)} />}
      <div className="rows proxy-rows">
        <div className="rows-head p-cols">
          <div className="sort-head" title={tr("Drag rows to reorder")}><Icon.Grip size={16} /></div>
          <div>
            <input
              type="checkbox"
              title={tr("Select all matching rows")}
              checked={filteredProxies.length > 0 && filteredProxies.every((p) => proxySel.has(p.id))}
              ref={(el) => {
                if (!el) return;
                const any = filteredProxies.some((p) => proxySel.has(p.id));
                const all = filteredProxies.every((p) => proxySel.has(p.id));
                el.indeterminate = any && !all;
              }}
              onChange={(e) => {
                setProxySel((prev) => {
                  const next = new Set(prev);
                  if (e.target.checked) {
                    for (const p of filteredProxies) next.add(p.id);
                  } else {
                    for (const p of filteredProxies) next.delete(p.id);
                  }
                  return next;
                });
              }}
            />
          </div>
          <div>{tr("Name")}</div><div>{tr("Type")}</div><div>{tr("Host:Port")}</div><div>{tr("Exit location")}</div><div>{tr("Profiles")}</div><div>{tr("Test result")}</div><div className="head-actions">{tr("Actions")}</div>
        </div>
        <SortableContext items={filteredProxies.map((proxy) => proxy.id)} strategy={verticalListSortingStrategy}>
        {filteredProxies.map((p) => {
          const r = p.latest_test;
          const testFailure = r ? proxyTestFailureReason(r) : null;
          const isActive = !!r && testFailure == null;
          const isBusy = !!busy[p.id];
          const exit = measuredProxyExit(p);
          const cc = exit?.country_code.trim().toUpperCase() || "";
          const isSel = proxySel.has(p.id);
          const isLocked = lockedProxyIds.has(p.id);
          return (
            <SortableRow
              key={p.id}
              id={p.id}
              kind="proxy"
              className="row-wrap"
              rowClassName="row p-cols proxy-data-row"
              disabledReason={isLocked ? tr("Stop the browser using this proxy before reordering") : search.trim() ? tr("Clear search to reorder proxies") : renaming?.id === p.id ? tr("Finish renaming before reordering") : undefined}
              onContextMenu={(e) =>
                ctx.open(e, [
                  { label: tr("Test (TCP/UDP/geo)"), onClick: () => fullTest(p), disabled: isBusy },
                  { label: tr("View details"), onClick: () => setInfoFor({ id: p.id, anchor: { x: e.clientX, y: e.clientY } }) },
                  {
                    label: tr("Edit"),
                    onClick: () => setEditing(p),
                    disabled: isLocked,
                    title: isLocked ? tr("Stop the browser using this proxy before editing") : tr("Edit proxy"),
                  },
                  { sep: true, label: "", onClick: () => {} },
                  {
                    label: tr("Delete"),
                    onClick: () => remove(p.id),
                    danger: true,
                    disabled: isLocked,
                    title: isLocked ? tr("Stop the browser using this proxy before deleting") : tr("Delete proxy"),
                  },
                ])
              }
            >
                <div>
                  <input
                    type="checkbox"
                    checked={isSel}
                    onChange={() => {
                      setProxySel((s) => {
                        const n = new Set(s);
                        if (n.has(p.id)) n.delete(p.id); else n.add(p.id);
                        return n;
                      });
                    }}
                  />
                </div>
                <div className="cell-name">
                  {renaming?.id === p.id ? (
                    <input
                      autoFocus
                      className="inline-rename"
                      value={renaming.draft}
                      onChange={(e) => setRenaming({ id: p.id, draft: e.target.value })}
                      onBlur={commitRename}
                      onKeyDown={(e) => {
                        if (e.key === "Enter") commitRename();
                        else if (e.key === "Escape") setRenaming(null);
                      }}
                    />
                  ) : (
                    <span
                      className={isLocked ? "cell-locked" : "cell-click"}
                      onClick={isLocked ? undefined : () => setRenaming({ id: p.id, draft: p.name })}
                      title={isLocked ? tr("Stop the browser using this proxy before renaming") : tr("Click to rename")}
                    >
                      {p.name || "—"}
                    </span>
                  )}
                </div>
                <div><span className={`badge badge-${p.kind}`}>{p.kind}</span></div>
                <div className="cell-hostport">
                  <span
                    className={`mono ${isLocked ? "cell-locked" : "cell-click"}`}
                    onClick={isLocked ? undefined : () => setEditing(p)}
                    title={isLocked ? tr("Stop the browser using this proxy before editing") : tr("Edit proxy")}
                  >
                    {p.host}:{p.port}
                  </span>
                </div>
                <div className="proxy-location">
                  {cc ? (
                    <span className="proxy-country">
                      <CountryFlag cc={cc} />
                      <span className="flag">{cc}</span>
                    </span>
                  ) : <span className="muted">{exit?.country.trim() || tr("unknown")}</span>}
                  {exit?.city.trim() && <ProxyLocationDetail city={exit.city} />}
                </div>
                <div>
                  <span className="profile-count" title={tr("{0} profile(s) bound to this proxy", profileCountByProxy[p.id] ?? 0)}>
                    {profileCountByProxy[p.id] ?? 0}
                  </span>
                </div>
                <div className="proxy-test-cell">
                  {!r && !isBusy && <span className="muted small">{tr("Awaiting proxy test")}</span>}
                  {isBusy && <span className="muted small">{tr("testing…")}</span>}
                  {r && !isBusy && (
                    <div className="proxy-test">
                      <span
                        className={`status-pill ${isActive ? "status-active" : "status-failed status-unavailable"}`}
                        title={[r.tcp_ms == null ? null : `TCP ${r.tcp_ms} ms`, testFailure].filter(Boolean).join(" · ")}
                      >
                        {isActive ? tr("Active") : tr("Failed")}
                      </span>
                      {/* UDP remains a proxy capability used by WebRTC policy
                          and diagnostics. QUIC is disabled independently for
                          every launcher-managed browser. */}
                      {r.udp_ms != null && p.kind === "socks5" && (
                        <button
                          type="button"
                          className="status-pill status-udp status-link"
                          title={tr("UDP relay works ({0} ms) — QUIC remains disabled by launcher policy. Click for docs.", r.udp_ms)}
                          onClick={() => { openUrl(UDP_DOCS_URL).catch(() => {}); }}
                        >
                          UDP
                        </button>
                      )}
                      {r.udp_ms == null && p.kind === "socks5" && (
                        <button
                          type="button"
                          className="status-pill status-no-udp status-unavailable status-link"
                          title={tr("No UDP support — WebRTC cannot use a proxied UDP relay; QUIC remains disabled. Click for docs.")}
                          onClick={() => { openUrl(UDP_DOCS_URL).catch(() => {}); }}
                        >
                          UDP
                        </button>
                      )}
                      {p.kind !== "socks5" && <span className="status-pill" title={tr("UDP is only tested for SOCKS5")}>{tr("UDP not applicable")}</span>}
                      {r.ip ? (
                        <span className="test-ip mono small" title={r.isp}>{r.ip}</span>
                      ) : (
                        <span className="proxy-exit-failure muted small">
                          {r.tcp_ms != null && <span>TCP {r.tcp_ms} ms</span>}
                          <span>{tr("Proxy test did not return an exit IP")}</span>
                        </span>
                      )}
                    </div>
                  )}
                </div>
                <div className="row-actions">
                  <button
                    className="icon-btn"
                    onClick={(e) => setInfoFor({ id: p.id, anchor: { x: e.clientX, y: e.clientY } })}
                    title={tr("Details + history")}
                  ><Icon.Info size={16} /></button>
                  <button className="icon-btn" onClick={() => fullTest(p)} disabled={isBusy} aria-busy={isBusy} title={isBusy ? tr("Testing…") : tr("Test TCP + UDP + geo")}>
                    {isBusy ? <Icon.Loader size={16} className="status-spinner" /> : <Icon.Refresh size={16} />}
                  </button>
                  <button
                    className="icon-btn"
                    onClick={() => setEditing(p)}
                    disabled={isLocked}
                    title={isLocked ? tr("Stop the browser using this proxy before editing") : tr("Edit")}
                  ><Icon.Edit size={16} /></button>
                  <button
                    className="icon-btn danger"
                    onClick={() => remove(p.id)}
                    disabled={isLocked}
                    title={isLocked ? tr("Stop the browser using this proxy before deleting") : tr("Delete")}
                  ><Icon.Trash size={16} /></button>
                </div>
            </SortableRow>
          );
        })}
        </SortableContext>
        {filteredProxies.length === 0 && loadError === null && (loading
          ? <ListState kind="loading" text={tr("Loading…")} />
          : <ListState kind="empty" text={tr(search.trim() ? "No matching proxies" : "No proxies yet")} />)}
      </div>
      {editing && <ProxyEditor initial={editing} onClose={() => { setEditing(null); reload(); }} />}
      {bulkOpen && <ProxyBulkImporter onClose={() => { setBulkOpen(false); reload(); }} />}
      {infoFor && infoProxy && (
        <ProxyInfoPopover
          proxy={infoProxy}
          anchor={infoFor.anchor}
          onClose={() => setInfoFor(null)}
        />
      )}
      {ctx.node}
    </section>
    <ListSortOverlay />
    </DndContext>
  );
}

/// Proxy detail popover: latest IP/geo + UDP + IP-change history.
function ProxyInfoPopover({
  proxy, anchor, onClose,
}: {
  proxy: CatalogProxy;
  anchor: { x: number; y: number };
  onClose: () => void;
}) {
  const latest = proxy.latest_test;
  const exit = measuredProxyExit(proxy);
  const [history, setHistory] = useState<ProxyTestSnapshot[]>([]);
  useEffect(() => {
    let cancelled = false;
    invoke<ProxyTestSnapshot[]>("proxy_history", { id: proxy.id })
      .then((h) => { if (!cancelled) setHistory([...h].reverse()); })
      .catch((e) => { if (!cancelled) toast.err(String(e)); });
    return () => { cancelled = true; };
  }, [proxy.id, latest?.last_seen]);
  useEffect(() => {
    const onDoc = (e: MouseEvent) => {
      const t = e.target as HTMLElement;
      if (!t.closest(".proxy-popover")) onClose();
    };
    window.addEventListener("mousedown", onDoc);
    return () => window.removeEventListener("mousedown", onDoc);
  }, [onClose]);

  // Clamp inside viewport to avoid clipping at the right edge.
  const left = Math.min(anchor.x, window.innerWidth - 360);
  const top = Math.min(anchor.y + 8, window.innerHeight - 320);
  return (
    <div className="proxy-popover" style={{ left, top }} onClick={(e) => e.stopPropagation()}>
      <div className="popover-section">
        {latest ? (
          <>
            {exit && (
              <>
                <div className="pop-row">
                  <span className="pop-ico"><Icon.Globe size={16} /></span>
                  <span className="mono">{exit.ip}</span>
                </div>
                <div className="pop-row">
                  <span className="pop-ico">{exit.country_code ? <CountryFlag cc={exit.country_code} height={14} /> : <Icon.Globe size={16} />}</span>
                  <span>{[exit.region, exit.city].filter(Boolean).join(", ") || exit.country || tr("unknown")}</span>
                </div>
              </>
            )}
            {exit?.timezone && (
              <div className="pop-row">
                <span className="pop-ico"><Icon.Clock size={16} /></span>
                <span>{exit.timezone}</span>
              </div>
            )}
            {exit?.isp && (
              <div className="pop-row">
                <span className="pop-ico"><Icon.Building size={16} /></span>
                <span className="muted small">{exit.isp}</span>
              </div>
            )}
            <div className="pop-row pop-row-split">
              <span className={`pop-pill ${latest.tcp_ms != null ? "ok" : "err"}`} title={latest.tcp_error ? tr(latest.tcp_error) : undefined}>
                TCP {latest.tcp_ms != null ? `${latest.tcp_ms} ms` : "✗"}
              </span>
              {proxy.kind === "socks5" ? (
                <span
                  className={`pop-pill ${latest.udp_ms != null ? "ok" : "err"}`}
                  title={latest.udp_error ? tr(latest.udp_error) : undefined}
                >
                  UDP {latest.udp_ms != null ? `${latest.udp_ms} ms` : "✗"}
                </span>
              ) : <span className="pop-pill">{tr("UDP not applicable")}</span>}
            </div>
            {!latest.ip && <div className="pop-row">{tr("Proxy test did not return an exit IP")}</div>}
          </>
        ) : (
          <div className="muted small">{tr("Not tested yet — click ↻ on the row.")}</div>
        )}
      </div>
      <div className="popover-divider">{tr("IP HISTORY")}</div>
      <div className="popover-history">
        {history.length === 0 && <div className="muted small" style={{ padding: "10px 0" }}>{tr("No history yet")}</div>}
        {history.map((s, i) => (
          <div key={`${s.ip}-${s.first_seen}-${i}`} className="history-item">
            <div className="hi-head">
              <span className="mono">{s.ip || "—"}</span>
              {s.country_code && (
                <>
                  <CountryFlag cc={s.country_code} />
                  <span className="flag">{s.country_code}</span>
                </>
              )}
              {s.city && <span className="muted small">{s.city}</span>}
            </div>
            <div className="hi-meta muted small">
              {fmtTs(s.first_seen)}
              {s.first_seen !== s.last_seen && <> → {fmtTs(s.last_seen)}</>}
              {s.udp_ms != null && <> · UDP ✓</>}
              {s.udp_error && <> · UDP ✗</>}
            </div>
          </div>
        ))}
      </div>
    </div>
  );
}

const countryFlagCodes = new Set(flagCodes.split(" "));

function CountryFlag({ cc, height = 15 }: { cc: string; height?: number }) {
  const code = cc.toLowerCase();
  if (!countryFlagCodes.has(code)) return null;
  return <img className="flag-rect" src={`${import.meta.env.BASE_URL}icons/flags/${code}.svg`} width={Math.round(height * 4 / 3)} height={height} alt="" />;
}

/// Format stored Unix timestamps in the launcher's locale and local time zone.
function fmtTs(stamp: string): string {
  if (!stamp.startsWith("@")) return stamp;
  const n = parseInt(stamp.slice(1), 10);
  if (!Number.isFinite(n)) return stamp;
  const d = new Date(n * 1000);
  return d.toLocaleString("zh-CN", { month: "short", day: "numeric", hour: "2-digit", minute: "2-digit" });
}

type BulkRowState = {
  entry: ProxyEntry;
  selected: boolean;
  status: "idle" | "testing" | "ok" | "fail" | "incomplete";
  tcp_ms?: number | null;
  udp_ms?: number | null;
  country?: string;
  error?: string;
};

type ProxyBulkParseIssue = {
  line: number;
  reason: string;
};

type ProxyBulkParsePreview = {
  session: string;
  entries: ProxyEntry[];
  invalid: ProxyBulkParseIssue[];
  duplicate_lines: number;
  existing_duplicates: number;
};

/// Two-step bulk import: paste → validate/dedup preview → optional test → save selected.
function ProxyBulkImporter({ onClose }: { onClose: () => void }) {
  const [text, setText] = useState("");
  const [kind, setKind] = useState<ProxyEntry["kind"]>("socks5");
  const [rows, setRows] = useState<BulkRowState[]>([]);
  const [previewSession, setPreviewSession] = useState<string | null>(null);
  const previewRequest = useRef(0);
  const [parsing, setParsing] = useState(false);
  const [busy, setBusy] = useState(false);
  const [parseIssues, setParseIssues] = useState<ProxyBulkParseIssue[]>([]);
  const [skipped, setSkipped] = useState({ duplicateLines: 0, existingDuplicates: 0 });

  useEffect(() => () => { previewRequest.current += 1; }, []);
  useEffect(() => {
    if (!previewSession) return;
    return () => { void invoke("proxy_preview_close", { session: previewSession }).catch(() => {}); };
  }, [previewSession]);

  const parse = async () => {
    if (!text.trim()) { toast.err(tr("Nothing to parse")); return; }
    setParsing(true);
    const request = ++previewRequest.current;
    try {
      const preview = await invoke<ProxyBulkParsePreview>("proxy_bulk_parse", { text, kind });
      if (request !== previewRequest.current) {
        void invoke("proxy_preview_close", { session: preview.session }).catch(() => {});
        return;
      }
      setParseIssues(preview.invalid);
      setSkipped({
        duplicateLines: preview.duplicate_lines,
        existingDuplicates: preview.existing_duplicates,
      });
      if (preview.invalid.length > 0) {
        toast.err(tr("Fix {0} invalid proxy line{1}", preview.invalid.length, preview.invalid.length === 1 ? "" : "s"));
        return;
      }
      const duplicateCount = preview.duplicate_lines + preview.existing_duplicates;
      if (preview.entries.length === 0) {
        toast.info(duplicateCount > 0 ? tr("No new proxies: every valid line is a duplicate") : tr("No valid proxy lines found"));
        return;
      }
      setPreviewSession(preview.session);
      setRows(preview.entries.map((entry) => ({ entry, selected: true, status: "idle" })));
      if (duplicateCount > 0) {
        toast.info(tr("Skipped {0} duplicate proxy line{1}", duplicateCount, duplicateCount === 1 ? "" : "s"));
      }
    } catch (e) {
      if (request === previewRequest.current) toast.err(String(e));
    } finally {
      if (request === previewRequest.current) setParsing(false);
    }
  };

  const testOne = async (idx: number) => {
    setRows((rs) => rs.map((r, i) => i === idx ? { ...r, status: "testing" } : r));
    const entry = rows[idx]?.entry;
    if (!entry || !previewSession) return;
    try {
      const snap = await invoke<ProxyTestSnapshot>("proxy_preview_test", { session: previewSession, id: entry.id });
      const failure = proxyTestFailureReason(snap);
      setRows((rs) => rs.map((r, i) =>
        i === idx
          ? {
              ...r,
              status: failure == null ? "ok" : "fail",
              tcp_ms: snap.tcp_ms,
              udp_ms: snap.udp_ms,
              country: snap.country_code || r.country,
              error: failure ?? undefined,
            }
          : r,
      ));
    } catch (e) {
      setRows((rs) => rs.map((r, i) => i === idx ? { ...r, status: "incomplete", error: String(e) } : r));
    }
  };

  const testAll = async () => {
    if (rows.length === 0 || !previewSession) return;
    setBusy(true);
    setRows((current) => current.map((row) => ({ ...row, status: "testing", error: undefined })));
    try {
      await testProxiesIncrementally(rows.map((row) => row.entry), (entry) =>
        invoke<ProxyTestSnapshot>("proxy_preview_test", { session: previewSession, id: entry.id }), (result) => {
        setRows((current) => current.map((row, index) => {
          if (index !== result.index) return row;
          const snap = result.snapshot;
          if (!snap) {
            return {
              ...row,
              status: "incomplete",
              error: result.error ?? tr("Proxy test failed"),
            };
          }
          const failure = proxyTestFailureReason(snap);
          return {
            ...row,
            status: failure == null ? "ok" : "fail",
            tcp_ms: snap.tcp_ms,
            udp_ms: snap.udp_ms,
            country: snap.country_code || row.country,
            error: failure ?? result.error ?? undefined,
          };
        }));
      });
    } catch (e) {
      setRows((current) => current.map((row) => row.status === "testing"
        ? { ...row, status: "incomplete", error: String(e) }
        : row));
    } finally {
      setBusy(false);
    }
  };

  const saveSelected = async () => {
    const entries = rows.filter((r) => r.selected).map((r) => r.entry);
    if (entries.length === 0 || !previewSession) { toast.err(tr("Nothing selected")); return; }
    setBusy(true);
    try {
      const n = await invoke<number>("proxy_bulk_save", { entries, session: previewSession });
      const skippedOnSave = entries.length - n;
      if (skippedOnSave > 0) {
        toast.info(tr("Imported {0}; skipped {1} duplicate{2}", n, skippedOnSave, skippedOnSave === 1 ? "" : "s"));
      } else {
        toast.ok(tr("Imported {0} prox{1}", n, n === 1 ? "y" : "ies"));
      }
      onClose();
    } catch (e) { toast.err(String(e)); }
    finally { setBusy(false); }
  };

  const allSel = rows.length > 0 && rows.every((r) => r.selected);
  const selCount = rows.filter((r) => r.selected).length;
  const skippedCount = skipped.duplicateLines + skipped.existingDuplicates;

  return (
    <DialogBackdrop onClose={onClose} dismissOnBackdrop={false}>
      <div className="dialog dialog-wide">
        <header className="dialog-head">
          <h2>{tr("Bulk import proxies")}</h2>
          <button className="icon-btn" onClick={onClose} aria-label={tr("Close")} title={tr("Close")}><X /></button>
        </header>
        <div className="dialog-body">
          {rows.length === 0 ? (
            <>
              <NativeSelectField label={tr("Default type (used when a line has no scheme)")} value={kind} onChange={(e) => setKind(e.target.value as ProxyEntry["kind"])}>
                  <option value="socks5">SOCKS5</option>
                  <option value="http">HTTP</option>
                  <option value="https">HTTPS</option>
              </NativeSelectField>
              <label>
                <span className="lbl">{tr("Paste one proxy per line")}</span>
                <textarea
                  rows={12}
                  className="mono"
                  value={text}
                  onChange={(e) => {
                    setText(e.target.value);
                    setParseIssues([]);
                    setSkipped({ duplicateLines: 0, existingDuplicates: 0 });
                  }}
                  placeholder={`socks5://user:pass@host:1080
user:pass@host:1080
host:1080:user:pass     # country=PL
host:8080               # no auth
# lines starting with # are ignored`}
                />
              </label>
              <p className="muted">
                 {tr("Invalid lines must be fixed. Duplicates use type, host, port, and username and are skipped automatically.")} </p>
              {parseIssues.length > 0 && (
                <div className="bulk-parse-errors" role="alert">
                  <strong>{tr("Invalid proxy format")}</strong>
                  <ul>
                    {parseIssues.slice(0, 6).map((issue) => (
                      <li key={`${issue.line}:${issue.reason}`}>{tr("Line")} {issue.line}: {issue.reason}</li>
                    ))}
                    {parseIssues.length > 6 && <li>{tr("And")} {parseIssues.length - 6}  {tr("more invalid lines")}</li>}
                  </ul>
                </div>
              )}
              {skippedCount > 0 && rows.length === 0 && (
                <div className="bulk-dedupe-note">
                  {tr("Found {0} duplicates: {1} repeated in this input, {2} already saved. They will not be imported.", skippedCount, skipped.duplicateLines, skipped.existingDuplicates)}
                </div>
              )}
            </>
          ) : (
            <>
              <div className="bulk-preview-head">
                <label className="bulk-preview-checkall">
                  <input
                    type="checkbox"
                    checked={allSel}
                    onChange={(e) =>
                      setRows((rs) => rs.map((r) => ({ ...r, selected: e.target.checked })))
                    }
                  />
                  <span>{selCount}  {tr("of")} {rows.length}  {tr("selected")}</span>
                </label>
                <div style={{ marginLeft: "auto", display: "flex", gap: 6 }}>
                  <button
                    className="btn-ghost btn-sm"
                    onClick={() => {
                      setRows([]);
                      setSkipped({ duplicateLines: 0, existingDuplicates: 0 });
                    }}
                  >{tr("← Back")}</button>
                  <button className="btn-ghost btn-sm" onClick={testAll} disabled={busy}>
                    {busy ? tr("Testing…") : <><Icon.Refresh size={16} />  {tr("Test all")}</>}
                  </button>
                  <button
                    className="btn-ghost btn-sm"
                    onClick={() =>
                      setRows((rs) =>
                        rs.map((r) => ({ ...r, selected: r.status === "ok" }))
                      )
                    }
                    title={tr("Tick only proxies whose latest test succeeded")}
                  >
                     {tr("✓ Keep working only")} </button>
                </div>
              </div>
              {skippedCount > 0 && (
                <div className="bulk-dedupe-note">
                  {tr("Skipped {0} duplicates", skippedCount)}
                  {skipped.existingDuplicates > 0 ? tr(" ({0} already saved)", skipped.existingDuplicates) : ""}.
                </div>
              )}
              <div className="bulk-preview-list">
                {rows.map((r, i) => (
                  <div key={`${r.entry.host}:${r.entry.port}:${i}`} className={`bulk-row bulk-row-${r.status}`}>
                    <input
                      type="checkbox"
                      checked={r.selected}
                      onChange={() =>
                        setRows((rs) => rs.map((x, j) => j === i ? { ...x, selected: !x.selected } : x))
                      }
                    />
                    <span className={`badge badge-${r.entry.kind}`}>{r.entry.kind}</span>
                    <span className="mono small bulk-host" title={`${r.entry.host}:${r.entry.port}${r.entry.username ? " @" + r.entry.username : ""}`}>
                      {r.entry.host}:{r.entry.port}
                      {r.entry.username && <span className="muted"> · {r.entry.username}</span>}
                    </span>
                    <div className="bulk-status">
                      {r.status === "idle" && <span className="muted small">{tr("not tested")}</span>}
                      {r.status === "testing" && <span className="muted small">{tr("testing…")}</span>}
                      {r.status === "ok" && (
                        <>
                          <span className="status-pill status-active" title={`TCP ${r.tcp_ms} ms`}>{tr("Active")}</span>
                          {r.entry.kind === "socks5" && r.udp_ms != null && (
                            <span className="status-pill status-udp" title={tr("UDP relay works ({0} ms)", r.udp_ms)}>UDP</span>
                          )}
                          {r.country && (
                            <span className="bulk-country">
                              <CountryFlag cc={r.country} />
                              <span className="flag bulk-country-code">{r.country}</span>
                            </span>
                          )}
                        </>
                      )}
                      {r.status === "fail" && (
                        <span className="status-pill status-failed status-unavailable" title={r.error}>{tr("Failed")}</span>
                      )}
                      {r.status === "incomplete" && (
                        <span className="status-pill" title={r.error}>{tr("Incomplete")}</span>
                      )}
                    </div>
                    <button className="btn-sm btn-ghost icon-only" onClick={() => testOne(i)} disabled={r.status === "testing"} title={tr("Test this row")}><Icon.Refresh size={16} /></button>
                  </div>
                ))}
              </div>
            </>
          )}
        </div>
        <footer className="dialog-foot">
          <button className="btn-ghost" onClick={onClose}>{tr("Cancel")}</button>
          {rows.length === 0 ? (
            <button className="btn-primary" onClick={parse} disabled={parsing}>{tr("Parse →")}</button>
          ) : (
            <button className="btn-primary" onClick={saveSelected} disabled={busy || rows.some((row) => row.status === "testing")}>
              <Download /> {tr("Import")} {selCount}
            </button>
          )}
        </footer>
      </div>
    </DialogBackdrop>
  );
}

function ProxyEditor({ initial, onClose }: { initial: ProxyEntry; onClose: () => void }) {
  const [p, setP] = useState<ProxyEntry>({ ...initial, username: "", password: "" });
  const [credentialsMode, setCredentialsMode] = useState<"keep" | "replace" | "clear">("keep");
  const nameError = displayNameError(p.name, initial.name, true);
  const save = async () => {
    if (nameError) return;
    try {
      const credentials: ProxyCredentialsUpdate = credentialsMode === "replace"
        ? { mode: "replace", username: p.username ?? "", password: p.password ?? "" }
        : { mode: credentialsMode };
      const request: ProxySaveRequest = {
        id: p.id,
        name: p.name,
        kind: p.kind,
        host: p.host,
        port: p.port,
        country: p.country,
        notes: p.notes,
        credentials,
      };
      await invoke("proxy_save", { entry: request });
      toast.ok(initial.id ? tr("Proxy saved") : tr("Proxy added"));
      onClose();
    } catch (e) { toast.err(String(e)); }
  };
  const clearCredentials = () => {
    setP({ ...p, username: "", password: "", credentials_configured: false, credentials_unavailable: false });
    setCredentialsMode("clear");
  };
  return (
    <DialogBackdrop onClose={onClose} dismissOnBackdrop={false}>
      <div className="dialog">
        <header className="dialog-head">
          <h2>{initial.id ? tr("Edit proxy") : tr("New proxy")}</h2>
          <button className="icon-btn" onClick={onClose} aria-label={tr("Close")} title={tr("Close")}><X /></button>
        </header>
        <div className="dialog-body">
          <Field label={tr("Name")} value={p.name} onChange={(v: string) => setP({ ...p, name: v })} error={nameError} />
          <div className="form-row">
            <NativeSelectField label={tr("Type")} value={p.kind} onChange={(e) => setP({ ...p, kind: e.target.value as ProxyEntry["kind"] })}>
                <option value="socks5">SOCKS5</option><option value="http">HTTP</option><option value="https">HTTPS</option>
            </NativeSelectField>
            <Field label={tr("Country")} value={p.country} onChange={(v: string) => setP({ ...p, country: v })} />
          </div>
          <div className="form-row">
            <Field label={tr("Host")} value={p.host} onChange={(v: string) => setP({ ...p, host: v })} />
            <NumField label={tr("Port")} value={p.port} onChange={(v) => setP({ ...p, port: v as any })} />
          </div>
          <div className="form-row">
            <Field
              label={tr("Username")}
              value={p.username ?? ""}
              onChange={(v: string) => {
                setP({ ...p, username: v, credentials_unavailable: false });
                setCredentialsMode("replace");
              }}
            />
            <Field
              label={tr("Password")}
              value={p.password ?? ""}
              onChange={(v: string) => {
                setP({ ...p, password: v, credentials_unavailable: false });
                setCredentialsMode("replace");
              }}
              type="password"
            />
          </div>
          {(p.credentials_configured || p.credentials_unavailable) && credentialsMode === "keep" && (
            <button className="btn-ghost" type="button" onClick={clearCredentials}>{tr("Clear saved credentials")}</button>
          )}
          {p.credentials_unavailable && credentialsMode === "keep" && <p className="muted">{tr("Credentials belong to another Windows user. Re-enter both values before testing or launching.")}</p>}
        </div>
        <footer className="dialog-foot">
          <button className="btn-ghost" onClick={onClose}>{tr("Cancel")}</button>
          <button className="btn-primary" onClick={save} disabled={nameError != null} title={nameError ?? undefined}><Save /> {tr("Save")}</button>
        </footer>
      </div>
    </DialogBackdrop>
  );
}

function FingerprintsView() {
  const [items, setItems] = useState<FingerprintEntry[]>([]);
  const [importerOpen, setImporterOpen] = useState(false);
  const [loading, setLoading] = useState(true);
  const [loadError, setLoadError] = useState<string | null>(null);

  const reload = async () => {
    try { setItems(await invoke<FingerprintEntry[]>("fingerprint_list")); setLoadError(null); }
    catch (e) { setLoadError(tr(String(e))); }
    finally { setLoading(false); }
  };
  useEffect(() => { reload(); }, []);

  const use = async (id: string) => {
    try {
      const meta = await invoke<ProfileMeta>("profile_create_from_template", { templateId: id });
      toast.ok(tr("Created \"{0}\" — open Browsers to edit", meta.name));
    } catch (e) {
      toast.err(tr("Could not create an environment from this template: {0}", tr(String(e))));
    }
  };

  const remove = async (id: string) => {
    const actionLabel = tr("Delete template");
    if ((await confirmModal({ title: actionLabel, message: tr("Delete this template from the template library?"), danger: true, confirmLabel: actionLabel })) !== true) return;
    try {
      await invoke("fingerprint_delete", { id });
      toast.ok(tr("Template deleted"));
      reload();
    } catch (e) { toast.err(tr("Could not delete the template: {0}", tr(String(e)))); }
  };

  const importJsonFile = async () => {
    try {
      const txt = await pickJsonText();
      if (txt === null) return;
      const e = await invoke<FingerprintEntry>("fingerprint_import", { jsonText: txt, idHint: null });
      toast.ok(tr("Imported template {0}", e.label));
      reload();
    } catch (e) { toast.err(tr("Could not import the template: {0}", tr(String(e)))); }
  };

  return (
    <section className="page">
      <PageToolbar title={tr("Template Library")}>
          <button
            className="btn-ghost"
            onClick={async () => {
              try {
                await invoke("open_fingerprint_dir");
              } catch (e) { toast.err(tr("Could not open the template library folder: {0}", tr(String(e)))); }
            }}
            title={tr("Reveal the on-disk library folder; drop JSONs here to add them")}
          >
            <FolderOpen /> {tr("Template library folder")} </button>
          <button className="btn-ghost" onClick={importJsonFile}><FileUp /> {tr("Import template file")}</button>
          <button className="btn-primary" onClick={() => setImporterOpen(true)}><Plus /> {tr("Paste JSON")}</button>
      </PageToolbar>
      {loadError !== null && <ListState kind="error" text={tr("Unable to load template library: {0}", loadError)} />}
      {loading ? <ListState kind="loading" text={tr("Loading…")} /> : items.length > 0
        ? <LibraryGroups items={items} onUse={use} onRemove={remove} />
        : loadError === null && <ListState kind="empty" text={tr("No templates yet")} />}
      {importerOpen && (
        <FingerprintImporter onClose={() => { setImporterOpen(false); reload(); }} />
      )}
    </section>
  );
}

function LibraryGroups({
  items, onUse, onRemove,
}: {
  items: FingerprintEntry[];
  onUse: (id: string) => void;
  onRemove: (id: string) => void;
}) {
  const groups = useMemo(() => {
    const buckets = new Map<string, FingerprintEntry[]>();
    for (const it of items) {
      const k = it.platform || "Other";
      if (!buckets.has(k)) buckets.set(k, []);
      buckets.get(k)!.push(it);
    }
    return [
      ...OS_PLATFORMS.filter((platform) => buckets.has(platform)).map((platform) => [platform, buckets.get(platform)!] as const),
      ...[...buckets].filter(([platform]) => !OS_PLATFORMS.some((knownPlatform) => knownPlatform === platform)),
    ];
  }, [items]);

  return (
    <div className="lib-groups">
      {groups.map(([platform, list]) => (
        <div key={platform} className="lib-group">
          <div className="lib-group-head">
            <span className={`lib-group-dot lib-dot-${platform.toLowerCase()}`} />
            <h3>{tr(platform)}</h3>
            <span className="lib-group-count">{list.length}</span>
          </div>
          <div className="library-grid">
            {list.map((t) => (
              <article
                key={t.id}
                className="library-card"
              >
                <header className="library-card-head">
                  <h3 title={t.label}>{t.label}</h3>
                  {t.chrome && <span className="library-tag">Chrome {t.chrome}</span>}
                </header>
                <p className="muted small">{t.gpu || "—"}</p>
                {t.issues.length > 0 && <div className="field-error">
                  <strong>{tr("Template unavailable")}</strong>
                  <ul>{t.issues.map((issue) => <li key={issue}>{issue}</li>)}</ul>
                </div>}
                <footer className="library-card-foot">
                  <button className="btn-sm btn-ghost" disabled={t.issues.length > 0} onClick={() => onUse(t.id)}><Plus /> {tr("Create environment from this template")}</button>
                  {t.builtin
                    ? <span className="library-tag">{tr("built-in")}</span>
                    : <button className="icon-btn danger" onClick={() => onRemove(t.id)} title={tr("Delete template")} aria-label={tr("Delete template")}><Trash /></button>}
                </footer>
              </article>
            ))}
          </div>
        </div>
      ))}
    </div>
  );
}

function FingerprintImporter({ onClose }: { onClose: () => void }) {
  const [text, setText] = useState("");
  const [name, setName] = useState("");
  const save = async () => {
    try {
      const e = await invoke<FingerprintEntry>("fingerprint_import", { jsonText: text, idHint: name || null });
      toast.ok(tr("Imported template {0}", e.label));
      onClose();
    } catch (e) { toast.err(tr("Could not import the template: {0}", tr(String(e)))); }
  };
  return (
    <DialogBackdrop onClose={onClose} dismissOnBackdrop={false}>
      <div className="dialog dialog-wide">
        <header className="dialog-head">
          <h2>{tr("Import template from JSON")}</h2>
          <button className="icon-btn" onClick={onClose} aria-label={tr("Close")} title={tr("Close")}><X /></button>
        </header>
        <div className="dialog-body">
          <Field label={tr("Name (optional, becomes the file id)")} value={name} onChange={setName} placeholder={tr("e.g. mac-m4-pro-real")} />
          <label>
            <span className="lbl">{tr("Paste the full JSON")}</span>
            <textarea rows={14} className="mono" value={text} onChange={(e) => setText(e.target.value)} placeholder='{ "name": "...", "navigator": { ... }, "webgl": { ... }, ... }' />
          </label>
        </div>
        <footer className="dialog-foot">
          <button className="btn-ghost" onClick={onClose}>{tr("Cancel")}</button>
          <button className="btn-primary" onClick={save}><Download /> {tr("Import")}</button>
        </footer>
      </div>
    </DialogBackdrop>
  );
}

/// Folder picker/creator modal (replaces native prompt). mode: "create" | "move".
function FolderModal({
  mode, existing, onPick, onCreate, onClose,
}: {
  mode: "create" | "move";
  existing: string[];
  onPick: (folder: string) => void;
  onCreate: (name: string) => void;
  onClose: () => void;
}) {
  const [name, setName] = useState("");
  const ref = useRef<HTMLInputElement>(null);
  useEffect(() => { ref.current?.focus(); }, []);
  const trimmed = name.trim();
  const dup = existing.includes(trimmed);
  const create = () => { if (trimmed && !dup) onCreate(trimmed); };
  const showList = mode === "move" && existing.length > 0;
  return (
    <DialogBackdrop onClose={onClose} dismissOnBackdrop={false}>
      <div className="dialog">
        <header className="dialog-head">
          <h2>{mode === "move" ? tr("Move to folder") : tr("New folder")}</h2>
          <button className="icon-btn" onClick={onClose} aria-label={tr("Close")} title={tr("Close")}><X /></button>
        </header>
        <div className="dialog-body">
          {showList && (
            <>
              <span className="lbl">{tr("Existing folders")}</span>
              <div className="folder-pick-list">
                {existing.map((f) => (
                  <button key={f} className="folder-pick" onClick={() => onPick(f)}>
                    <Icon.Folder size={16} /> {f}
                  </button>
                ))}
              </div>
              <div className="folder-pick-sep"><span>{tr("or create new")}</span></div>
            </>
          )}
          <label>
            <span className="lbl">{showList ? tr("New folder name") : tr("Folder name")}</span>
            <input
              ref={ref}
              value={name}
              placeholder={tr("e.g. Shops, Socials, QA…")}
              onChange={(e) => setName(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === "Enter") create();
                if (e.key === "Escape") onClose();
              }}
            />
          </label>
          {dup && <div className="muted small" style={{ color: "var(--err)" }}>{tr("Folder “")}{trimmed}{tr("” already exists.")}</div>}
          <div style={{ display: "flex", justifyContent: "flex-end", gap: 10, marginTop: 4 }}>
            <button className="btn-ghost" onClick={onClose}>{tr("Cancel")}</button>
            <button className="btn-primary" disabled={!trimmed || dup} onClick={create}>
              {showList ? tr("Create & move") : tr("Create")}
            </button>
          </div>
        </div>
      </div>
    </DialogBackdrop>
  );
}

/// First-run gate: fullscreen overlay until runtime is on disk.
type RtSpec = {
  browser: { key: string; label: string };
  widevine: { key: string; label: string } | null;
};
type RtStatus = {
  installed: boolean;
  binary_path: string | null;
  initialized: boolean;
  spec: RtSpec | null;
  fingerprints_installed: boolean;
  widevine_installed: boolean;
  migration_pending: boolean;
  repair_requires_upgrade: boolean;
};
type RtProgress = {
  label: string;
  phase: "download" | "extract";
  received: number;
  total: number;
  percent: number;
};

type RtGatePhase = "checking" | "repair-required" | "installing" | "ready";
type RtInstallMode = "setup" | "repair" | "upgrade";

function FirstRunGate({ children }: { children: ReactNode }) {
  const [phase, setPhase] = useState<RtGatePhase>("checking");
  const [installMode, setInstallMode] = useState<RtInstallMode>("setup");
  const [repairAttempt, setRepairAttempt] = useState(0);
  const [showChecking, setShowChecking] = useState(false);
  const [prog, setProg] = useState<RtProgress | null>(null);
  const [err, setErr] = useState<string | null>(null);

  const fmt = (b: number) =>
    b < 1024 * 1024 ? `${(b / 1024).toFixed(0)} KB` : `${(b / (1024 * 1024)).toFixed(1)} MB`;

  // Most local checks finish before the first useful paint. Only reveal a
  // neutral startup state when disk access is unusually slow.
  useEffect(() => {
    const timer = window.setTimeout(() => setShowChecking(true), 200);
    return () => window.clearTimeout(timer);
  }, []);

  useEffect(() => {
    let cancelled = false;
    let unProg: (() => void) | undefined;

    const installRuntime = async (mode: RtInstallMode, force: boolean) => {
      if (cancelled) return;
      setInstallMode(mode);
      setPhase("installing");
      setErr(null);
      setProg(null);

      let stopProgress: (() => void) | undefined;
      try {
        // Subscribe immediately before install so the local startup check never
        // waits on event registration, while still preserving the first event.
        stopProgress = await listen<RtProgress>("runtime:progress", (e) => {
          if (!cancelled) setProg(e.payload);
        });
        if (cancelled) return;

        const result = mode === "upgrade"
          ? await invoke<RtStatus>("runtime_apply_updates", { component: "chromium" })
          : await invoke<RtStatus>("runtime_install", { force });
        if (cancelled) return;
        if (!result.installed || !result.fingerprints_installed || !result.widevine_installed) {
          throw new Error(tr("Browser runtime installation did not complete"));
        }
        setProg(null);
        setPhase("ready");
      } catch (e: any) {
        if (!cancelled) {
          setProg(null);
          setErr(typeof e === "string" ? e : (e?.message ?? String(e)));
          setPhase("repair-required");
        }
      } finally {
        stopProgress?.();
        if (unProg === stopProgress) unProg = undefined;
      }
    };

    (async () => {
      // Remove the pending marker used by older builds. Runtime updates are now
      // checked only from Settings and are never installed automatically.
      localStorage.removeItem("shardx-runtime-update-pending");
      let status: RtStatus;
      try {
        const recovery = await invoke<{ incomplete: boolean }>("process_recovery_status");
        if (recovery.incomplete) { if (!cancelled) setPhase("ready"); return; }
        status = await invoke<RtStatus>("runtime_local_status");
      } catch (e: any) {
        if (!cancelled) { setErr(String(e)); setPhase("repair-required"); }
        return;
      }
      if (cancelled) return;

      // Unsupported platform: let the user in; launch will error if attempted.
      if (!status.spec) {
        setPhase("ready");
        return;
      }

      const complete = status.installed
        && status.fingerprints_installed
        && status.widevine_installed
        && !status.migration_pending;
      if (complete) {
        setPhase("ready");
        return;
      }

      // Only a genuinely new installation starts downloading automatically.
      // A previously initialized but damaged runtime waits for explicit repair.
      const repairMode = status.repair_requires_upgrade ? "upgrade" : "repair";
      if (!status.initialized && !status.installed) {
        await installRuntime("setup", false);
      } else if (repairAttempt > 0) {
        await installRuntime(repairMode, true);
      } else {
        setInstallMode(repairMode);
        setPhase("repair-required");
      }
    })();

    return () => {
      cancelled = true;
      unProg?.();
    };
  }, [repairAttempt]);

  if (phase === "ready") {
    return <>{children}</>;
  }

  if (phase === "checking" && !showChecking && !err) return null;

  const copy = phase === "checking"
    ? {
        title: tr("Starting ShardX"),
        description: tr("Checking the local browser runtime…"),
      }
    : phase === "repair-required"
      ? {
          title: tr("Browser runtime needs repair"),
          description: installMode === "upgrade"
            ? tr("The installed runtime snapshot is unavailable for repair.")
            : tr("Required local files are missing or incomplete. Nothing will be downloaded until you choose Repair."),
        }
      : installMode === "upgrade"
        ? {
            title: tr("Updating ShardX browser"),
            description: tr("Installing this launcher's pinned runtime."),
          }
      : installMode === "repair"
        ? {
            title: tr("Repairing ShardX browser"),
            description: tr("Restoring missing browser runtime files."),
          }
        : {
            title: tr("Setting up ShardX browser"),
            description: tr("Downloading the browser runtime for this installation."),
          };

  return (
    <div className="runtime-gate">
      <div className="runtime-gate-card">
        <div className="runtime-gate-mark"><ShardMini /></div>
        <div className="runtime-gate-title">{copy.title}</div>
        <div className="runtime-gate-description">{copy.description}</div>

        {prog && (
          <div className="runtime-progress-wrap">
            <div className="runtime-progress-label">
              <span>{tr(prog.label)}</span>
              <span>
                {prog.phase === "download"
                  ? prog.total > 0
                    ? `${fmt(prog.received)} / ${fmt(prog.total)} (${prog.percent}%)`
                    : tr("Starting download…")
                  : tr("Extracting…")}
              </span>
            </div>
            <div className="runtime-progress-track">
              <div className="runtime-progress-fill" style={{ width: `${prog.percent}%` }} />
            </div>
          </div>
        )}
        {!prog && !err && phase === "installing" && (
          <div className="runtime-gate-status">
            <span className="runtime-spinner" aria-hidden="true" />
             {tr("Preparing browser runtime…")} </div>
        )}
        {err && (
          <div className="runtime-gate-error">{err}</div>
        )}
        {phase === "repair-required" && (
          <button className="btn-primary runtime-repair-btn" onClick={() => setRepairAttempt((attempt) => attempt + 1)}>
            <Icon.Refresh size={16} /> {installMode === "upgrade"
              ? tr("Update to pinned runtime")
              : err ? tr("Retry browser runtime repair") : tr("Repair browser runtime")}
          </button>
        )}
      </div>
    </div>
  );
}

type RuntimeUpdateCheck = {
  chromium_installed: boolean;
  chromium_installed_version: string | null;
  chromium_latest_version: string | null;
  chromium_update_available: boolean;
  chromium_download_url: string | null;
  fingerprints_installed: boolean;
  fingerprints_check_available: boolean;
  fingerprints_update_available: boolean;
  fingerprints_download_url: string | null;
  widevine_installed: boolean;
  widevine_check_available: boolean;
  widevine_update_available: boolean;
  widevine_download_url: string | null;
};

type RuntimeUpdateCheckSnapshot = {
  last_attempt_at: string | null;
  last_success_at: string | null;
  result: RuntimeUpdateCheck | null;
  error: string | null;
};

type RuntimeUpdateTone = "unchecked" | "current" | "available" | "missing" | "unavailable";

function RuntimeUpdateRow({
  label,
  detail,
  url,
  tone,
  onUpdate,
  updating,
}: {
  label: string;
  detail: string;
  url?: string | null;
  tone: RuntimeUpdateTone;
  onUpdate?: () => void;
  updating?: boolean;
}) {
  const status = tone === "current"
    ? tr("No update needed")
    : tone === "available"
      ? tr("Update available")
      : tone === "missing"
        ? tr("Missing files")
        : tone === "unavailable"
          ? tr("Check unavailable")
          : tr("Not checked");
  return (
    <div className="runtime-update-row">
      <div className="runtime-update-copy">
        <span className="runtime-update-label">{label}</span>
        <span className="runtime-update-detail">{detail}</span>
      </div>
      {url && (
        <a
          className="runtime-update-url"
          href={url}
          title={url}
          onClick={(e) => {
            e.preventDefault();
            openUrl(url).catch(() => {});
          }}
        >
          {url}
        </a>
      )}
      <div className="runtime-update-actions">
        {tone === "available" && onUpdate && (
          <button
            className="runtime-update-apply"
            onClick={onUpdate}
            disabled={updating}
          >
            {updating ? tr("Updating…") : tr("Update")}
          </button>
        )}
        <span className={`runtime-update-state runtime-update-${tone}`}>{status}</span>
      </div>
    </div>
  );
}

function RuntimeUpdateCard() {
  const [checking, setChecking] = useState(false);
  const [updating, setUpdating] = useState<string | null>(null);
  const [snapshot, setSnapshot] = useState<RuntimeUpdateCheckSnapshot | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);
  const result = snapshot?.result ?? null;

  useEffect(() => {
    let disposed = false;
    const keepNewestSnapshot = (next: RuntimeUpdateCheckSnapshot) => {
      if (disposed) return;
      setSnapshot((current) => {
        const currentAttempt = current?.last_attempt_at ?? "";
        const nextAttempt = next.last_attempt_at ?? "";
        return currentAttempt > nextAttempt ? current : next;
      });
    };
    const unlisten = listen<RuntimeUpdateCheckSnapshot>("runtime:update-check-complete", (event) => {
      keepNewestSnapshot(event.payload);
    });
    unlisten
      .then(() => invoke<RuntimeUpdateCheckSnapshot>("runtime_update_check_status"))
      .then(keepNewestSnapshot)
      .catch(() => {});
    return () => {
      disposed = true;
      unlisten.then((stop) => stop());
    };
  }, []);

  const check = async () => {
    setChecking(true);
    setActionError(null);
    try {
      setSnapshot(await invoke<RuntimeUpdateCheckSnapshot>("runtime_check_updates"));
    } catch (e: any) {
      setActionError(typeof e === "string" ? e : (e?.message ?? String(e)));
    } finally {
      setChecking(false);
    }
  };

  const applyUpdate = async (component: string) => {
    setUpdating(component);
    setActionError(null);
    try {
      await invoke("runtime_apply_updates", { component });
      await check();
    } catch (e: any) {
      setActionError(typeof e === "string" ? e : (e?.message ?? String(e)));
    } finally {
      setUpdating(null);
    }
  };

  const tone = (installed: boolean, available: boolean, checkAvailable = true): RuntimeUpdateTone => {
    if (!result) return "unchecked";
    if (!installed) return "missing";
    if (!checkAvailable) return "unavailable";
    return available ? "available" : "current";
  };

  const chromiumDetail = result
    ? result.chromium_installed
      ? tr("Installed {0} · Launcher target {1}", result.chromium_installed_version ?? tr("unknown"), result.chromium_latest_version ?? tr("unknown"))
      : tr("The local Chromium runtime is incomplete.")
    : tr("Compare the installed browser engine with the runtime pinned to this launcher.");
  const lastAttempt = snapshot?.last_attempt_at ?? null;
  const lastSuccess = snapshot?.last_success_at ?? null;
  const checkError = snapshot?.error ?? null;

  return (
    <div className="card settings-card runtime-update-card">
      <div className="runtime-update-head">
        <div className="settings-card-heading">
          <h3>{tr("Runtime update check")}</h3>
          <p className="muted">
             {tr("The launcher installs only its pinned runtime when you click Update.")} </p>
          <p className="runtime-update-last-check">
            {lastAttempt
              ? tr("Last checked {0}", fmtTs(lastAttempt))
              : tr("No update check has completed yet.")}
            {lastSuccess && lastSuccess !== lastAttempt ? tr(" Last successful result {0}.", fmtTs(lastSuccess)) : ""}
          </p>
        </div>
        <button className="btn-ghost runtime-update-check" onClick={check} disabled={checking}>
          <Icon.Refresh size={16} /> {checking ? tr("Checking…") : tr("Check for updates")}
        </button>
      </div>

      <div className="runtime-update-list">
        <RuntimeUpdateRow
          label={tr("Chromium browser runtime")}
          detail={chromiumDetail}
          url={result?.chromium_download_url}
          tone={tone(result?.chromium_installed ?? true, result?.chromium_update_available ?? false)}
          onUpdate={() => applyUpdate("chromium")}
          updating={updating === "chromium"}
        />
        <RuntimeUpdateRow
          label={tr("Template Library")}
          detail={result?.fingerprints_installed === false
            ? tr("The bundled fingerprint templates are incomplete.")
            : result?.fingerprints_check_available === false
              ? tr("Unable to confirm the latest fingerprint archive.")
              : tr("Bundled multi-platform fingerprint templates.")}
          url={result?.fingerprints_download_url}
          tone={tone(
            result?.fingerprints_installed ?? true,
            result?.fingerprints_update_available ?? false,
            result?.fingerprints_check_available ?? true,
          )}
          onUpdate={() => applyUpdate("fingerprints")}
          updating={updating === "fingerprints"}
        />
        <RuntimeUpdateRow
          label="Widevine CDM"
          detail={result?.widevine_installed === false
            ? tr("Required Widevine runtime files are incomplete.")
            : result?.widevine_check_available === false
              ? tr("Unable to confirm the latest Widevine archive.")
              : tr("DRM component bundled with the browser runtime.")}
          url={result?.widevine_download_url}
          tone={tone(
            result?.widevine_installed ?? true,
            result?.widevine_update_available ?? false,
            result?.widevine_check_available ?? true,
          )}
          onUpdate={() => applyUpdate("widevine")}
          updating={updating === "widevine"}
        />
      </div>

      {checkError && (
        <div className="runtime-update-error">
          {lastAttempt ? tr("Last check failed {0}: ", fmtTs(lastAttempt)) : tr("Last check failed: ")}{tr(checkError)}
        </div>
      )}
      {actionError && <div className="runtime-update-error" role="alert">{tr(actionError)}</div>}
      <div className="runtime-update-note">
         {tr("This section checks runtime components. Close all browsers before updating and wait for any starting browsers to finish before closing them.")} </div>
    </div>
  );
}

/// Sidebar version pill; reads only the locally installed app version.
function VersionPill() {
  const [version, setVersion] = useState<string | null>(null);
  useEffect(() => {
    getVersion().then(setVersion).catch(() => {});
  }, []);
  return (
    <button
      type="button"
      className="version-pill"
      disabled
      title={version ? tr("Running {0}", version) : tr("Version unavailable")}
    >
      <svg width="14" height="14" viewBox="0 0 22 22" aria-hidden="true" focusable="false">
        <defs>
          <linearGradient id="version-pill-shard" x2="1" y2="1">
            <stop offset="0%" stopColor="#a78bfa" />
            <stop offset="100%" stopColor="#7c3aed" />
          </linearGradient>
        </defs>
        <path d="M11 1L21 11L11 21L1 11Z" fill="url(#version-pill-shard)" />
        <path d="M11 6L16 11L11 16L6 11Z" fill="#0c0e13" />
      </svg>
      <span>ShardX Launcher v{version ?? "…"}</span>
    </button>
  );
}

function SettingsView({ workspaceBackup, portableLogin }: {
  workspaceBackup: ReturnType<typeof useWorkspaceBackup>;
  portableLogin: ReturnType<typeof usePortableLogin>;
}) {
  const defaultApiPort = 30325;
  const [s, setS] = useState<Settings>({
    theme: "dark",
    geo_checker: "ipwho.is",
    screen_resolution_mode: "fingerprint",
    api_enabled: true,
    api_port: defaultApiPort,
    download_proxy: "system",
  });
  const [api, setApi] = useState<ApiInfo | null>(null);
  const refreshApi = () => invoke<ApiInfo>("api_info").then(setApi).catch(e => toast.err(String(e)));
  useStoreChanged(refreshApi, ["api"]);
  // Snapshot of the last loaded/saved settings; Save stays disabled until the
  // form actually differs from it.
  const [saved, setSaved] = useState<Settings | null>(null);
  useEffect(() => { invoke<Settings>("settings_get").then((v) => { setS(v); setSaved(v); }); refreshApi(); }, []);
  const regenToken = async () => {
    try {
      const next = await invoke<ApiInfo>("api_regenerate_token");
      setApi(next);
      const refreshed = await invoke<Settings>("settings_get");
      setS(refreshed);
      setSaved(refreshed);
      toast.ok(tr("Token regenerated"));
    }
    catch (e) { toast.err(String(e)); }
  };

  const [mcpBusy, setMcpBusy] = useState(false);
  // Install MCP server source into the portable app data directory.
  const installMcp = async () => {
    setMcpBusy(true);
    try {
      const path = await invoke<string>("mcp_install");
      toast.ok(tr("MCP installed to {0}", path));
    } catch (e) { toast.err(tr("MCP installation failed: ") + String(e)); }
    finally { setMcpBusy(false); }
  };
  const save = async () => {
    try { await invoke("settings_save", { value: s }); setSaved(s); toast.ok(tr("Settings saved")); }
    catch (e) { toast.err(String(e)); }
  };
  const settingsDirty = saved !== null && JSON.stringify(s) !== JSON.stringify(saved);
  return (
    <section className="page settings-page">
      <PageToolbar title={tr("Settings")}>
        <button className="btn-primary" onClick={async () => { await save(); refreshApi(); }} disabled={!settingsDirty}><Save /> {tr("Save settings")}</button>
      </PageToolbar>

      <div className="settings-card-list">
        <WorkspaceBackup {...workspaceBackup} />
        <PortableLoginCard controls={portableLogin} />
        <div className="card settings-card">
          <h3>{tr("Proxy geo checker")}</h3>
          <p className="muted">{tr("Preferred public IP geolocation provider. If it fails or responds slowly, other providers are queried within the same five-second budget.")}</p>
          <NativeSelectField label={tr("Preferred provider")} value={s.geo_checker ?? "ipwho.is"} onChange={(e) => setS({ ...s, geo_checker: e.target.value })}>
            <option value="ipwho.is">{tr("ipwho.is (1k/day, HTTPS)")}</option>
            <option value="geojs.io">{tr("geojs.io (no rate limits, HTTPS)")}</option>
            <option value="country.is">{tr("country.is (10 req/s, HTTPS)")}</option>
            <option value="bigdatacloud.com">{tr("BigDataCloud (client-side fair use, HTTPS)")}</option>
            <option value="freeipapi.com">{tr("freeipapi.com (60 req/min, HTTPS)")}</option>
            <option value="ipapi.is">{tr("ipapi.is (1k/day, HTTPS)")}</option>
          </NativeSelectField>
        </div>

      <div className="card settings-card">
        <h3>{tr("Screen resolution")}</h3>
        <p className="muted">
          <strong>{tr("From fingerprint")}</strong>  {tr("reports the screen carried in the bound profile (recommended for anti-detect coherence).")} <strong>  {tr("Real")}</strong>  {tr("lets ShardX expose the host monitor's actual size.")} </p>
          <NativeSelectField
            label={tr("Mode")}
            value={s.screen_resolution_mode ?? "fingerprint"}
            onChange={(e) => setS({ ...s, screen_resolution_mode: e.target.value })}
          >
            <option value="fingerprint">{tr("From fingerprint")}</option>
            <option value="real">{tr("Real (host monitor)")}</option>
          </NativeSelectField>
      </div>

      <div className="card settings-card">
        <h3>{tr("Download proxy")}</h3>
        <p className="muted">{tr("Used only for the launcher's own downloads (portable runtime and default extensions). Launched browsers keep their direct connection or bound proxy and never follow the Windows system proxy.")}</p>
          <NativeSelectField
            label={tr("Mode")}
            value={s.download_proxy === "direct" ? "direct" : s.download_proxy === "system" || !s.download_proxy ? "system" : "custom"}
            onChange={(e) => {
              const mode = e.target.value;
              const custom = s.download_proxy && s.download_proxy !== "system" && s.download_proxy !== "direct" ? s.download_proxy : "";
              setS({ ...s, download_proxy: mode === "custom" ? custom : mode });
            }}
          >
            <option value="system">{tr("Follow Windows system proxy")}</option>
            <option value="direct">{tr("Direct connection")}</option>
            <option value="custom">{tr("Custom proxy")}</option>
          </NativeSelectField>
        {s.download_proxy !== "system" && s.download_proxy !== "direct" && (
          <label>
            <span className="lbl">{tr("Proxy URL")}</span>
            <input
              value={s.download_proxy ?? ""}
              placeholder="http://host:port"
              onChange={(e) => setS({ ...s, download_proxy: e.target.value })}
            />
          </label>
        )}
      </div>

      <div className="card settings-card">
        <h3>{tr("Automation API")}</h3>
        <p className="muted">
           {tr("Local HTTP API (axum) for scripting — create/launch/close profiles and get a CDP WebSocket URL. Binds")} <strong>127.0.0.1</strong>  {tr("only, JWT Bearer auth. Changes to enable/port apply after restarting the app.")}{" "}
          <a
            href="#"
            onClick={(e) => {
              e.preventDefault();
              openUrl(withUtm("https://docs.proxyshard.com/eng/shardx-launcher-api/binding-and-lifecycle?fallback=true")).catch(() => {});
            }}
          >
             {tr("Full API reference →")} </a>
        </p>
        <label className="row-inline">
          <input
            type="checkbox"
            checked={s.api_enabled ?? true}
            onChange={(e) => setS({ ...s, api_enabled: e.target.checked })}
          />
          <span className="lbl">{tr("Enable API server")}</span>
        </label>
        <label>
          <span className="lbl">{tr("Port")}</span>
          <input
            type="number"
            value={s.api_port ?? defaultApiPort}
            onChange={(e) => setS({ ...s, api_port: Number(e.target.value) || defaultApiPort })}
          />
        </label>
        {api && (
          <>
            <p role="status">{api.listener.state === "listening" ? tr("Listening on port {0}", api.listener.port ?? "") : api.listener.state === "failed" ? tr("API could not start: {0}", api.listener.error ?? "") : tr("API is not listening")}</p>
            {(api.enabled !== (api.listener.state === "listening") || (api.enabled && api.port !== api.listener.port)) && <p className="muted small">{tr("Saved API settings take effect after restarting the launcher.")}</p>}
            <label>
              <span className="lbl">{tr("Base URL")}</span>
              <CopyField value={api.base_url} />
            </label>
            <label>
              <span className="lbl">{tr("Bearer token")}</span>
              <CopyField value={api.token} secret />
            </label>
            <div className="row-inline settings-card-inline-action">
              <button className="btn-ghost" onClick={regenToken}>{tr("Regenerate token")}</button>
              <span className="muted small">{tr("Invalidates the current token immediately.")}</span>
            </div>
            <p className="muted small settings-card-footnote">
               {tr("Send it as")} <code>Authorization: Bearer &lt;token&gt;</code>.
            </p>
          </>
        )}
      </div>

      <div className="card settings-card">
        <h3>{tr("MCP server")}</h3>
        <p className="muted">
           {tr("The MCP server files are installed to shardx-launcher/mcp in the portable data directory. Follow the included README to install dependencies with Node.js and register the server with your MCP client.")} </p>
        <button className="btn-ghost" onClick={installMcp} disabled={mcpBusy}>
          <Icon.Download size={16} /> {mcpBusy ? tr("Installing…") : tr("Install MCP server")}
        </button>
      </div>

        <RuntimeUpdateCard />
      </div>

    </section>
  );
}
