import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { open, save } from "@tauri-apps/plugin-dialog";
import { Download, Upload } from "./assets/icons/Lucide";
import { tr } from "./i18n";

const FOLDERS_KEY = "shardx-folders";
const FOLDERS_CHANGED = "shardx-folders-changed";
const EXTENSION = "shardx-workspace";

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
type Template = { name: string; file: string };
type FieldDifference = { path: string; local?: unknown; backup?: unknown };
type TemplateDifference = Template & { fields: FieldDifference[] };
type ExtensionChoice = { id: string; name: string; localVersion: string | null; backupVersion: string | null; affectedProfiles: number; browserProfiles: number };
type RestorePreview = Summary & {
  confirmation: string;
  templateDifferences: TemplateDifference[];
  skippedTemplates: Template[];
  extensions: ExtensionChoice[];
};

export function useWorkspaceBackup(confirm: (preview: RestorePreview) => Promise<boolean>) {
  const running = useRef(false);
  const [status, setStatus] = useState<"export" | "inspect" | "confirm" | "restore" | null>(null);
  const [result, setResult] = useState<{ error: boolean; message: string } | null>(null);
  const filter = [{ name: tr("ShardX workspace backup"), extensions: [EXTENSION] }];

  const run = async (mode: "export" | "restore") => {
    if (running.current) return;
    running.current = true;
    setStatus(mode === "export" ? "export" : "inspect");
    setResult(null);
    try {
      if (mode === "export") {
        const stamp = new Date().toISOString().replace(/[:.]/g, "-");
        const path = await save({ title: tr("Export complete backup"), defaultPath: `ShardX-${stamp}.${EXTENSION}`, filters: filter });
        if (!path) return;
        const summary = await invoke<Summary>("workspace_backup_export", { path, folders: readWorkspaceFolders() });
        setResult({ error: false, message: tr("Backed up {0} browser profiles and {1} proxies to {2}.", summary.profiles, summary.proxies, path) });
      } else {
        const path = await open({ title: tr("Restore from backup"), multiple: false, filters: filter });
        if (typeof path !== "string") return;
        if (readWorkspaceFolders().length) throw new Error(tr("Restore requires an empty workspace (custom folders already exist)"));
        const preview = await invoke<RestorePreview>("workspace_backup_inspect", { path });
        setStatus("confirm");
        if (!await confirm(preview)) return;
        if (readWorkspaceFolders().length) throw new Error(tr("Restore requires an empty workspace (custom folders already exist)"));
        setStatus("restore");
        const restored = await invoke<Summary>("workspace_backup_restore", { path, id: preview.id, confirmation: preview.confirmation });
        try {
          writeWorkspaceFolders(restored.folders);
        } catch {
          throw new Error(tr("Browser profiles and proxies were restored, but custom folders could not be saved."));
        }
        setResult({ error: false, message: tr("Restored {0} browser profiles and {1} proxies.", restored.profiles, restored.proxies) });
      }
    } catch (error) {
      setResult({ error: true, message: tr(error instanceof Error ? error.message : String(error)) });
    } finally {
      running.current = false;
      setStatus(null);
    }
  };

  return { run, status, result };
}

function formatField(value: unknown) {
  return value === undefined ? tr("Field is absent") : JSON.stringify(value, null, 2);
}

