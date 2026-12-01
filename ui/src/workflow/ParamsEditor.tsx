// Typed runtime parameters editor ({{param_name}}) for Workflows v2.
// Secret parameters never store a default value on disk.

import { useState } from "react";
import type * as w from "../lib/ipc/workflow";

const TOKEN = (name: string) => `{{${name}}}`;

/** Count references to a parameter: {kind:"param"} cells and {{name}} tokens in any string. */
export function countParamRefs(node: unknown, name: string): number {
  if (typeof node === "string") return node.split(TOKEN(name)).length - 1;
  if (Array.isArray(node)) return node.reduce<number>((n, x) => n + countParamRefs(x, name), 0);
  if (node && typeof node === "object") {
    const o = node as Record<string, unknown>;
    let n = o.kind === "param" && o.name === name ? 1 : 0;
    for (const [k, v] of Object.entries(o)) if (!(k === "name" && o.kind === "param")) n += countParamRefs(v, name);
    return n;
  }
  return 0;
}

/** Rewrite references from one parameter name to another. */
export function renameParamRefs<T>(node: T, from: string, to: string): T {
  const walk = (x: unknown): unknown => {
    if (typeof x === "string") return x.split(TOKEN(from)).join(TOKEN(to));
    if (Array.isArray(x)) return x.map(walk);
    if (x && typeof x === "object") {
      const o = x as Record<string, unknown>;
      const out: Record<string, unknown> = {};
      for (const [k, v] of Object.entries(o)) out[k] = o.kind === "param" && k === "name" && v === from ? to : walk(v);
      return out;
    }
    return x;
  };
  return walk(node) as T;
}

const PARAM_KINDS: { value: w.ParamType; label: string }[] = [
  { value: "text", label: "Text" },
  { value: "number", label: "Number" },
  { value: "file_path", label: "File path" },
  { value: "secret", label: "Secret (never saved)" },
];

export function ParamsEditor({
  params,
  steps = [],
  onChange,
  onRenameRefs,
}: {
  params: w.WorkflowParam[];
  steps?: w.WorkflowStep[];
  onChange: (next: w.WorkflowParam[]) => void;
  /** update references to a renamed parameter in the steps */
  onRenameRefs?: (from: string, to: string) => void;
}) {
  // a rename is offered once the name field loses focus, not on every keystroke
  const [focusName, setFocusName] = useState<{ idx: number; name: string } | null>(null);
  const [offer, setOffer] = useState<{ from: string; to: string; count: number } | null>(null);
  const update = (index: number, patch: Partial<w.WorkflowParam>) => {
    const next = params.map((p, i) => {
      if (i !== index) return p;
      const merged = { ...p, ...patch };
      if (merged.kind === "secret") merged.default = null;
      return merged;
    });
    onChange(next);
  };

  const addParam = () => {
    const base = "param";
    let n = params.length + 1;
    let name = `${base}_${n}`;
    while (params.some((p) => p.name === name)) {
      n += 1;
      name = `${base}_${n}`;
    }
    onChange([
      ...params,
      { name, label: "", description: null, kind: "text", required: true, default: null },
    ]);
  };

  const remove = (index: number) => onChange(params.filter((_, i) => i !== index));

  return (
    <div className="wf-params">
      <div className="wf-section-head">
        <span className="muted">
          Reference declared parameters as <code className="mono">{"{{name}}"}</code> in visual steps or SQL. Secret values are entered at run time and never written to disk.
        </span>
        <button type="button" onClick={addParam}>
          + Add parameter
        </button>
      </div>
      {offer && (
        <div className="editor-banner" role="alert">
          <span>
            {offer.count} {offer.count === 1 ? "reference" : "references"} in steps still use <code className="mono">{TOKEN(offer.from)}</code>.
          </span>
          <button
            type="button"
            onClick={() => {
              onRenameRefs?.(offer.from, offer.to);
              setOffer(null);
            }}
          >
            Update to {TOKEN(offer.to)}
          </button>
          <button type="button" onClick={() => setOffer(null)}>Leave as is</button>
        </div>
      )}
      {params.length === 0 ? (
        <p className="muted wf-empty-hint">No runtime parameters declared.</p>
      ) : (
        <div className="wf-param-list">
          {params.map((p, idx) => (
            <div key={idx} className="wf-param-row">
              <label className="wf-param-name">
                Name
                <input
                  aria-label={`Parameter ${idx + 1} name`}
                  className="mono"
                  value={p.name}
                  placeholder="test_password"
                  onFocus={() => setFocusName({ idx, name: p.name })}
                  onBlur={() => {
                    if (!onRenameRefs || !focusName || focusName.idx !== idx) return;
                    const from = focusName.name;
                    setFocusName(null);
                    if (!from || !p.name || from === p.name) return;
                    const count = countParamRefs(steps, from);
                    if (count > 0) setOffer({ from, to: p.name, count });
                  }}
                  onChange={(e) => update(idx, { name: e.target.value })}
                  required
                />
              </label>
              <label className="wf-param-label">
                Label
                <input
                  aria-label={`Parameter ${idx + 1} label`}
                  value={p.label ?? ""}
                  placeholder="Optional prompt label"
                  onChange={(e) => update(idx, { label: e.target.value || null })}
                />
              </label>
              <label className="wf-param-kind">
                Type
                <select
                  aria-label={`Parameter ${idx + 1} type`}
                  value={p.kind}
                  onChange={(e) => update(idx, { kind: e.target.value as w.ParamType })}
                >
                  {PARAM_KINDS.map((k) => (
                    <option key={k.value} value={k.value}>
                      {k.label}
                    </option>
                  ))}
                </select>
              </label>
              <label className="wf-param-default">
                Default
                {p.kind === "secret" ? (
                  <input
                    aria-label={`Parameter ${idx + 1} default`}
                    value=""
                    disabled
                    placeholder="prompted at run time"
                  />
                ) : (
                  <input
                    aria-label={`Parameter ${idx + 1} default`}
                    value={p.default ?? ""}
                    placeholder={p.kind === "number" ? "0" : "optional default"}
                    onChange={(e) => update(idx, { default: e.target.value || null })}
                  />
                )}
              </label>
              <label className="check wf-param-req">
                <input
                  type="checkbox"
                  checked={p.required}
                  onChange={(e) => update(idx, { required: e.target.checked })}
                />
                Required
              </label>
              <button
                type="button"
                className="icon"
                aria-label={`Remove parameter ${p.name || idx + 1}`}
                title="Remove parameter"
                onClick={() => remove(idx)}
              >
                ✕
              </button>
            </div>
          ))}
        </div>
      )}
    </div>
  );
}
