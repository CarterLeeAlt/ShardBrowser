import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { open, save } from "@tauri-apps/plugin-dialog";
import { Download, Upload } from "./assets/icons/Lucide";
import { tr } from "./i18n";

const FOLDERS_KEY = "shardx-folders";
const FOLDERS_CHANGED = "shardx-folders-changed";
const EXTENSION = "shardx-all-backup";

function readWorkspaceFolders(): string[] {
  try {
    const folders: unknown = JSON.parse(localStorage.getItem(FOLDERS_KEY) ?? "[]");
    if (Array.isArray(folders) && folders.every((name): name is string => typeof name === "string")) return [...new Set(folders)];
  } catch { /* A damaged registry cannot supply folder names. */ }
  return [];
}

function writeWorkspaceFolders(folders: string[]) {
  localStorage.setItem(FOLDERS_KEY, JSON.stringify(folders));
  window.dispatchEvent(new Event(FOLDERS_CHANGED));
}

export function updateWorkspaceFolders(update: (folders: string[]) => string[]) {
  writeWorkspaceFolders(update(readWorkspaceFolders()));
}

export function useWorkspaceFolders() {
  const [folders, setFolders] = useState(readWorkspaceFolders);
  useEffect(() => {
    const refresh = () => setFolders(readWorkspaceFolders());
    window.addEventListener(FOLDERS_CHANGED, refresh);
    refresh();
    return () => window.removeEventListener(FOLDERS_CHANGED, refresh);
  }, []);
  return folders;
}

type Summary = { id: string; profiles: number; proxies: number; folders: string[] };
type ExtensionChoice = { id: string; name: string; profiles: { id: string; name: string }[] } & (
  | { action: "local" | "install"; version: string }
  | { action: "disable"; reason: string }
);
type RestorePreview = Summary & {
  confirmation: string;
  extensions: ExtensionChoice[];
  loginWarnings: { id: string; name: string; reason: string }[];
};
type RestoreResult = Summary & { blockedProfiles: number };
type RestoreOutcome = { state: "previewChanged"; preview: RestorePreview } | { state: "restored"; result: RestoreResult };

export function useWorkspaceBackup(confirm: (preview: RestorePreview, previous?: RestorePreview) => Promise<boolean>) {
  const running = useRef(false);
  const [status, setStatus] = useState<"export" | "refresh" | "inspect" | "confirm" | "restore" | null>(null);
  const [result, setResult] = useState<{ error: boolean; message: string } | null>(null);
  const filter = [{ name: tr("ShardX workspace backup"), extensions: [EXTENSION] }];

  const run = async (mode: "export" | "restore") => {
    if (running.current) return;
    running.current = true;
    setStatus(mode === "export" ? "export" : "refresh");
    setResult(null);
    try {
      if (mode === "export") {
        const stamp = new Date().toISOString().replace(/[:.]/g, "-");
        const path = await save({ title: tr("Export complete backup"), defaultPath: `ShardX-${stamp}.${EXTENSION}`, filters: filter });
        if (!path) return;
        const summary = await invoke<Summary>("workspace_backup_export", { path, folders: readWorkspaceFolders() });
        setResult({ error: false, message: tr("Backed up {0} browser profiles and {1} proxies to {2}.", summary.profiles, summary.proxies, path) });
      } else {
        if (readWorkspaceFolders().length) throw new Error(tr("Restore requires an empty workspace (custom folders already exist)"));
        const refresh = await invoke<{ failures: string[] }>("workspace_backup_prepare_restore");
        if (refresh.failures.length > 0) {
          throw new Error(tr("Could not refresh default extensions. Check the network or download proxy and try again. {0}", refresh.failures.map(reason => tr(reason)).join("\n")));
        }
        const path = await open({ title: tr("Restore complete backup"), multiple: false, filters: filter });
        if (typeof path !== "string") return;
        setStatus("inspect");
        let preview = await invoke<RestorePreview>("workspace_backup_inspect", { path });
        let previous: RestorePreview | undefined;
        let restored: RestoreResult;
        for (;;) {
          setStatus("confirm");
          if (!await confirm(preview, previous)) return;
          if (readWorkspaceFolders().length) throw new Error(tr("Restore requires an empty workspace (custom folders already exist)"));
          setStatus("restore");
          const outcome = await invoke<RestoreOutcome>("workspace_backup_restore", { path, id: preview.id, confirmation: preview.confirmation });
          if (outcome.state === "restored") {
            restored = outcome.result;
            break;
          }
          previous = preview;
          preview = outcome.preview;
        }
        const summary = restored.blockedProfiles > 0
          ? tr("Restored {0} browser profiles and {1} proxies. {2} profiles cannot start until browser data can be unlocked.", restored.profiles, restored.proxies, restored.blockedProfiles)
          : tr("Restored {0} browser profiles and {1} proxies.", restored.profiles, restored.proxies);
        try {
          writeWorkspaceFolders(restored.folders);
        } catch {
          setResult({ error: true, message: `${summary} ${tr("Custom folders could not be saved.")}` });
          return;
        }
        setResult({ error: false, message: summary });
      }
    } catch (error) {
      const detail = tr(error instanceof Error ? error.message : String(error));
      setResult({ error: true, message: tr(mode === "export" ? "Could not export the complete backup: {0}" : "Could not restore the complete backup: {0}", detail) });
    } finally {
      running.current = false;
      setStatus(null);
    }
  };

  return { run, status, result };
}