export function WorkspaceRestoreDetails({ preview }: { preview: RestorePreview }) {
  const [query, setQuery] = useState("");
  const search = query.trim().toLowerCase();
  const matches = ({ name, file }: Template) => name.toLowerCase().includes(search) || file.toLowerCase().includes(search);
  const differences = preview.templateDifferences.filter(matches);
  const skipped = preview.skippedTemplates.filter(matches);
  const hasTemplateDetails = preview.templateDifferences.length > 0 || preview.skippedTemplates.length > 0;
  return <div className="workspace-restore-preview">
    <p>{tr("The template library will use the templates already installed on this computer.")}</p>
    {hasTemplateDetails && <>
      {preview.templateDifferences.length > 0 && <p>{tr("{0} templates differ. The local versions will be used.", preview.templateDifferences.length)}</p>}
      {preview.skippedTemplates.length > 0 && <p>{tr("{0} templates are only in the backup and will be skipped.", preview.skippedTemplates.length)}</p>}
      <details className="workspace-restore-details">
        <summary>{tr("View template differences and skipped templates")}</summary>
        <label>{tr("Search by template name or file name")}
          <input type="search" value={query} onChange={(event) => setQuery(event.target.value)} />
        </label>
        {differences.length > 0 && <>
          <h3>{tr("Templates with differences")}</h3>
          {differences.map((template) => <details key={template.file} className="workspace-restore-entry">
            <summary><strong>{template.name}</strong> <code>{template.file}</code> <span className="muted">· {tr("{0} differing fields", template.fields.length)}</span></summary>
            <div className="workspace-template-fields">
              {template.fields.map((field) => <div key={field.path} className="workspace-template-field">
                <code>{field.path || tr("Entire template")}</code>
                <div className="workspace-template-values">
                  <div><strong>{tr("Local value")}</strong><pre>{formatField(field.local)}</pre></div>
                  <div><strong>{tr("Backup value")}</strong><pre>{formatField(field.backup)}</pre></div>
                </div>
              </div>)}
            </div>
          </details>)}
        </>}
        {skipped.length > 0 && <>
          <h3>{tr("Skipped templates")}</h3>
          <ul>{skipped.map((template) => <li key={template.file}>
            <strong>{template.name}</strong> <code>{template.file}</code>
            <div className="muted">{tr("This template is missing from the local library.")}</div>
          </li>)}</ul>
        </>}
        {differences.length === 0 && skipped.length === 0 && <p role="status">{tr("No templates match the search.")}</p>}
      </details>
    </>}
    {preview.extensions.length > 0 && <details className="workspace-restore-details"
      open={preview.extensions.some((extension) => extension.browserProfiles > 0 || (extension.localVersion === null && extension.affectedProfiles > 0)) || undefined}>
      <summary>{tr("Extensions on this computer")}</summary>
      <ul>{preview.extensions.map((extension) => <li key={extension.id}>
        <strong>{extension.name}</strong> <code>{extension.id}</code>
        <div className="muted">
          {extension.localVersion !== null
            ? tr("Using local version {0}.", extension.localVersion)
            : tr("Skipped because this extension is unavailable in the local library.")}
          {extension.backupVersion && <> {tr("Backup version {0}.", extension.backupVersion)}</>}
        </div>
        {extension.localVersion === null && extension.affectedProfiles > 0 &&
          <div>{tr("{0} restored profiles will have this extension disabled.", extension.affectedProfiles)}</div>}
        {extension.browserProfiles > 0 &&
          <div>{tr("Skipped the copy installed inside {0} browser profiles.", extension.browserProfiles)}</div>}
      </li>)}</ul>
    </details>}
  </div>;
}

export function WorkspaceBackup({ run, status, result }: ReturnType<typeof useWorkspaceBackup>) {
  return <section className="card settings-card" aria-labelledby="workspace-backup-title">
    <h3 id="workspace-backup-title">{tr("Backup and restore")}</h3>
    <div className="row-inline">
      <button className="btn-ghost" disabled={status !== null} onClick={() => void run("export")}><Download /> {tr("Export complete backup")}</button>
      <button className="btn-ghost" disabled={status !== null} onClick={() => void run("restore")}><Upload /> {tr("Restore from backup")}</button>
    </div>
    {status && status !== "confirm" && <p role="status" className="muted">{tr(status === "export" ? "Exporting backup…" : status === "inspect" ? "Verifying backup…" : "Restoring backup…")}</p>}
    {result && <p role={result.error ? "alert" : "status"} className={result.error ? "storage-error" : "muted"}>{result.message}</p>}
  </section>;
}
