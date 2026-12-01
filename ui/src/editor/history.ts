// Local searchable query execution history (persisted in localStorage, newest first).

import { create } from "zustand";

export type QueryHistoryKind = "run" | "explain" | "explain_analyze";

export interface QueryHistoryEntry {
  id: string;
  timestamp: number;
  connectionId: string;
  connectionName: string;
  database: string;
  sql: string;
  durationMs: number;
  statements: number;
  errors: number;
  cancelled: boolean;
  kind: QueryHistoryKind;
}

const KEY = "pgwhy.queryHistory";
const MAX_ENTRIES = 250;

function load(): QueryHistoryEntry[] {
  try {
    const raw = JSON.parse(localStorage.getItem(KEY) ?? "[]");
    if (!Array.isArray(raw)) return [];
    return raw.filter(
      (e): e is QueryHistoryEntry =>
        !!e && typeof e.id === "string" && typeof e.sql === "string" && typeof e.timestamp === "number",
    );
  } catch {
    return [];
  }
}

/** Longest statement kept per entry; a bigger one (a pasted dump, say) is cut with a marker. */
export const MAX_SQL_CHARS = 20_000;

const PASSWORD_VALUE = /\bpassword\s*(?:=\s*)?(?:E?'(?:[^']|'')*'|\$([A-Za-z_]*)\$[\s\S]*?\$\1\$)/gi;

/** What is stored for a statement: passwords in role / user / user-mapping DDL are masked and very
 * long text is truncated. */
export function sanitizeSql(sql: string): string {
  let out = sql;
  if (/\b(role|user|group|mapping)\b/i.test(out)) out = out.replace(PASSWORD_VALUE, "password '***'");
  if (out.length > MAX_SQL_CHARS) out = `${out.slice(0, MAX_SQL_CHARS)}\n-- … truncated (${out.length - MAX_SQL_CHARS} more characters)`;
  return out;
}

/** Persist newest-first entries; when storage is full drop the oldest ones and retry.
 * Returns what was actually kept so the in-memory list matches the stored one. */
function save(all: QueryHistoryEntry[]): QueryHistoryEntry[] {
  let entries = all.slice(0, MAX_ENTRIES);
  for (;;) {
    try {
      localStorage.setItem(KEY, JSON.stringify(entries));
      return entries;
    } catch {
      if (entries.length <= 1) return entries; // storage unavailable: keep working in memory
      entries = entries.slice(0, Math.floor(entries.length / 2));
    }
  }
}

interface QueryHistoryState {
  entries: QueryHistoryEntry[];
  record: (entry: Omit<QueryHistoryEntry, "id" | "timestamp">) => void;
  remove: (id: string) => void;
  clear: () => void;
}

export const useQueryHistory = create<QueryHistoryState>((set) => ({
  entries: load(),
  record: (entry) =>
    set((s) => {
      const sql = sanitizeSql(entry.sql.trim());
      if (!sql) return s;
      const item: QueryHistoryEntry = {
        ...entry,
        sql,
        id: crypto.randomUUID(),
        timestamp: Date.now(),
      };
      return { entries: save([item, ...s.entries]) };
    }),
  remove: (id) =>
    set((s) => {
      return { entries: save(s.entries.filter((e) => e.id !== id)) };
    }),
  clear: () => {
    save([]);
    set({ entries: [] });
  },
}));
