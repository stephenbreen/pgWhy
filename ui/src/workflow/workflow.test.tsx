import { render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { mockIPC } from "@tauri-apps/api/mocks";
import { beforeEach, describe, expect, it } from "vitest";
import { App } from "../app/App";
import { useWorkspace } from "../app/workspace";
import { useConnections } from "../connection/store";
import type { ConnectionEntry } from "../lib/ipc/connections";
import { defaultOptions, type RefreshWorkflow, type WorkflowTemplate } from "../lib/ipc/workflow";
import { initWorkflow } from "./index";
import { useWorkflows } from "./store";
import { openWorkflowEditor } from "./WorkflowEditor";

const ws0 = useWorkspace.getState();
const conn0 = useConnections.getState();
const mk = (id: string, name: string, tag: ConnectionEntry["env_tag"]): ConnectionEntry => ({
  id, name, host: `${id}.example`, port: 5432, database: "app", user: "u", maintenance_db: "postgres", sslmode: "prefer", env_tag: tag, password_saved: true,
});

const SAMPLE_TEMPLATES: WorkflowTemplate[] = [
  {
    id: "restore_reset_users",
    name: "Restore backup, delete users & seed test users",
    description: "Restore a backup archive, clear production users, insert QA test users, and verify.",
    workflow: {
      schema_version: 2,
      id: "tpl-1",
      name: "Restore backup, delete users & seed test users",
      source: { connection: "", database: "" },
      source_mode: { mode: "from_backup_file", archive: { kind: "prompt_at_run", param: null } },
      target: { connection: "", database: "app_local" },
      parameters: [
        { name: "test_password", label: "Test user password", kind: "secret", required: true, default: null },
      ],
      steps: [
        {
          id: "s-del",
          name: "Delete non-system users",
          enabled: true,
          no_transaction: false,
          kind: "delete_rows",
          schema: "public",
          table: "users",
          mode: "delete_where",
          conditions: [{ column: "email", op: "not_ilike", value: { kind: "literal", value: "%@example.test" } }],
          combinator: "and",
        },
        {
          id: "s-ins",
          name: "Seed test users",
          enabled: true,
          no_transaction: false,
          kind: "insert_rows",
          schema: "public",
          table: "users",
          columns: ["email", "password_hash"],
          rows: [[{ kind: "literal", value: "admin@example.test" }, { kind: "param", name: "test_password" }]],
          on_conflict: { mode: "do_nothing", columns: ["email"] },
        },
        {
          id: "s-ver",
          name: "Verify test users exist",
          enabled: true,
          no_transaction: false,
          kind: "verify",
          assertion: { kind: "row_count", schema: "public", table: "users", op: "gte", expected: 1, conditions: [], combinator: "and" },
        },
      ],
      options: { ...defaultOptions(), pause_before_swap: true },
      has_succeeded: false,
    },
  },
];

function backend(overrides: Record<string, (a: Record<string, unknown>) => unknown> = {}) {
  const calls: { cmd: string; args: Record<string, unknown> }[] = [];
  mockIPC((cmd, args) => {
    const a = args as Record<string, unknown>;
    calls.push({ cmd, args: a });
    if (overrides[cmd]) return overrides[cmd](a);
    switch (cmd) {
      case "library_list":
        return { root: "/lib", tags: [], scripts: [
          { id: "ok", path: "post/anonymize.sql", name: "anonymize", folder: "post", tags: [], fingerprint: { sha256: "h", size: 1, modified_ms: 1 }, missing: false },
          { id: "bad", path: "post/psql.sql", name: "psql", folder: "post", tags: [], fingerprint: { sha256: "h", size: 1, modified_ms: 1 }, missing: false },
        ] };
      case "workflow_templates":
        return SAMPLE_TEMPLATES;
      case "workflow_check_script":
        return a.id === "bad"
          ? { ok: false, problems: ["contains psql meta-commands, which pgWhy can't run: \\c (line 1)"], needs_no_transaction: [] }
          : { ok: true, problems: [], needs_no_transaction: [] };
      case "workflow_preview_sql": {
        const wf = a.workflow as RefreshWorkflow;
        return (wf.steps ?? [])
          .filter((s) => s.enabled)
          .map((s) => ({
            step_id: s.id,
            step_name: s.name,
            sql: s.kind === "insert_rows"
              ? `INSERT INTO "public"."users" ("email", "password_hash") VALUES ('admin@example.test', '••••••••');`
              : `DELETE FROM "public"."users";`,
            no_transaction: s.no_transaction,
            is_verify: s.kind === "verify",
            warnings: [],
            problems: [],
            referenced_params: [],
          }));
      }
      case "workflow_convert_step_to_sql": {
        const wf = a.workflow as RefreshWorkflow;
        const step = (wf.steps ?? []).find((s) => s.id === a.stepId)!;
        return {
          id: step.id,
          name: step.name,
          enabled: step.enabled,
          no_transaction: false,
          kind: "sql",
          source: "inline",
          sql: `DELETE FROM "public"."users" WHERE "email" NOT ILIKE '%@example.test';`,
        };
      }
      case "workflow_export_toml":
        return `schema_version = 2\nname = "Saved workflow"\n`;
      case "workflow_import_toml":
        return {
          ...SAMPLE_TEMPLATES[0].workflow,
          id: "imported-1",
          name: "Imported QA reset",
        };
      case "workflow_save":
        return a.workflow;
      case "workflow_list":
        return [];
      default:
        return null;
    }
  });
  return calls;
}

beforeEach(() => {
  useWorkspace.setState(ws0, true);
  useConnections.setState({ ...conn0, loaded: true, entries: [mk("prod", "Prod", "production"), mk("stage", "Stage", "staging"), mk("local", "Local", "local")] }, true);
  useWorkflows.setState({ loaded: false, workflows: [] });
  initWorkflow();
});

describe("workflow editor", () => {
  it("Staging and Production targets are selectable and show a typed-confirmation warning", async () => {
    const user = userEvent.setup();
    backend();
    render(<App />);
    openWorkflowEditor();
    const target = await screen.findByLabelText("Target connection");
    const options = within(target).getAllByRole("option");
    expect(options.find((o) => o.textContent?.startsWith("Prod"))).not.toBeDisabled();
    expect(options.find((o) => o.textContent?.startsWith("Stage"))).not.toBeDisabled();
    expect(options.find((o) => o.textContent?.startsWith("Local"))).not.toBeDisabled();

    await user.selectOptions(target, "prod");
    expect(await screen.findByRole("status")).toHaveTextContent(/typing the exact database name/i);
  });

  it("a server-side refusal is shown inline and nothing is saved", async () => {
    const user = userEvent.setup();
    backend({ workflow_save: () => { throw { kind: "refused", class: "fix_then_retry", message: "source and target cannot be the same database" }; } });
    render(<App />);
    openWorkflowEditor();
    await user.selectOptions(await screen.findByLabelText("Source connection"), "prod");
    await user.selectOptions(screen.getByLabelText("Target connection"), "local");
    await user.click(screen.getByRole("button", { name: "Save" }));
    expect(await screen.findByRole("alert")).toHaveTextContent("source and target cannot be the same database");
    expect(useWorkflows.getState().workflows).toHaveLength(0);
  });

  it("a script with psql meta-commands blocks saving with the reason", async () => {
    const user = userEvent.setup();
    const calls = backend();
    render(<App />);
    openWorkflowEditor();
    await user.selectOptions(await screen.findByLabelText("Post-restore script"), "bad");
    expect(await screen.findByText(/psql meta-commands/)).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Save" })).toBeDisabled();
    await user.selectOptions(screen.getByLabelText("Post-restore script"), "ok");
    await user.selectOptions(screen.getByLabelText("Source connection"), "prod");
    await user.selectOptions(screen.getByLabelText("Target connection"), "local");
    expect(screen.getByRole("button", { name: "Save" })).toBeEnabled();
    await user.click(screen.getByRole("button", { name: "Save" }));
    const saved = calls.find((c) => c.cmd === "workflow_save")!.args.workflow as { post_restore_script: string; options: { strategy: string } };
    expect(saved.post_restore_script).toBe("ok");
    expect(saved.options.strategy).toBe("staging_swap");
    expect(useWorkflows.getState().workflows).toHaveLength(1);
  });

  it("loads a starter template (restore backup, delete users & seed test users) and saves a v2 pipeline", async () => {
    const user = userEvent.setup();
    const calls = backend();
    render(<App />);
    openWorkflowEditor();
    const tplBtn = await screen.findByRole("button", { name: /Restore backup, delete users & seed test users/i });
    await user.click(tplBtn);

    expect(screen.getByRole("article", { name: /Step 1: Delete non-system users/i })).toBeInTheDocument();
    expect(screen.getByRole("article", { name: /Step 2: Seed test users/i })).toBeInTheDocument();
    expect(screen.getByRole("article", { name: /Step 3: Verify test users exist/i })).toBeInTheDocument();

    await user.selectOptions(screen.getByLabelText("Target connection"), "local");
    await user.click(screen.getByRole("button", { name: "Save" }));

    const saved = calls.find((c) => c.cmd === "workflow_save")!.args.workflow as RefreshWorkflow;
    expect(saved.schema_version).toBe(2);
    expect(saved.source_mode?.mode).toBe("from_backup_file");
    expect(saved.steps).toHaveLength(3);
    expect(saved.parameters?.[0]?.name).toBe("test_password");
    expect(saved.parameters?.[0]?.default).toBeNull();
    expect(saved.options.pause_before_swap).toBe(true);
  });

  it("previews compiled SQL with masked secrets, converts a visual step to SQL, and reorders steps", async () => {
    const user = userEvent.setup();
    backend();
    render(<App />);
    openWorkflowEditor();
    await user.click(await screen.findByRole("button", { name: /Restore backup, delete users & seed test users/i }));

    const step2 = screen.getByRole("article", { name: /Step 2: Seed test users/i });
    await user.click(within(step2).getByRole("button", { name: "Preview SQL" }));
    expect(await within(step2).findByText(/'••••••••'/)).toBeInTheDocument();

    const step1 = screen.getByRole("article", { name: /Step 1: Delete non-system users/i });
    await user.click(within(step1).getByRole("button", { name: "Convert to SQL" }));
    expect(await within(step1).findByLabelText("Inline SQL editor")).toHaveValue(
      `DELETE FROM "public"."users" WHERE "email" NOT ILIKE '%@example.test';`,
    );

    await user.click(within(step1).getByRole("button", { name: "Move step 1 down" }));
    expect(screen.getByRole("article", { name: /Step 1: Seed test users/i })).toBeInTheDocument();
    expect(screen.getByRole("article", { name: /Step 2: Delete non-system users/i })).toBeInTheDocument();
  });

  it("imports and exports shareable workflow TOML", async () => {
    const user = userEvent.setup();
    const existingWf: RefreshWorkflow = {
      ...SAMPLE_TEMPLATES[0].workflow,
      id: "saved-1",
      name: "Saved workflow",
      target: { connection: "local", database: "app" },
    };
    useWorkflows.setState({ loaded: true, workflows: [existingWf] });
    backend();
    render(<App />);
    openWorkflowEditor(existingWf.id, existingWf.name);

    await user.click(await screen.findByRole("button", { name: "Export TOML" }));
    const exportDialog = await screen.findByRole("dialog", { name: "Export workflow TOML" });
    expect(within(exportDialog).getByLabelText("Exported workflow TOML")).toHaveValue(
      `schema_version = 2\nname = "Saved workflow"\n`,
    );
    await user.click(within(exportDialog).getByRole("button", { name: "Close" }));

    await user.click(screen.getByRole("button", { name: "Import TOML" }));
    const importDialog = await screen.findByRole("dialog", { name: "Import workflow TOML" });
    await user.type(within(importDialog).getByLabelText("Workflow TOML input"), `schema_version = 2`);
    await user.click(within(importDialog).getByRole("button", { name: "Load workflow" }));
    expect(await screen.findByDisplayValue("Imported QA reset")).toBeInTheDocument();
  });

  it("creates and edits a linked library script inline from a SQL step", async () => {
    const user = userEvent.setup();
    const fp = { sha256: "h", size: 10, modified_ms: 1 };
    let scriptContent = "DELETE FROM public.sessions;";
    const extraScripts: { id: string; path: string; name: string; folder: string; tags: string[]; fingerprint: typeof fp; missing: boolean }[] = [];
    const calls = backend({
      library_list: () => ({
        root: "/lib",
        tags: [],
        scripts: [
          { id: "ok", path: "post/anonymize.sql", name: "anonymize", folder: "post", tags: [], fingerprint: fp, missing: false },
          ...extraScripts,
        ],
      }),
      script_save: (a) => {
        const info = { id: "new-script", path: String(a.path), name: "seed", folder: "post", tags: [], fingerprint: fp, missing: false };
        scriptContent = String(a.content);
        extraScripts.push(info);
        return { info, path: `/lib/${a.path}`, file: { content: scriptContent, fingerprint: fp } };
      },
      script_read: () => ({
        info: { id: "new-script", path: "post/seed.sql", name: "seed", folder: "post", tags: [], fingerprint: fp, missing: false },
        path: "/lib/post/seed.sql",
        file: { content: scriptContent, fingerprint: fp },
      }),
      script_write: (a) => {
        scriptContent = String(a.content);
        return { id: String(a.id), path: "post/seed.sql", name: "seed", folder: "post", tags: [], fingerprint: fp, missing: false };
      },
      meta_scan: (a) =>
        String(a.text ?? "").includes("\\c")
          ? [{ command: "\\c", line: 1, column: 1, offset: 0, text: "\\c prod", position: "line_start" }]
          : [],
    });

    render(<App />);
    openWorkflowEditor();
    await user.click(await screen.findByRole("button", { name: "+ SQL" }));
    const step = screen.getByRole("article", { name: /Step 1: SQL step/i });
    await user.click(within(step).getByLabelText("Linked script from Library"));

    await user.click(within(step).getByRole("button", { name: "+ New script" }));
    const newDialog = await screen.findByRole("dialog", { name: "New script" });
    const pathInput = within(newDialog).getByLabelText("New script path");
    await user.clear(pathInput);
    await user.type(pathInput, "post/seed.sql");
    const bodyInput = within(newDialog).getByLabelText("New script content");
    await user.clear(bodyInput);
    await user.type(bodyInput, "INSERT INTO public.users (email) VALUES ('qa@example.test');");
    await user.click(within(newDialog).getByRole("button", { name: "Create script" }));

    expect(calls.find((c) => c.cmd === "script_save")?.args).toEqual({
      path: "post/seed.sql",
      content: "INSERT INTO public.users (email) VALUES ('qa@example.test');",
      createOnly: true,
    });
    expect(within(step).getByLabelText("Library script")).toHaveValue("new-script");

    await user.click(within(step).getByRole("button", { name: "Edit script" }));
    const editDialog = await screen.findByRole("dialog", { name: "Edit linked script" });
    const editArea = await within(editDialog).findByLabelText("Linked script SQL");
    expect(editArea).toHaveValue("INSERT INTO public.users (email) VALUES ('qa@example.test');");
    await user.clear(editArea);
    await user.type(editArea, "\\c prod");
    expect(await within(editDialog).findByRole("alert")).toHaveTextContent(/\\c \(line 1\)/);
    await user.clear(editArea);
    await user.type(editArea, "DELETE FROM public.users;");
    await user.click(within(editDialog).getByRole("button", { name: "Save script" }));
    expect(calls.find((c) => c.cmd === "script_write")?.args).toEqual({
      id: "new-script",
      content: "DELETE FROM public.users;",
      expected: fp, // the fingerprint the modal read, so a script changed meanwhile is refused
    });
  });
});

describe("workflow editor unsaved changes", () => {
  it("asks before Cancel discards edits, and a clean form closes without asking", async () => {
    const user = userEvent.setup();
    backend();
    render(<App />);
    openWorkflowEditor();
    await user.click(await screen.findByRole("button", { name: "Cancel" }));
    expect(screen.queryByText(/unsaved changes/i)).not.toBeInTheDocument();
    expect(useWorkspace.getState().tabs.some((t) => t.kind === "workflow-editor")).toBe(false);

    openWorkflowEditor();
    const name = await screen.findByLabelText("Name");
    await user.type(name, " x");
    await user.click(screen.getByRole("button", { name: "Cancel" }));
    expect(await screen.findByText(/unsaved changes/i)).toBeInTheDocument();
    await user.click(within(screen.getByText(/unsaved changes/i).parentElement!).getByRole("button", { name: "Cancel" }));
    expect(useWorkspace.getState().tabs.some((t) => t.kind === "workflow-editor")).toBe(true);
    await user.click(within(document.querySelector(".actions") as HTMLElement).getByRole("button", { name: "Cancel" }));
    await user.click(within(screen.getByText(/unsaved changes/i).parentElement!).getByRole("button", { name: "Discard" }));
    expect(useWorkspace.getState().tabs.some((t) => t.kind === "workflow-editor")).toBe(false);
  });

  it("verify steps have no Convert to SQL", async () => {
    const user = userEvent.setup();
    backend();
    render(<App />);
    openWorkflowEditor();
    await user.click(await screen.findByRole("button", { name: /Restore backup, delete users & seed test users/i }));
    const verify = screen.getByRole("article", { name: /Step 3: Verify test users exist/i });
    expect(within(verify).queryByRole("button", { name: /Convert to SQL/i })).not.toBeInTheDocument();
    const del = screen.getByRole("article", { name: /Step 1: Delete non-system users/i });
    expect(within(del).getByRole("button", { name: /Convert to SQL/i })).toBeInTheDocument();
  });

  it("Confirm delete is not clickable straight after the first click", async () => {
    const user = userEvent.setup();
    const calls = backend();
    const wf = { ...SAMPLE_TEMPLATES[0].workflow, id: "w-del" };
    useWorkflows.setState({ loaded: true, workflows: [wf] });
    render(<App />);
    openWorkflowEditor("w-del", wf.name);
    await user.click(await screen.findByRole("button", { name: "Delete" }));
    const confirm = screen.getByRole("button", { name: "Confirm delete" });
    expect(confirm).toBeDisabled();
    await user.click(confirm);
    expect(calls.some((c) => c.cmd === "workflow_delete")).toBe(false);
    await waitFor(() => expect(screen.getByRole("button", { name: "Confirm delete" })).toBeEnabled());
  });

  it("a comma typed in an IN list is kept so several values can be entered", async () => {
    const user = userEvent.setup();
    const calls = backend();
    render(<App />);
    openWorkflowEditor();
    await user.click(await screen.findByRole("button", { name: /Restore backup, delete users & seed test users/i }));
    const del = screen.getByRole("article", { name: /Step 1: Delete non-system users/i });
    await user.selectOptions(within(del).getByLabelText("Condition 1 operator"), "in");
    const list = within(del).getByLabelText(/Condition 1 value|Comma-separated values/);
    await user.clear(list);
    await user.type(list, "admin,qa");
    expect(list).toHaveValue("admin,qa");
    await user.selectOptions(screen.getByLabelText("Target connection"), "local");
    await user.click(screen.getByRole("button", { name: "Save" }));
    const saved = calls.find((c) => c.cmd === "workflow_save")!.args.workflow as RefreshWorkflow;
    const cond = (saved.steps![0] as unknown as { conditions: { value: { items: { value: string }[] } }[] }).conditions[0];
    expect(cond.value.items.map((i) => i.value)).toEqual(["admin", "qa"]);
  });

  it("offers to update {{param}} references when a parameter is renamed", async () => {
    const user = userEvent.setup();
    backend();
    render(<App />);
    openWorkflowEditor();
    await user.click(await screen.findByRole("button", { name: /Restore backup, delete users & seed test users/i }));
    const name = screen.getByLabelText("Parameter 1 name");
    await user.click(name);
    await user.clear(name);
    await user.type(name, "qa_password");
    await user.tab();
    expect(await screen.findByText(/1 reference in steps still use/)).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: /Update to/ }));
    expect(screen.queryByText(/still use/)).not.toBeInTheDocument();
    expect(screen.getAllByDisplayValue("qa_password").length).toBeGreaterThan(0);
  });

  it("an unfiltered delete needs the explicit every-row opt-in, cleared when a condition is added", async () => {
    const user = userEvent.setup();
    const calls = backend();
    render(<App />);
    openWorkflowEditor();
    await user.click(await screen.findByRole("button", { name: /Restore backup, delete users & seed test users/i }));
    const del = () => screen.getByRole("article", { name: /Step 1: Delete non-system users/i });
    await user.click(within(del()).getByRole("button", { name: /Remove condition 1/ }));
    const box = within(del()).getByRole("checkbox", { name: /Apply to every row in users/ });
    expect(box).not.toBeChecked();
    await user.click(box);
    expect(within(del()).getByRole("checkbox", { name: /Apply to every row in users/ })).toBeChecked();
    await user.selectOptions(screen.getByLabelText("Target connection"), "local");
    await user.click(screen.getByRole("button", { name: "Save" }));
    const saved = calls.filter((c) => c.cmd === "workflow_save").pop()!.args.workflow as RefreshWorkflow;
    expect((saved.steps![0] as unknown as { all_rows?: boolean }).all_rows).toBe(true);
  });
});
