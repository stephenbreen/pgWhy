// Shared modal for creating a new library script or editing an existing linked script inline,
// with live psql meta-command scanning via meta_scan.

import { useEffect, useState, type FormEvent } from "react";
import { ErrorNote } from "../connection/ErrorNote";
import { toAppError, type AppError } from "../lib/ipc/errors";
import * as ipc from "../lib/ipc/scripts";
import { useScriptLibrary } from "./store";

function normalizeNewPath(raw: string): string {
  const trimmed = raw.trim().replace(/^\/+/, "");
  if (!trimmed) return "";
  return /\.(sql|txt|md)$/i.test(trimmed) ? trimmed : `${trimmed}.sql`;
}

/** Close handling for a modal with typed text: a backdrop click is ignored while dirty, and
 * Cancel asks before discarding. */
function useGuardedClose(dirty: boolean, onClose: () => void) {
  const [confirming, setConfirming] = useState(false);
  return {
    confirming,
    backdrop: () => {
      if (!dirty) onClose();
    },
    cancel: () => (dirty ? setConfirming(true) : onClose()),
    keep: () => setConfirming(false),
    discard: onClose,
  };
}

function DiscardAsk({ close }: { close: ReturnType<typeof useGuardedClose> }) {
  if (!close.confirming) return null;
  return (
    <div className="txn-ask" role="alert">
      <span>Discard what you typed?</span>
      <button type="button" onClick={close.discard}>Discard</button>
      <button type="button" onClick={close.keep}>Keep editing</button>
    </div>
  );
}

