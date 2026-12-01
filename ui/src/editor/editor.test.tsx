import { act, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { mockIPC } from "@tauri-apps/api/mocks";
import { beforeAll, beforeEach, describe, expect, it } from "vitest";
import { App } from "../app/App";
import { registerTab } from "../app/registry";
import { EditorView } from "@codemirror/view";
import { requestCloseAll, useWorkspace } from "../app/workspace";
import { useConnections } from "../connection/store";
import type { ConnectionEntry } from "../lib/ipc/connections";
import type { QueryEvent } from "../lib/ipc/query";
import { TOGGLE_RESULTS_EVENT } from "../app/keys";
import { EditorTab, openEditorTab } from "./EditorTab";
import { useQueryHistory } from "./history";
import { useEditors } from "./store";

const ws0 = useWorkspace.getState();
const conn0 = useConnections.getState();

const entry: ConnectionEntry = {
  id: "c1", name: "Local dev", host: "localhost", port: 5432, database: "app", user: "me",
  maintenance_db: "postgres", sslmode: "prefer", env_tag: "local", password_saved: true,
};

type Emit = (ev: QueryEvent) => void;

const finished = (o: Partial<Extract<QueryEvent, { type: "finished" }>> = {}): QueryEvent => ({
  type: "finished", statements: 1, succeeded: 1, errors: 0, skipped: 0, cancelled: false,
  connection_lost: false, transaction_lost: false, txn: "idle", duration_ms: 4, ...o,
});

function backend(onRun?: (emit: Emit, args: Record<string, unknown>) => void) {
  const calls: { cmd: string; args: Record<string, unknown> }[] = [];
  mockIPC((cmd, args) => {
    const a = args as Record<string, unknown>;
    calls.push({ cmd, args: a });
    switch (cmd) {
      case "editor_open":
        return { handle: 7, connection_id: "c1", database: "app", purpose: "editor_tab", server_version_num: 160000, backend_pid: 9, tls: "plaintext" };
      case "editor_run": {
        const ch = a.events as { onmessage: Emit };
        onRun?.((ev) => ch.onmessage(ev), a);
        return null;
      }
      default:
        return null;
    }
  });
  return calls;
}

beforeAll(() => {
  // CodeMirror measures text; jsdom has no layout
  Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
  Range.prototype.getBoundingClientRect = () => new DOMRect();
});

beforeEach(() => {
  useWorkspace.setState(ws0, true);
  useConnections.setState({ ...conn0, entries: [entry], loaded: true }, true);
  useEditors.setState({ tabs: {} });
  useQueryHistory.getState().clear();
  registerTab("editor", EditorTab);
});

describe("editor tab", () => {
  it("is bound to its connection from creation and shows the env tag", async () => {
    const calls = backend();
    render(<App />);
    act(() => void openEditorTab("c1", "app", { text: "select 1" }));
    const toolbar = await screen.findByRole("toolbar", { name: "Editor" });
    expect(within(toolbar).getByLabelText("Run against connection")).toHaveDisplayValue("Local dev");
    expect(within(toolbar).getByLabelText("Database")).toHaveValue("app");
    expect(within(toolbar).getByText("Local")).toHaveClass("tag-pill");
    expect(screen.getByRole("tab", { name: /Query/ })).toHaveAttribute("data-tag", "local");
    expect(calls.find((c) => c.cmd === "editor_open")?.args).toMatchObject({ connectionId: "c1", database: "app" });
  });

  it("switching the connection rebinds the tab and reopens on the new target", async () => {
    const user = userEvent.setup();
    useConnections.setState({ entries: [entry, { ...entry, id: "c2", name: "Staging", env_tag: "staging", database: "stage" }] });
    const calls = backend();
    render(<App />);
    act(() => void openEditorTab("c1", "app", { text: "select 1" }));
    const toolbar = await screen.findByRole("toolbar", { name: "Editor" });
    await user.selectOptions(within(toolbar).getByLabelText("Run against connection"), "Staging");
    const opens = calls.filter((c) => c.cmd === "editor_open");
    expect(opens.at(-1)?.args).toMatchObject({ connectionId: "c2", database: "stage" });
    expect(screen.getByRole("tab", { name: /Query/ })).toHaveAttribute("data-tag", "staging");
  });

  it("saves an untitled buffer into the library under a chosen name", async () => {
    const user = userEvent.setup();
    const calls = backend();
    mockIPC((cmd, args) => {
      calls.push({ cmd, args: args as Record<string, unknown> });
      if (cmd === "script_save")
        return { info: { id: "s1", path: "daily.sql", name: "daily", folder: "", tags: [], fingerprint: { sha256: "x", size: 1, modified_ms: 1 }, missing: false }, path: "/lib/daily.sql", file: { content: "select 1", fingerprint: { sha256: "x", size: 1, modified_ms: 1 } } };
      if (cmd === "editor_open") return { handle: 1, connection_id: "c1", database: "app", purpose: "editor_tab", server_version_num: 160000, backend_pid: 1, tls: "plaintext" };
      return null;
    });
    render(<App />);
    act(() => void openEditorTab("c1", "app", { text: "select 1" }));
    await user.click(await screen.findByRole("button", { name: /^Save/ }));
    const input = await screen.findByLabelText("Script path");
    await user.clear(input);
    await user.type(input, "daily{Enter}");
    expect(calls.find((c) => c.cmd === "script_save")?.args).toMatchObject({ path: "daily", content: "select 1" });
    expect(await screen.findByRole("tab", { name: /daily/ })).toBeInTheDocument();
  });

  it("runs the buffer and shows results, messages and notices", async () => {
    const user = userEvent.setup();
    const calls = backend((emit) => {
      emit({ type: "statement_started", index: 0, from: 0, to: 8 });
      emit({ type: "notice", index: 0, notice: { severity: "NOTICE", code: "00000", message: "hello from plpgsql" } });
      emit({ type: "statement_done", index: 0, command: "SELECT", rows_affected: 1, duration_ms: 3, truncated: false });
      emit(finished());
    });
    render(<App />);
    act(() => void openEditorTab("c1", "app", { text: "select 'é'; " }));
    await user.click(await screen.findByRole("button", { name: /Run/ }));
    const run = calls.find((c) => c.cmd === "editor_run")!;
    expect(run.args).toMatchObject({ sql: "select 'é'; ", from: 0, to: 13, policy: "stop" }); // byte range
    const messages = await screen.findByRole("list", { name: "Messages" });
    expect(messages).toHaveTextContent("SELECT — 1 row (3 ms)");
    expect(messages).toHaveTextContent("NOTICE: hello from plpgsql");
    expect(screen.getByText(/1 statement, 0 errors/)).toBeInTheDocument();
  });

  it("tracks the transaction and asks before closing a tab with one open", async () => {
    const user = userEvent.setup();
    const calls = backend((emit) => {
      emit({ type: "txn", status: "in_transaction" });
      emit(finished({ txn: "in_transaction" }));
    });
    render(<App />);
    act(() => void openEditorTab("c1", "app", { text: "begin" }));
    await user.click(await screen.findByRole("button", { name: /Run/ }));
    expect(await screen.findByRole("status", { name: "Transaction state" })).toHaveTextContent("in transaction");

    await user.click(screen.getByRole("button", { name: /Close Query/ }));
    const ask = await screen.findByRole("alert");
    expect(ask).toHaveTextContent("open transaction");
    expect(screen.getByRole("tab", { name: /Query/ })).toBeInTheDocument(); // not closed yet
    await user.click(within(ask).getByRole("button", { name: "Roll back" }));
    expect(calls.find((c) => c.cmd === "editor_close")?.args).toMatchObject({ txn: "rollback" });
    expect(screen.queryByRole("tab", { name: /Query/ })).not.toBeInTheDocument();
  });

  it("keep-open leaves the tab and its transaction alone", async () => {
    const user = userEvent.setup();
    const calls = backend((emit) => {
      emit({ type: "txn", status: "in_transaction" });
      emit(finished({ txn: "in_transaction" }));
    });
    render(<App />);
    act(() => void openEditorTab("c1", "app", { text: "begin" }));
    await user.click(await screen.findByRole("button", { name: /Run/ }));
    await screen.findByText("in transaction");
    await user.click(screen.getByRole("button", { name: /Close Query/ }));
    await user.click(await screen.findByRole("button", { name: "Keep open" }));
    expect(screen.getByRole("tab", { name: /Query/ })).toBeInTheDocument();
    expect(calls.some((c) => c.cmd === "editor_close")).toBe(false);
  });

  it("errors land in messages and connection loss offers reconnect with the text kept", async () => {
    const user = userEvent.setup();
    backend((emit) => {
      emit({ type: "error", index: 0, error: { kind: "sql", class: "fix_then_retry", message: 'syntax error at or near "frm"', sqlstate: "42601", position: 9 } });
      emit(finished({ errors: 1, succeeded: 0, connection_lost: true }));
    });
    render(<App />);
    act(() => void openEditorTab("c1", "app", { text: "select 1 frm t" }));
    await user.click(await screen.findByRole("button", { name: /Run/ }));
    expect(await screen.findByRole("list", { name: "Messages" })).toHaveTextContent('syntax error at or near "frm"');
    expect(screen.getByText(/SQLSTATE 42601/)).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Reconnect" })).toBeInTheDocument();
    expect(document.querySelector(".cm-content")?.textContent).toContain("select 1 frm t");
  });

  it("shows an inline warning banner when the SQL buffer contains psql meta-commands", async () => {
    mockIPC((cmd) => {
      if (cmd === "editor_open")
        return { handle: 7, connection_id: "c1", database: "app", purpose: "editor_tab", server_version_num: 160000, backend_pid: 9, tls: "plaintext" };
      if (cmd === "meta_scan")
        return [{ command: "\\c", line: 1, column: 1, offset: 0, text: "\\c prod", position: "line_start" }];
      return null;
    });
    render(<App />);
    act(() => void openEditorTab("c1", "app", { text: "\\c prod\nSELECT 1;" }));
    const banner = await screen.findByRole("status", { name: "psql meta-command warning" });
    expect(banner).toHaveTextContent(/\\c \(line 1\)/);
  });

  it("renders a visual EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON) plan tree and toggles raw JSON", async () => {
    const user = userEvent.setup();
    const calls: { cmd: string; args: Record<string, unknown> }[] = [];
    mockIPC((cmd, args) => {
      calls.push({ cmd, args: args as Record<string, unknown> });
      if (cmd === "editor_open")
        return { handle: 7, connection_id: "c1", database: "app", purpose: "editor_tab", server_version_num: 160000, backend_pid: 9, tls: "plaintext" };
      if (cmd === "editor_explain") {
        return {
          analyze: true,
          buffers: true,
          rolled_back: true,
          statement: "SELECT * FROM users JOIN orders ON orders.user_id = users.id",
          duration_ms: 14.5,
          plan: [
            {
              "Planning Time": 0.42,
              "Execution Time": 12.3,
              Plan: {
                "Node Type": "Hash Join",
                "Join Type": "Inner",
                "Hash Cond": "(orders.user_id = users.id)",
                "Startup Cost": 1.0,
                "Total Cost": 45.2,
                "Plan Rows": 10,
                "Actual Rows": 250,
                "Actual Loops": 1,
                "Actual Total Time": 11.8,
                "Shared Hit Blocks": 90,
                "Shared Read Blocks": 10,
                Plans: [
                  {
                    "Node Type": "Seq Scan",
                    Schema: "public",
                    "Relation Name": "orders",
                    "Startup Cost": 0,
                    "Total Cost": 30.0,
                    "Plan Rows": 100,
                    "Actual Rows": 250,
                    "Actual Loops": 1,
                    "Actual Total Time": 8.0,
                  },
                  {
                    "Node Type": "Index Scan",
                    Schema: "public",
                    "Relation Name": "users",
                    "Index Name": "users_pkey",
                    "Startup Cost": 0.15,
                    "Total Cost": 8.2,
                    "Plan Rows": 10,
                    "Actual Rows": 10,
                    "Actual Loops": 1,
                    "Actual Total Time": 1.2,
                  },
                ],
              },
            },
          ],
        };
      }
      return null;
    });

    render(<App />);
    act(() => void openEditorTab("c1", "app", { text: "SELECT * FROM users JOIN orders ON orders.user_id = users.id;" }));
    await user.click(await screen.findByRole("button", { name: "Analyze" }));

    expect(calls.find((c) => c.cmd === "editor_explain")?.args).toMatchObject({
      analyze: true,
      buffers: true,
      rollback: true,
    });

    const tree = await screen.findByRole("list", { name: "Plan tree" });
    expect(tree).toHaveTextContent("Hash Join (Inner)");
    expect(tree).toHaveTextContent("Seq Scan");
    expect(tree).toHaveTextContent("users_pkey");
    expect(tree).toHaveTextContent(/25\.0× underestimated/);
    expect(screen.getByText(/rolled back/)).toBeInTheDocument();
    expect(screen.getByText(/90% cache/)).toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "JSON" }));
    expect(screen.queryByRole("list", { name: "Plan tree" })).not.toBeInTheDocument();
    expect(screen.getByText(/"Node Type": "Hash Join"/)).toBeInTheDocument();
  });

  it("ANALYZE with a transaction open asks first, then retries with inTransactionOk", async () => {
    const user = userEvent.setup();
    const calls: { cmd: string; args: Record<string, unknown> }[] = [];
    mockIPC((cmd, args) => {
      calls.push({ cmd, args: args as Record<string, unknown> });
      if (cmd === "editor_open")
        return { handle: 7, connection_id: "c1", database: "app", purpose: "editor_tab", server_version_num: 160000, backend_pid: 9, tls: "plaintext" };
      if (cmd === "editor_explain") {
        if (!(args as Record<string, unknown>).inTransactionOk)
          throw { kind: "refused", class: "fix_then_retry", message: "txn open", data: { code: "analyze_in_transaction" } };
        return { analyze: true, buffers: true, rolled_back: false, statement: "SELECT 1", duration_ms: 1, plan: [{ Plan: { "Node Type": "Result" } }] };
      }
      return null;
    });
    render(<App />);
    act(() => void openEditorTab("c1", "app", { text: "SELECT 1;" }));
    await user.click(await screen.findByRole("button", { name: "Analyze" }));
    expect(await screen.findByText(/will really run the statement inside it/)).toBeInTheDocument();
    expect(calls.filter((c) => c.cmd === "editor_explain")).toHaveLength(1);
    await user.click(screen.getByRole("button", { name: "Run ANALYZE in transaction" }));
    expect(await screen.findByRole("list", { name: "Plan tree" })).toBeInTheDocument();
    expect(calls.filter((c) => c.cmd === "editor_explain")[1].args).toMatchObject({ inTransactionOk: true });
  });

  it("records executed queries in searchable History and loads them back into the editor", async () => {
    const user = userEvent.setup();
    backend((emit) => {
      emit({ type: "statement_done", index: 0, command: "SELECT", rows_affected: 1, duration_ms: 5, truncated: false });
      emit(finished());
    });
    render(<App />);
    act(() => void openEditorTab("c1", "app", { text: "SELECT count(*) FROM public.users;" }));
    await user.click(await screen.findByRole("button", { name: /Run/ }));
    await screen.findByText(/1 statement, 0 errors/);

    await user.click(screen.getByRole("tab", { name: /History/ }));
    const search = await screen.findByLabelText("Search query history");
    expect(screen.getByText("SELECT count(*) FROM public.users;")).toBeInTheDocument();

    await user.type(search, "nonexistent");
    expect(screen.getByText("No matching history entries.")).toBeInTheDocument();
    await user.clear(search);
    await user.click(screen.getByRole("button", { name: "Load" }));
    expect(document.querySelector(".cm-content")?.textContent).toContain("SELECT count(*) FROM public.users;");
  });

  it("loading from History asks before replacing unsaved edits", async () => {
    const user = userEvent.setup();
    backend((emit) => {
      emit({ type: "statement_done", index: 0, command: "SELECT", rows_affected: 1, duration_ms: 5, truncated: false });
      emit(finished());
    });
    render(<App />);
    act(() => void openEditorTab("c1", "app", { text: "SELECT 42;" }));
    await user.click(await screen.findByRole("button", { name: /Run/ }));
    await screen.findByText(/1 statement, 0 errors/);
    const tabId = Object.keys(useEditors.getState().tabs)[0];
    act(() => useEditors.getState().patch(tabId, { dirty: true }));
    await user.click(screen.getByRole("tab", { name: /History/ }));
    await user.click(await screen.findByRole("button", { name: "Load" }));
    // same text as the buffer: nothing to lose, so no prompt; edit it, then load again
    act(() => {
      const view = EditorView.findFromDOM(document.querySelector<HTMLElement>(".cm-content")!)!;
      view.dispatch({ changes: { from: 0, to: view.state.doc.length, insert: "SELECT my_unsaved;" } });
    });
    await user.click(screen.getByRole("button", { name: "Load" }));
    expect(await screen.findByText(/Your unsaved edits will be lost/)).toBeInTheDocument();
    expect(document.querySelector(".cm-content")?.textContent).toContain("my_unsaved");
    await user.click(screen.getByRole("button", { name: "Replace" }));
    expect(document.querySelector(".cm-content")?.textContent).toContain("SELECT 42;");
  });

  it("toggles the results pane via Ctrl+R event and renders a horizontal resize splitter", async () => {
    const user = userEvent.setup();
    backend((emit) => {
      emit(finished());
    });
    render(<App />);
    act(() => void openEditorTab("c1", "app", { text: "SELECT 1;" }));
    expect(await screen.findByRole("separator", { name: "Resize editor and results" })).toBeInTheDocument();
    expect(screen.getByRole("tablist", { name: "Results" })).toBeInTheDocument();

    act(() => {
      window.dispatchEvent(new CustomEvent(TOGGLE_RESULTS_EVENT));
    });
    expect(screen.queryByRole("tablist", { name: "Results" })).not.toBeInTheDocument();

    // Running automatically expands the collapsed results pane again.
    await user.click(screen.getByRole("button", { name: /Run/ }));
    expect(await screen.findByRole("tablist", { name: "Results" })).toBeInTheDocument();
  });

  // typing into the real CodeMirror document
  const typeInto = (text: string) =>
    act(() => {
      const view = EditorView.findFromDOM([...document.querySelectorAll<HTMLElement>(".cm-content")].at(-1)!)!;
      view.dispatch({ changes: { from: view.state.doc.length, insert: text } });
    });

  it("asks Save / Discard / Cancel before closing a tab with unsaved text", async () => {
    const user = userEvent.setup();
    const calls = backend();
    render(<App />);
    act(() => void openEditorTab("c1", "app", { text: "select 1" }));
    await screen.findByRole("toolbar", { name: "Editor" });
    await typeInto(" -- edited");

    await user.click(screen.getByRole("button", { name: /Close Query/ }));
    const ask = await screen.findByRole("alert");
    expect(ask).toHaveTextContent("unsaved changes");
    await user.click(within(ask).getByRole("button", { name: "Cancel" }));
    expect(screen.getByRole("tab", { name: /Query/ })).toBeInTheDocument();
    expect(calls.some((c) => c.cmd === "editor_close")).toBe(false);

    await user.click(screen.getByRole("button", { name: /Close Query/ }));
    await user.click(within(await screen.findByRole("alert")).getByRole("button", { name: "Discard" }));
    expect(screen.queryByRole("tab", { name: /Query/ })).not.toBeInTheDocument();
    expect(calls.some((c) => c.cmd === "editor_close")).toBe(true);
  });

  it("an empty untitled tab closes without asking, even after typing and deleting", async () => {
    const user = userEvent.setup();
    backend();
    render(<App />);
    act(() => void openEditorTab("c1", "app"));
    await screen.findByRole("toolbar", { name: "Editor" });
    await typeInto("x");
    act(() => {
      const view = EditorView.findFromDOM([...document.querySelectorAll<HTMLElement>(".cm-content")].at(-1)!)!;
      view.dispatch({ changes: { from: 0, to: view.state.doc.length, insert: "" } });
    });
    await user.click(screen.getByRole("button", { name: /Close Query/ }));
    expect(screen.queryByRole("tab", { name: /Query/ })).not.toBeInTheDocument();
  });

  it("Save in the close prompt saves a library script and then closes", async () => {
    const user = userEvent.setup();
    const calls = backend();
    mockIPC((cmd, args) => {
      calls.push({ cmd, args: args as Record<string, unknown> });
      if (cmd === "editor_open") return { handle: 7, connection_id: "c1", database: "app", purpose: "editor_tab", server_version_num: 160000, backend_pid: 9, tls: "plaintext" };
      if (cmd === "script_write") return { sha256: "y", size: 2, modified_ms: 2 };
      return null;
    });
    render(<App />);
    act(() => void openEditorTab("c1", "app", { text: "select 1", scriptId: "s1", filePath: "/lib/a.sql" }));
    await screen.findByRole("toolbar", { name: "Editor" });
    await typeInto(";");
    await user.click(screen.getByRole("button", { name: /Close Query/ }));
    await user.click(within(await screen.findByRole("alert")).getByRole("button", { name: "Save" }));
    expect(calls.find((c) => c.cmd === "script_write")?.args).toMatchObject({ content: "select 1;" });
    expect(screen.queryByRole("tab", { name: /Query/ })).not.toBeInTheDocument();
  });

  it("text typed while a save is in flight keeps the tab dirty", async () => {
    const user = userEvent.setup();
    let release!: () => void;
    const gate = new Promise<void>((r) => (release = r));
    mockIPC((cmd) => {
      if (cmd === "editor_open") return { handle: 7, connection_id: "c1", database: "app", purpose: "editor_tab", server_version_num: 160000, backend_pid: 9, tls: "plaintext" };
      if (cmd === "script_write") return gate.then(() => ({ sha256: "y", size: 2, modified_ms: 2 }));
      return null;
    });
    render(<App />);
    act(() => void openEditorTab("c1", "app", { text: "select 1", scriptId: "s1", filePath: "/lib/a.sql" }));
    await screen.findByRole("toolbar", { name: "Editor" });
    await typeInto(";");
    await user.click(screen.getByRole("button", { name: /^Save/ }));
    await typeInto(" -- more");
    await act(async () => release());
    expect(screen.getByRole("button", { name: /^Save/ })).toHaveTextContent("Save •");
  });

  it("a save over a file changed on disk asks first, and Keep mine then replaces it", async () => {
    const user = userEvent.setup();
    const loaded = { sha256: "a", size: 8, modified_ms: 1 };
    const theirs = { sha256: "b", size: 9, modified_ms: 2 };
    const writes: Record<string, unknown>[] = [];
    mockIPC((cmd, args) => {
      if (cmd === "editor_open") return { handle: 7, connection_id: "c1", database: "app", purpose: "editor_tab", server_version_num: 160000, backend_pid: 9, tls: "plaintext" };
      if (cmd === "file_write") {
        const a = args as { expected: { sha256: string } | null };
        writes.push(a as Record<string, unknown>);
        if (a.expected?.sha256 !== "b") throw { kind: "refused", class: "fatal", message: "changed", data: { code: "changed_on_disk", current: theirs } };
        return { sha256: "c", size: 9, modified_ms: 3 };
      }
      return null;
    });
    render(<App />);
    act(() => void openEditorTab("c1", "app", { text: "select 1", filePath: "/tmp/a.sql", fingerprint: loaded }));
    await screen.findByRole("toolbar", { name: "Editor" });
    await typeInto(";");
    await user.click(screen.getByRole("button", { name: /^Save/ }));
    const banner = await screen.findByText("This file changed on disk.");
    expect(writes[0]).toMatchObject({ expected: loaded });
    expect(screen.getByRole("button", { name: /^Save/ })).toHaveTextContent("Save •");
    await user.click(within(banner.parentElement!).getByRole("button", { name: "Keep mine" }));
    await user.click(screen.getByRole("button", { name: /^Save/ }));
    await waitFor(() => expect(screen.getByRole("button", { name: /^Save/ })).not.toHaveTextContent("•"));
    expect(writes[1]).toMatchObject({ expected: theirs, content: "select 1;" });
  });

  it("an aborted close-all leaves earlier tabs and their text intact", async () => {
    const user = userEvent.setup();
    const calls = backend();
    render(<App />);
    act(() => void openEditorTab("c1", "app", { text: "select 'first'" }));
    await screen.findByRole("toolbar", { name: "Editor" });
    act(() => void openEditorTab("c1", "app", { text: "select 'second'" }));
    await waitFor(() => expect(document.querySelectorAll(".cm-content")).toHaveLength(2));
    await typeInto(" -- dirty"); // the second tab; the first stays clean and agrees to close
    let result: Promise<boolean>;
    act(() => {
      result = requestCloseAll();
    });
    await user.click(within(await screen.findByRole("alert")).getByRole("button", { name: "Cancel" }));
    expect(await result!).toBe(false);
    expect(calls.some((c) => c.cmd === "editor_close")).toBe(false);
    expect(Object.keys(useEditors.getState().tabs)).toHaveLength(2);
    expect(screen.getAllByRole("tab", { name: /Query/ })).toHaveLength(2);
  });

  it("the database box goes back to the bound database when the rebind is declined", async () => {
    const user = userEvent.setup();
    backend((emit) => {
      emit({ type: "txn", status: "in_transaction" });
      emit(finished({ txn: "in_transaction" }));
    });
    render(<App />);
    act(() => void openEditorTab("c1", "app", { text: "begin" }));
    await user.click(await screen.findByRole("button", { name: /Run/ }));
    await screen.findByText("in transaction");
    const box = screen.getByLabelText("Database");
    await user.clear(box);
    await user.type(box, "other{Enter}");
    await user.click(await screen.findByRole("button", { name: "Keep open" }));
    expect(box).toHaveValue("app");
  });
});
