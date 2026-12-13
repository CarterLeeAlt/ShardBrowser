import { useEffect, useId, useState, type FormEvent } from "react";
import { invoke } from "@tauri-apps/api/core";
import { tr } from "./i18n";
import { useStoreChanged } from "./useStoreChanged";

const UNLOCK_REQUIRED = "Unlock the portable directory in Settings before starting browsers";
type Mode = "set" | "change" | "unlock";
type BrowserStatus = {
  id: string;
  name: string;
  path: string;
  state: "ready" | "new" | "pending";
  reason: string | null;
};
type Status = {
  state: "disabled" | "enabled" | "locked";
  directory: string;
  browsers: BrowserStatus[];
};

export function usePortableLogin(onUnlocked: (pending: number) => void) {
  const [status, setStatus] = useState<Status>();
  const [loadError, setLoadError] = useState("");
  const [mode, setMode] = useState<Mode>();

  const refresh = async () => {
    try {
      const result = await invoke<Status>("portable_login_status");
      setStatus(result);
      setLoadError("");
      return result;
    } catch (error) {
      setLoadError(tr(String(error)));
    }
  };

  useEffect(() => {
    let mounted = true;
    void refresh().then(result => {
      if (mounted && result?.state === "locked") setMode("unlock");
    });
    return () => { mounted = false; };
  }, []);
  useStoreChanged(async () => { await refresh(); }, ["profiles", "portable-login"]);

  const handleLaunchError = (error: unknown) => {
    if (String(error) !== UNLOCK_REQUIRED) return false;
    setMode("unlock");
    return true;
  };
  const submit = async (password: string) => {
    const result = await invoke<Status>(
      mode === "unlock" ? "portable_login_unlock" : "portable_login_set_password",
      { password },
    );
    setStatus(result);
    setLoadError("");
    setMode(undefined);
    if (mode === "unlock") onUnlocked(result.browsers.filter(browser => browser.state === "pending").length);
  };
  return { status, loadError, mode, setMode, refresh, handleLaunchError, submit };
}

type Controls = ReturnType<typeof usePortableLogin>;

export function PortableLoginCard({ controls }: { controls: Controls }) {
  const { status, loadError, setMode } = controls;
  const pending = status?.browsers.filter(browser => browser.state === "pending").length ?? 0;
  const action = status?.state === "enabled" ? "change" : status?.state === "locked" ? "unlock" : "set";
  return (
    <section className="card settings-card">
      <h3>{tr("Use on another computer")}</h3>
      <p className="muted">{tr("Unlock browser data after reinstalling Windows or moving this portable directory to another computer.")}</p>
      {loadError ? (
        <>
          <p role="alert">{loadError}</p>
          <button className="btn btn-ghost" onClick={() => void controls.refresh()}>{tr("Retry")}</button>
        </>
      ) : !status ? <p role="status">{tr("Checking browser recovery data…")}</p> : (
        <>
          <p role="status">
            {status.state === "enabled"
              ? pending ? tr("Enabled. {0} browsers need attention.", pending) : tr("Enabled. Ready to copy the portable directory.")
              : status.state === "locked" ? tr("The portable directory needs to be unlocked.") : tr("Disabled")}
          </p>
          <button className="btn btn-primary" onClick={() => setMode(action)}>{tr(label(action))}</button>
          {status.browsers.length > 0 && (
            <div className="workspace-restore-preview">
              <details className="workspace-restore-details" open={pending > 0 || undefined}>
                <summary>{tr("Browser recovery details")}</summary>
                <ul>
                  {status.browsers.map(browser => (
                    <li key={browser.id}>
                      <strong>{browser.name}</strong> {tr(browser.state === "ready" ? "Ready to move" : browser.state === "new" ? "Prepared at first launch" : "Needs attention")}
                      <div className="muted small">{browser.id} · {browser.path}</div>
                      {browser.reason && <div>{tr(browser.reason)}</div>}
                    </li>
                  ))}
                </ul>
              </details>
            </div>
          )}
        </>
      )}
    </section>
  );
}

function label(mode: Mode) {
  if (mode === "unlock") return "Unlock portable directory";
  return mode === "change" ? "Change recovery password" : "Set recovery password";
}

export function PortableLoginForm({ mode, directory, onSubmit, onClose }: {
  mode: Mode;
  directory?: string;
  onSubmit: (password: string) => Promise<void>;
  onClose: () => void;
}) {
  const titleId = useId();
  const [password, setPassword] = useState("");
  const [confirmation, setConfirmation] = useState("");
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const unlock = mode === "unlock";

  const submit = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (busy) return;
    if (!unlock && password !== confirmation) {
      setError(tr("The recovery passwords do not match"));
      return;
    }
    setError("");
    setBusy(true);
    try {
      await onSubmit(password);
    } catch (error) {
      setError(String(error));
    } finally {
      setBusy(false);
    }
  };

  return (
    <form className="dialog" role="dialog" aria-modal="true" aria-labelledby={titleId} onSubmit={submit}
      onKeyDown={event => { if (event.key === "Escape" && !busy) onClose(); }}>
      <header className="dialog-head"><h2 id={titleId}>{tr(label(mode))}</h2></header>
      <div className="dialog-body">
        {unlock ? (
          <p className="confirm-msg">{tr("Use the recovery password set on the previous Windows account to unlock locally saved browser data.")}</p>
        ) : (
          <p className="confirm-msg">{tr("Use at least 12 characters. Keep the recovery password separately from this directory.")}</p>
        )}
        {directory && <div className="workspace-restore-preview small muted">{directory}</div>}
        <label>
          {tr("Recovery password")}
          <input type="password" value={password} onChange={event => setPassword(event.target.value)}
            autoFocus autoComplete={unlock ? "current-password" : "new-password"} required
            maxLength={1024} disabled={busy} />
        </label>
        {!unlock && (
          <label>
            {tr("Confirm recovery password")}
            <input type="password" value={confirmation} onChange={event => setConfirmation(event.target.value)}
              autoComplete="new-password" required maxLength={1024} disabled={busy} />
          </label>
        )}
        {error && (
          <div className="confirm-msg" role="alert">
            {error.split("\n").map((line, index) => <div key={index}>{tr(line)}</div>)}
          </div>
        )}
      </div>
      <footer className="dialog-foot">
        <button type="button" className="btn btn-ghost" onClick={onClose} disabled={busy}>{tr("Cancel")}</button>
        <button className="btn btn-primary" disabled={busy}>{tr(busy ? "Working…" : label(mode))}</button>
      </footer>
    </form>
  );
}
