import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { mockIPC } from "@tauri-apps/api/mocks";
import { describe, expect, it, vi } from "vitest";
import { EditScriptModal, NewScriptModal } from "./ScriptModals";

const fp = { sha256: "h", size: 1, modified_ms: 1 };
const info = { id: "s1", path: "a.sql", name: "a", folder: "", tags: [], fingerprint: fp, missing: false };

describe("script modals", () => {
  it("New refuses to replace an existing script and says so", async () => {
    const user = userEvent.setup();
    const calls: Record<string, unknown>[] = [];
    mockIPC((cmd, args) => {
      if (cmd === "script_save") {
        calls.push(args as Record<string, unknown>);
        throw { kind: "refused", class: "fix_then_retry", message: "exists", data: { code: "exists" } };
      }
      return [];
    });
    const onCreated = vi.fn();
    render(<NewScriptModal folders={[]} onCreated={onCreated} onClose={() => {}} />);
    await user.type(screen.getByLabelText("New script path"), "a");
    await user.click(screen.getByRole("button", { name: "Create script" }));
    expect(await screen.findByText(/already exists at a\.sql/)).toBeInTheDocument();
    expect(calls[0]).toMatchObject({ createOnly: true });
    expect(onCreated).not.toHaveBeenCalled();
  });

  it("a dirty New modal ignores the backdrop and confirms Cancel", async () => {
    const user = userEvent.setup();
    mockIPC(() => []);
    const onClose = vi.fn();
    render(<NewScriptModal folders={[]} onCreated={() => {}} onClose={onClose} />);
    await user.type(screen.getByLabelText("New script path"), "a");
    await user.click(document.querySelector(".modal-backdrop")!);
    expect(onClose).not.toHaveBeenCalled();
    await user.click(screen.getByRole("button", { name: "Cancel" }));
    expect(onClose).not.toHaveBeenCalled();
    await user.click(screen.getByRole("button", { name: "Discard" }));
    expect(onClose).toHaveBeenCalled();
  });

  it("Edit cannot save when the script failed to load", async () => {
    mockIPC((cmd) => {
      if (cmd === "script_read") throw { kind: "not_found", class: "fix_then_retry", message: "unknown script" };
      return [];
    });
    render(<EditScriptModal scriptId="s1" onSaved={() => {}} onClose={() => {}} />);
    expect(await screen.findByText(/unknown script/)).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Save script" })).toBeDisabled();
  });

  it("Edit sends the fingerprint and offers Reload when the file changed on disk", async () => {
    const user = userEvent.setup();
    let reads = 0;
    const writes: Record<string, unknown>[] = [];
    mockIPC((cmd, args) => {
      if (cmd === "script_read") {
        reads++;
        return { info, path: "/lib/a.sql", file: { content: reads > 1 ? "theirs" : "mine0", fingerprint: fp } };
      }
      if (cmd === "script_write") {
        writes.push(args as Record<string, unknown>);
        throw { kind: "refused", class: "fix_then_retry", message: "changed", data: { code: "changed_on_disk", current: { ...fp, sha256: "x" } } };
      }
      return [];
    });
    render(<EditScriptModal scriptId="s1" onSaved={() => {}} onClose={() => {}} />);
    const area = await screen.findByLabelText("Linked script SQL");
    await user.type(area, "!");
    await user.click(screen.getByRole("button", { name: "Save script" }));
    expect(writes[0]).toMatchObject({ expected: fp });
    await user.click(await screen.findByRole("button", { name: /Reload/ }));
    expect(await screen.findByDisplayValue("theirs")).toBeInTheDocument();
  });
});