export function NewScriptModal({
  folders,
  defaultFolder = "",
  sqlOnly = false,
  initialContent = "-- SQL script\n",
  onCreated,
  onClose,
}: {
  folders: string[];
  defaultFolder?: string;
  sqlOnly?: boolean;
  initialContent?: string;
  onCreated: (opened: ipc.OpenedScript) => void;
  onClose: () => void;
}) {
  const initialPath = defaultFolder ? `${defaultFolder}/` : "";
  const [path, setPath] = useState(initialPath);
  const [content, setContent] = useState(initialContent);
  const [metaCmds, setMetaCmds] = useState<ipc.MetaCommand[]>([]);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<AppError | null>(null);
  const close = useGuardedClose(path !== initialPath || content !== initialContent, onClose);

  useEffect(() => {
    const isSql = sqlOnly || !/\.(txt|md)$/i.test(path.trim());
    if (!isSql || !content.trim()) {
      setMetaCmds([]);
      return;
    }
    let cancelled = false;
    const timer = setTimeout(() => {
      void ipc
        .metaScan(content)
        .then((res) => {
          if (!cancelled) setMetaCmds(Array.isArray(res) ? res : []);
        })
        .catch(() => {
          if (!cancelled) setMetaCmds([]);
        });
    }, 150);
    return () => {
      cancelled = true;
      clearTimeout(timer);
    };
  }, [content, path, sqlOnly]);

  const onSubmit = async (e: FormEvent) => {
    e.preventDefault();
    const target = normalizeNewPath(path);
    if (!target) return;
    if (sqlOnly && !/\.sql$/i.test(target)) {
      setError({ kind: "config", class: "fix_then_retry", message: "Workflow scripts must have a .sql extension" });
      return;
    }
    setBusy(true);
    setError(null);
    try {
      const opened = await ipc.scriptSave(target, content, true);
      useScriptLibrary.getState().bump();
      onCreated(opened);
    } catch (err) {
      // workflows link to scripts by id, so replacing one changes what they run: never silently
      if (ipc.scriptExists(err)) setError({ kind: "refused", class: "fix_then_retry", message: `A script already exists at ${target}. Choose another name.` });
      else setError(toAppError(err));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="modal-backdrop" role="presentation" onClick={close.backdrop}>
      <form
        className="modal script-modal"
        role="dialog"
        aria-modal="true"
        aria-label="New script"
        onClick={(e) => e.stopPropagation()}
        onSubmit={onSubmit}
      >
        <h2>{sqlOnly ? "New SQL script in library" : "New library script"}</h2>
        <label>
          Script path {sqlOnly ? "(.sql; folders created automatically)" : "(.sql, .md, or .txt; folders created automatically)"}
          <input
            aria-label="New script path"
            className="mono"
            value={path}
            placeholder={sqlOnly ? "post/seed_test_users.sql" : "reports/daily.sql"}
            onChange={(e) => setPath(e.target.value)}
            autoFocus
            required
          />
        </label>
        {folders.length > 0 && (
          <div className="wf-param-chips">
            <span className="muted">Folders:</span>
            {folders.map((f) => (
              <button
                key={f}
                type="button"
                className="wf-chip"
                onClick={() => {
                  const base = path.split("/").pop() ?? "";
                  setPath(`${f}/${base}`);
                }}
              >
                {f}/
              </button>
            ))}
          </div>
        )}
        <label>
          Content
          <textarea
            aria-label="New script content"
            className="mono wf-sql-textarea"
            rows={8}
            value={content}
            onChange={(e) => setContent(e.target.value)}
          />
        </label>
        {metaCmds.length > 0 && (
          <div className="warn-note" role="alert">
            <strong>psql meta-commands detected:</strong>{" "}
            {metaCmds.map((m) => `${m.command} (line ${m.line})`).join(", ")}. pgWhy runs standard SQL and cannot execute psql meta-commands in the editor or workflows.
          </div>
        )}
        {error && <ErrorNote error={error} compact />}
        <DiscardAsk close={close} />
        <div className="modal-actions">
          <button type="button" onClick={close.cancel} disabled={busy}>
            Cancel
          </button>
          <button type="submit" className="primary" disabled={busy || !path.trim()}>
            Create script
          </button>
        </div>
      </form>
    </div>
  );
}

export function EditScriptModal({
  scriptId,
  onSaved,
  onClose,
}: {
  scriptId: string;
  onSaved: (info: ipc.ScriptInfo) => void;
  onClose: () => void;
}) {
  const [opened, setOpened] = useState<ipc.OpenedScript | null>(null);
  const [content, setContent] = useState("");
  const [metaCmds, setMetaCmds] = useState<ipc.MetaCommand[]>([]);
  const [loading, setLoading] = useState(true);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<AppError | null>(null);
  const [changed, setChanged] = useState(false);
  const [reloadKey, setReloadKey] = useState(0);
  const close = useGuardedClose(!!opened && content !== opened.file.content, onClose);

  useEffect(() => {
    let cancelled = false;
    setLoading(true);
    void ipc
      .scriptRead(scriptId)
      .then((res) => {
        if (!cancelled) {
          setOpened(res);
          setContent(res.file.content);
          setChanged(false);
          setError(null);
        }
      })
      .catch((err) => {
        if (!cancelled) setError(toAppError(err));
      })
      .finally(() => {
        if (!cancelled) setLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, [scriptId, reloadKey]);

  useEffect(() => {
    if (!content.trim()) {
      setMetaCmds([]);
      return;
    }
    let cancelled = false;
    const timer = setTimeout(() => {
      void ipc
        .metaScan(content)
        .then((res) => {
          if (!cancelled) setMetaCmds(Array.isArray(res) ? res : []);
        })
        .catch(() => {
          if (!cancelled) setMetaCmds([]);
        });
    }, 150);
    return () => {
      cancelled = true;
      clearTimeout(timer);
    };
  }, [content]);

  const onSubmit = async (e: FormEvent) => {
    e.preventDefault();
    setBusy(true);
    setError(null);
    try {
      if (!opened) return; // nothing loaded: writing now would replace the script with an empty string
      const info = await ipc.scriptWrite(scriptId, content, opened.file.fingerprint);
      useScriptLibrary.getState().bump();
      onSaved(info);
    } catch (err) {
      if (ipc.changedOnDisk(err)) setChanged(true);
      else setError(toAppError(err));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="modal-backdrop" role="presentation" onClick={close.backdrop}>
      <form
        className="modal script-modal"
        role="dialog"
        aria-modal="true"
        aria-label="Edit linked script"
        onClick={(e) => e.stopPropagation()}
        onSubmit={onSubmit}
      >
        <h2>Edit {opened?.info.path ?? "script"}</h2>
        {loading ? (
          <p className="muted">Loading script…</p>
        ) : !opened ? null : (
          <label>
            SQL content
            <textarea
              aria-label="Linked script SQL"
              className="mono wf-sql-textarea"
              rows={10}
              value={content}
              onChange={(e) => setContent(e.target.value)}
              autoFocus
            />
          </label>
        )}
        {metaCmds.length > 0 && (
          <div className="warn-note" role="alert">
            <strong>psql meta-commands detected:</strong>{" "}
            {metaCmds.map((m) => `${m.command} (line ${m.line})`).join(", ")}. Workflows cannot attach scripts with psql meta-commands.
          </div>
        )}
        {changed && (
          <div className="warn-note" role="alert">
            This script changed on disk since you opened it, so your edit was not saved.{" "}
            <button type="button" onClick={() => setReloadKey((k) => k + 1)}>Reload (discards my edits)</button>
          </div>
        )}
        {error && <ErrorNote error={error} compact />}
        <DiscardAsk close={close} />
        <div className="modal-actions">
          <button type="button" onClick={close.cancel} disabled={busy}>
            Cancel
          </button>
          <button type="submit" className="primary" disabled={busy || loading || !opened}>
            Save script
          </button>
        </div>
      </form>
    </div>
  );
}