function extensionRestoreDescription(extension: ExtensionChoice) {
  switch (extension.action) {
    case "disable": return tr("Skip this extension: {0}", tr(extension.reason));
    case "local": return tr("Using local version {0}.", extension.version);
    case "install": return tr("Installing version {0} from the backup.", extension.version);
  }
}

export function WorkspaceRestoreDetails({ preview, previous }: { preview: RestorePreview; previous?: RestorePreview }) {
  const priorExtensions = new Map(previous?.extensions.map(extension => [extension.id, extension]));
  const changedExtensions = new Set(preview.extensions.filter(extension => {
    const prior = priorExtensions.get(extension.id);
    return previous && JSON.stringify(prior) !== JSON.stringify(extension);
  }).map(extension => extension.id));
  return <div className="workspace-restore-preview">
    {preview.loginWarnings.length > 0 && <details className="workspace-restore-details" open>
      <summary>{tr("{0} browser profiles cannot start after restore", preview.loginWarnings.length)}</summary>
      <p>{tr("You can continue restoring these profiles to keep their notes, proxy bindings and browser data.")}</p>
      <ul>{preview.loginWarnings.map((profile) => <li key={profile.id}>
        <strong>{profile.name}</strong> <code>{profile.id}</code>
        <div className="muted">
          {tr(profile.reason === "This Windows account cannot read the browser's encryption key"
            ? "This Windows account cannot decrypt the saved browser data."
            : profile.reason)}
        </div>
      </li>)}</ul>
    </details>}
    {preview.profiles > 0 && <p>{tr("Restored profiles will use the environment fingerprints saved in the backup.")}</p>}
    <p>{tr("The template library will use the templates already installed on this computer.")}</p>
    {preview.extensions.length > 0 && <details className="workspace-restore-details"
      open={changedExtensions.size > 0 || preview.extensions.some((extension) => extension.action !== "local") || undefined}>
      <summary>{tr("Extension restore details")}</summary>
      <ul>{preview.extensions.map((extension) => <li key={extension.id}>
        {extension.name !== extension.id && <strong>{extension.name} </strong>}<code>{extension.id}</code>
        {changedExtensions.has(extension.id) && <div className="muted">
          {tr("Previous decision · {0}", priorExtensions.has(extension.id)
            ? extensionRestoreDescription(priorExtensions.get(extension.id)!)
            : tr("This extension was absent from the previous preview."))}
        </div>}
        <div className="muted">{extensionRestoreDescription(extension)}</div>
        {extension.action === "disable" && <div>
          {tr("Affected profiles ({0})", extension.profiles.length)} · {extension.profiles.map((profile) => profile.name).join("、")}
        </div>}
      </li>)}</ul>
    </details>}
  </div>;
}

export function WorkspaceBackup({ run, status, result }: ReturnType<typeof useWorkspaceBackup>) {
  const progress = {
    export: "Exporting backup…",
    refresh: "Refreshing default extensions…",
    inspect: "Verifying backup…",
    restore: "Restoring backup…",
  };
  return <section className="card settings-card" aria-labelledby="workspace-backup-title">
    <h3 id="workspace-backup-title">{tr("Backup and restore")}</h3>
    <div className="row-inline">
      <button className="btn-ghost" disabled={status !== null} onClick={() => void run("export")}><Download /> {tr("Export complete backup")}</button>
      <button className="btn-ghost" disabled={status !== null} onClick={() => void run("restore")}><Upload /> {tr("Restore complete backup")}</button>
    </div>
    {status && status !== "confirm" && <p role="status" className="muted">{tr(progress[status])}</p>}
    {result && <p role={result.error ? "alert" : "status"} className={result.error ? "storage-error" : "muted"}>{result.message}</p>}
  </section>;
}
