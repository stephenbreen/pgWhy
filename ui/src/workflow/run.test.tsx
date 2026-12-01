import { act, render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { mockIPC } from "@tauri-apps/api/mocks";
import { emit } from "@tauri-apps/api/event";
import { beforeEach, describe, expect, it } from "vitest";
import { App } from "../app/App";
import { useWorkspace } from "../app/workspace";
import type { PreflightReport, RunRecord, RunEvent } from "../lib/ipc/runs";
import { initWorkflow } from "./index";
import { openRunTab } from "./RunTab";

const ws0 = useWorkspace.getState();

const conf = (o = {}) => ({
  target_db: "shop", target_server_label: "localhost:5432", target_tag: "local", strategy: "staging_swap", create_mode: false,
  source_label: "Shop production (db.shop.io:5432)", source_db: "shop", staging_db: "shop_staging_20261009_101500",
  warnings: ["1 editor tab(s) have an open transaction on shop; the swap rolls it back"], remembered: false, can_remember: false, fingerprint: "fp", ...o,
});

const okChecks = [
  { id: "tools", label: "Client tools", status: "ok", message: "pg_dump 16.15" },
  { id: "disk_space", label: "Disk space", status: "warn", message: "could not check free space on the target", hint: "the target runs in Docker" },
];

const record = (o: Partial<RunRecord> = {}): RunRecord => ({
  run_id: "run1", workflow_id: "w1", workflow_name: "Refresh shop", started_at: "2026-10-09T09:00:00Z", status: "running",
  strategy: "staging_swap", create_mode: false,
  source: { connection_id: "c-prod", connection_name: "Shop production", host: "db", port: 5432, database: "shop", env_tag: "production" },
  target: { connection_id: "c-local", connection_name: "Local", host: "localhost", port: 5432, database: "shop", env_tag: "local" },
  steps: [
    { step: "dump", label: "Back up source", status: "running", output_tail: [] },
    { step: "restore", label: "Restore into staging", status: "pending", output_tail: [] },
    { step: "swap", label: "Swap", status: "pending", output_tail: [] },
  ],
  renames_completed: 0, failed_items: [], actions: [], warnings: [], ...o,
});

function backend(report: PreflightReport, opts: { secretFirst?: boolean } = {}) {
  const calls: { cmd: string; args: Record<string, unknown> }[] = [];
  let needSecret = !!opts.secretFirst;
  let current = record();
  let getHook: (() => Promise<RunRecord>) | null = null;
  mockIPC(
    (cmd, args) => {
      const a = args as Record<string, unknown>;
      calls.push({ cmd, args: a });
      switch (cmd) {
        case "workflow_preflight":
          return needSecret
            ? { ...report, missing_secrets: [{ connection_id: "c-prod", connection_name: "Shop production", kind: "ssh_key_passphrase", reason: "missing" }] }
            : report;
        case "workflow_provide_secret":
          needSecret = false;
          return null;
        case "workflow_start":
          return "run1";
        case "run_get":
          return getHook ? getHook() : current;
        case "run_action":
          current = { ...current, status: "succeeded", headline: "Rolled back", actions: [] };
          return current;
        default:
          return null;
      }
    },
    { shouldMockEvents: true },
  );
  return { calls, set: (r: RunRecord) => (current = r), hookGet: (f: (() => Promise<RunRecord>) | null) => (getHook = f) };
}

async function event(ev: RunEvent) {
  await act(async () => {
    await emit("workflow-event", ev);
  });
}

beforeEach(() => {
  useWorkspace.setState(ws0, true);
  initWorkflow();
});

describe("refresh run view", () => {
  it("asks one confirmation naming the exact target, server and strategy, with warnings", async () => {
    const user = userEvent.setup();
    const { calls } = backend({ ticket: "t1", checks: okChecks as PreflightReport["checks"], confirmation: conf() as PreflightReport["confirmation"], missing_secrets: [] });
    render(<App />);
    act(() => openRunTab({ workflowId: "w1", workflowName: "Refresh shop" }));
    const box = await screen.findByRole("region", { name: "Confirmation" });
    expect(box).toHaveTextContent("Replace shop on localhost:5432");
    expect(within(box).getByText("Local")).toHaveClass("tag-pill");
    expect(box).toHaveTextContent("restores into shop_staging_20261009_101500 first");
    expect(box).toHaveTextContent("open transaction on shop; the swap rolls it back");
    expect(screen.getByRole("region", { name: "Checks" })).toHaveTextContent("could not check free space");
    await user.click(within(box).getByRole("button", { name: "Replace shop" }));
    expect(calls.find((c) => c.cmd === "workflow_start")?.args).toEqual({ ticket: "t1", fingerprint: "fp", remember: false });
  });

  it("drop-first says a failure leaves no local database; failing checks block the run", async () => {
    backend({
      ticket: "t1",
      checks: [{ id: "prepared_xacts", label: "Prepared transactions", status: "fail", message: "shop has prepared transaction 'tx1'", fixes: [{ kind: "rollback_prepared", database: "shop", gid: "tx1" }] }],
      confirmation: conf({ strategy: "drop_first" }) as PreflightReport["confirmation"],
      missing_secrets: [],
    });
    render(<App />);
    act(() => openRunTab({ workflowId: "w1", workflowName: "Refresh shop" }));
    const box = await screen.findByRole("region", { name: "Confirmation" });
    expect(box).toHaveTextContent("A failed run will leave no local database");
    expect(within(box).getByRole("button", { name: "Replace shop" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "Roll back prepared transaction tx1" })).toBeInTheDocument();
  });

  it("prompts for a missing SSH passphrase before the confirmation can run", async () => {
    const user = userEvent.setup();
    const { calls } = backend({ ticket: "t1", checks: [], confirmation: conf() as PreflightReport["confirmation"], missing_secrets: [] }, { secretFirst: true });
    render(<App />);
    act(() => openRunTab({ workflowId: "w1", workflowName: "Refresh shop" }));
    const input = await screen.findByLabelText("SSH key passphrase for Shop production");
    expect(screen.getByRole("button", { name: "Replace shop" })).toBeDisabled();
    await user.type(input, "secret");
    await user.click(screen.getByRole("button", { name: "Use" }));
    expect(calls.find((c) => c.cmd === "workflow_provide_secret")?.args).toEqual({ connectionId: "c-prod", kind: "ssh_key_passphrase", value: "secret", persist: false });
    expect(await screen.findByRole("button", { name: "Replace shop" })).toBeEnabled();
  });

  it("a remembered confirmation runs without asking", async () => {
    const { calls } = backend({ ticket: "t1", checks: [], confirmation: conf({ remembered: true }) as PreflightReport["confirmation"], missing_secrets: [] });
    render(<App />);
    act(() => openRunTab({ workflowId: "w1", workflowName: "Refresh shop" }));
    await screen.findByRole("list", { name: "Steps" });
    expect(calls.some((c) => c.cmd === "workflow_start")).toBe(true);
    expect(screen.queryByRole("region", { name: "Confirmation" })).not.toBeInTheDocument();
  });

  it("shows live progress, then the engine's state-aware actions (complete/rollback only mid-swap)", async () => {
    const user = userEvent.setup();
    const b = backend({ ticket: "t1", checks: [], confirmation: conf() as PreflightReport["confirmation"], missing_secrets: [] });
    render(<App />);
    act(() => openRunTab({ workflowId: "w1", workflowName: "Refresh shop" }));
    await user.click(await screen.findByRole("button", { name: "Replace shop" }));
    await screen.findByRole("list", { name: "Steps" });
    await event({ event: "progress", run_id: "run1", step: "dump", progress: { current_object: "public.orders", objects_done: 3, objects_total: 12, total_is_estimate: true, bytes_written: 2 * 1048576, elapsed_ms: 4000 } });
    expect(screen.getByText("public.orders")).toBeInTheDocument();
    expect(screen.getByText("~3 of ~12 objects")).toBeInTheDocument();

    const interrupted = record({
      status: "interrupted", renames_completed: 1, headline: "shop exists only as shop_old — the target name is free",
      steps: [{ step: "dump", label: "Back up source", status: "succeeded", output_tail: [] }, { step: "swap", label: "Swap", status: "interrupted", output_tail: [] }],
      actions: [
        { kind: "complete_swap", label: "Complete the swap", enabled: true },
        { kind: "rollback_swap", label: "Roll back to the old database", enabled: true },
      ],
    });
    b.set(interrupted);
    await event({ event: "run_finished", run_id: "run1", status: "interrupted", record: interrupted });
    const actions = screen.getByRole("group", { name: "Actions" });
    expect(within(actions).getAllByRole("button").map((x) => x.textContent)).toEqual(["Complete the swap", "Roll back to the old database"]);
    expect(screen.getByRole("status")).toHaveTextContent("exists only as shop_old");
    await user.click(within(actions).getByRole("button", { name: "Roll back to the old database" }));
    expect(b.calls.find((c) => c.cmd === "run_action")?.args).toEqual({ runId: "run1", action: "rollback_swap", typedName: null });
  });

  it("a slow getRun answer from a step event cannot put a finished run back to Running", async () => {
    const user = userEvent.setup();
    const b = backend({ ticket: "t1", checks: [], confirmation: conf() as PreflightReport["confirmation"], missing_secrets: [] });
    render(<App />);
    act(() => openRunTab({ workflowId: "w1", workflowName: "Refresh shop" }));
    await user.click(await screen.findByRole("button", { name: "Replace shop" }));
    await screen.findByRole("list", { name: "Steps" });

    let release!: () => void;
    const gate = new Promise<void>((r) => (release = r));
    b.hookGet(() => gate.then(() => record()));
    await event({ event: "step_finished", run_id: "run1", step: "dump", status: "succeeded", duration_ms: 5 });
    const done = record({ status: "succeeded", headline: "Replaced shop" });
    await event({ event: "run_finished", run_id: "run1", status: "succeeded", record: done });
    expect(screen.getByRole("status")).toHaveTextContent("Replaced shop");

    await act(async () => release());
    expect(screen.getByRole("status")).toHaveTextContent("Replaced shop");
  });

  it("buffers live output lines without calling run_get on every line", async () => {
    const user = userEvent.setup();
    const b = backend({ ticket: "t1", checks: [], confirmation: conf() as PreflightReport["confirmation"], missing_secrets: [] });
    render(<App />);
    act(() => openRunTab({ workflowId: "w1", workflowName: "Refresh shop" }));
    await user.click(await screen.findByRole("button", { name: "Replace shop" }));
    await screen.findByRole("list", { name: "Steps" });
    const getRunCountBefore = b.calls.filter((c) => c.cmd === "run_get").length;

    await event({ event: "output", run_id: "run1", step: "dump", line: "pg_dump: dumping table public.users" });
    await event({ event: "output", run_id: "run1", step: "dump", line: "pg_dump: dumping table public.orders" });

    expect(b.calls.filter((c) => c.cmd === "run_get").length).toBe(getRunCountBefore);
    expect(screen.getByText(/dumping table public\.orders/)).toBeInTheDocument();
  });

  it("Staging/Production requires exact typed DB name and never shows Don't ask again", async () => {
    const user = userEvent.setup();
    const { calls } = backend({
      ticket: "t1",
      checks: [],
      confirmation: conf({ target_tag: "staging", requires_typed_name: true, can_remember: false }) as PreflightReport["confirmation"],
      missing_secrets: [],
    });
    render(<App />);
    act(() => openRunTab({ workflowId: "w1", workflowName: "Refresh staging" }));
    const box = await screen.findByRole("region", { name: "Confirmation" });
    const startBtn = within(box).getByRole("button", { name: "Replace shop" });
    expect(startBtn).toBeDisabled();
    expect(within(box).queryByText(/Don't ask again/i)).not.toBeInTheDocument();

    const input = within(box).getByLabelText("Confirm target database name");
    await user.type(input, "wrong");
    expect(startBtn).toBeDisabled();
    await user.clear(input);
    await user.type(input, "shop");
    expect(startBtn).toBeEnabled();
    await user.click(startBtn);
    expect(calls.find((c) => c.cmd === "workflow_start")?.args).toEqual({
      ticket: "t1",
      fingerprint: "fp",
      remember: false,
      typedName: "shop",
    });
  });

  it("prompts for runtime parameters and secret parameters and passes them to workflow_start", async () => {
    const user = userEvent.setup();
    const { calls } = backend({
      ticket: "t1",
      checks: [],
      confirmation: conf({
        parameters: [
          { name: "test_email", label: "Test user email", kind: "text", required: true, default: "qa@example.test" },
          { name: "test_password", label: "Test password", kind: "secret", required: true, default: null },
        ],
      }) as PreflightReport["confirmation"],
      missing_secrets: [],
    });
    render(<App />);
    act(() => openRunTab({ workflowId: "w1", workflowName: "Seed users" }));
    const box = await screen.findByRole("region", { name: "Confirmation" });
    const startBtn = within(box).getByRole("button", { name: "Replace shop" });
    expect(startBtn).toBeDisabled();

    const secretInput = within(box).getByLabelText("Test password");
    expect(secretInput).toHaveAttribute("type", "password");
    await user.type(secretInput, "s3cr3t!");
    expect(startBtn).toBeEnabled();

    await user.click(startBtn);
    expect(calls.find((c) => c.cmd === "workflow_start")?.args).toEqual({
      ticket: "t1",
      fingerprint: "fp",
      remember: false,
      params: { test_email: "qa@example.test" },
      secretParams: { test_password: "s3cr3t!" },
    });
  });

  it("paused_for_inspection shows pipeline step results, Inspect staging (SQL), and swap actions", async () => {
    const user = userEvent.setup();
    const b = backend({ ticket: "t1", checks: [], confirmation: conf({ pause_before_swap: true }) as PreflightReport["confirmation"], missing_secrets: [] });
    render(<App />);
    act(() => openRunTab({ workflowId: "w1", workflowName: "Restore & seed" }));
    await user.click(await screen.findByRole("button", { name: "Replace shop" }));
    await screen.findByRole("list", { name: "Steps" });

    const paused = record({
      status: "paused_for_inspection",
      staging_db: "shop_staging_1",
      pause_before_swap: true,
      headline: "Paused for inspection — shop_staging_1 is ready to inspect before swapping",
      pipeline_steps: [
        { step_id: "s1", step_name: "Delete production users", is_verify: false, status: "succeeded", rows_affected: 42, preview_sql: `DELETE FROM "public"."users";` },
        { step_id: "s2", step_name: "Seed test users", is_verify: false, status: "succeeded", rows_affected: 2, preview_sql: `INSERT INTO "public"."users" VALUES ('admin@example.test', '••••••••');` },
        { step_id: "s3", step_name: "Verify test users", is_verify: true, status: "succeeded", summary: "row count 2 >= 1" },
      ],
      actions: [
        { kind: "complete_swap", label: "Complete swap into shop", enabled: true },
        { kind: "drop_staging", label: "Drop staging shop_staging_1", enabled: true },
      ],
    });
    b.set(paused);
    await event({ event: "run_finished", run_id: "run1", status: "paused_for_inspection", record: paused });

    expect(screen.getByText("Paused — inspect staging")).toBeInTheDocument();
    const pipeline = screen.getByRole("region", { name: "Pipeline steps" });
    expect(pipeline).toHaveTextContent("Delete production users");
    expect(pipeline).toHaveTextContent("42 rows");
    expect(pipeline).toHaveTextContent("row count 2 >= 1");

    const actions = screen.getByRole("group", { name: "Actions" });
    await user.click(within(actions).getByRole("button", { name: "Inspect staging (SQL)" }));
    const editorTab = useWorkspace.getState().tabs.find((t) => t.kind === "editor");
    expect(editorTab?.title).toBe("Inspect shop_staging_1");
    expect((editorTab?.data as { database?: string })?.database).toBe("shop_staging_1");
  });

  it("a recovery action the engine wants confirmed asks for the database name, then sends it", async () => {
    const user = userEvent.setup();
    const b = backend({ ticket: "t1", checks: [], confirmation: conf({ pause_before_swap: true }) as PreflightReport["confirmation"], missing_secrets: [] });
    render(<App />);
    act(() => openRunTab({ workflowId: "w1", workflowName: "Restore & seed" }));
    await user.click(await screen.findByRole("button", { name: "Replace shop" }));
    await screen.findByRole("list", { name: "Steps" });
    const paused = record({
      status: "paused_for_inspection",
      staging_db: "shop_staging_1",
      actions: [{ kind: "complete_swap", label: "Complete swap into shop", enabled: true }],
    });
    b.set(paused);
    await event({ event: "run_finished", run_id: "run1", status: "paused_for_inspection", record: paused });

    const sent: unknown[] = [];
    mockIPC((cmd, args) => {
      if (cmd !== "run_action") return cmd === "run_get" ? paused : null;
      const a = args as { typedName: string | null };
      sent.push(a.typedName);
      if (a.typedName !== "shop") throw { kind: "refused", class: "fatal", message: "type the database name (shop) to confirm the swap" };
      return { ...paused, status: "succeeded", headline: "Replaced shop", actions: [] };
    });
    await user.click(within(screen.getByRole("group", { name: "Actions" })).getByRole("button", { name: "Complete swap into shop" }));
    const box = await screen.findByRole("textbox", { name: "Confirm target database name" });
    const confirm = within(box.closest("form")!).getByRole("button", { name: "Complete swap into shop" });
    expect(confirm).toBeDisabled();
    await user.type(box, "shop");
    await user.click(confirm);
    expect(sent).toEqual([null, "shop"]);
    expect(screen.queryByRole("textbox", { name: "Confirm target database name" })).not.toBeInTheDocument();
  });

  it("in-place workflow supports Dry run (roll back) toggle and renders dry-run banner", async () => {
    const user = userEvent.setup();
    const b = backend({
      ticket: "t1",
      checks: [],
      confirmation: conf({
        source_mode: { mode: "in_place_target", pre_run_backup: true },
      }) as PreflightReport["confirmation"],
      missing_secrets: [],
    });
    render(<App />);
    act(() => openRunTab({ workflowId: "w1", workflowName: "Seed in place" }));
    const box = await screen.findByRole("region", { name: "Confirmation" });
    await user.click(within(box).getByLabelText(/Dry run/i));
    await user.click(within(box).getByRole("button", { name: "Dry run on shop" }));

    expect(b.calls.find((c) => c.cmd === "workflow_start")?.args).toEqual({
      ticket: "t1",
      fingerprint: "fp",
      remember: false,
      dryRun: true,
    });

    const dryDone = record({
      status: "succeeded",
      dry_run: true,
      source_mode: { mode: "in_place_target", pre_run_backup: false },
    });
    b.set(dryDone);
    await event({ event: "run_finished", run_id: "run1", status: "succeeded", record: dryDone });
    expect(screen.getByRole("status")).toHaveTextContent(/Dry run succeeded on shop — all changes were rolled back/i);
  });

  it("a failed preflight and a refused start both leave a Re-check button and no usable start", async () => {
    const user = userEvent.setup();
    let fail = true;
    const calls: string[] = [];
    mockIPC((cmd) => {
      calls.push(cmd);
      if (cmd === "workflow_preflight") {
        if (fail) throw { kind: "failed", class: "retry", message: "preflight exploded" };
        return { ticket: "t2", checks: [], confirmation: conf(), missing_secrets: [] };
      }
      if (cmd === "workflow_start") throw { kind: "refused", class: "fix_then_retry", message: "confirmation expired" };
      return null;
    }, { shouldMockEvents: true });
    render(<App />);
    act(() => openRunTab({ workflowId: "w1", workflowName: "Refresh shop" }));
    expect(await screen.findByText(/preflight exploded/)).toBeInTheDocument();
    fail = false;
    await user.click(screen.getByRole("button", { name: "Re-check" }));
    await user.click(await screen.findByRole("button", { name: "Replace shop" }));
    expect(await screen.findByText(/confirmation expired/)).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Replace shop" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "Re-check" })).toBeEnabled();
  });

  it("an archive path edited after the check cannot be started until re-checked", async () => {
    const user = userEvent.setup();
    const { calls } = backend({
      ticket: "t1",
      checks: [],
      confirmation: conf({ source_mode: { mode: "from_backup_file", archive: { kind: "prompt_at_run", param: null } } }) as PreflightReport["confirmation"],
      missing_secrets: [],
    });
    render(<App />);
    act(() => openRunTab({ workflowId: "w1", workflowName: "Refresh shop" }));
    const path = await screen.findByLabelText("Backup archive path");
    await user.type(path, "/a.dump");
    expect(screen.getByRole("button", { name: "Replace shop" })).toBeDisabled();
    await user.click(screen.getByRole("button", { name: "Check archive" }));
    expect(calls.filter((c) => c.cmd === "workflow_preflight").pop()?.args).toMatchObject({ options: { archive_path: "/a.dump" } });
    expect(await screen.findByRole("button", { name: "Replace shop" })).toBeEnabled();
    await user.type(screen.getByLabelText("Backup archive path"), "x");
    expect(screen.getByRole("button", { name: "Replace shop" })).toBeDisabled();
  });

  it("lists the enabled pipeline steps in the confirmation and goes stale when the workflow changes", async () => {
    const { defaultOptions } = await import("../lib/ipc/workflow");
    const { useWorkflows } = await import("./store");
    const wf = {
      schema_version: 2, id: "w1", name: "Refresh shop", source: { connection: "a", database: "b" }, target: { connection: "c", database: "d" },
      parameters: [], options: defaultOptions(), has_succeeded: false,
      steps: [
        { id: "s1", name: "Wipe users", enabled: true, no_transaction: false, kind: "delete_rows", schema: "public", table: "users", mode: "truncate", restart_identity: false, cascade: false },
        { id: "s2", name: "Off step", enabled: false, no_transaction: false, kind: "sql", source: "inline", sql: "select 1" },
      ],
    } as unknown as import("../lib/ipc/workflow").RefreshWorkflow;
    useWorkflows.setState({ loaded: true, workflows: [wf] });
    backend({ ticket: "t1", checks: [], confirmation: conf() as PreflightReport["confirmation"], missing_secrets: [] });
    render(<App />);
    act(() => openRunTab({ workflowId: "w1", workflowName: "Refresh shop" }));
    const box = await screen.findByRole("region", { name: "Confirmation" });
    expect(within(box).getByText("Wipe users")).toBeInTheDocument();
    expect(within(box).getByText(/Changes data/)).toBeInTheDocument();
    expect(within(box).queryByText("Off step")).not.toBeInTheDocument();
    expect(within(box).getByRole("button", { name: "Replace shop" })).toBeEnabled();
    act(() => useWorkflows.getState().upsert({ ...wf, name: "renamed" }));
    expect(await screen.findByText(/edited after the checks ran/)).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Replace shop" })).toBeDisabled();
  });
});
