import { afterEach, describe, expect, it, vi } from "vitest";
import { MAX_SQL_CHARS, sanitizeSql, useQueryHistory } from "./history";

const base = { connectionId: "c", connectionName: "C", database: "d", durationMs: 1, statements: 1, errors: 0, cancelled: false, kind: "run" as const };

afterEach(() => {
  vi.restoreAllMocks();
  useQueryHistory.getState().clear();
});

describe("query history storage", () => {
  it("masks passwords in role and user-mapping statements only", () => {
    expect(sanitizeSql("CREATE ROLE bob LOGIN PASSWORD 's3cret'")).not.toContain("s3cret");
    expect(sanitizeSql("ALTER USER bob WITH ENCRYPTED PASSWORD E'it''s'")).not.toContain("it''s");
    expect(sanitizeSql("CREATE USER MAPPING FOR bob SERVER s OPTIONS (user 'u', password 'pw')")).not.toContain("'pw'");
    expect(sanitizeSql("SELECT * FROM accounts WHERE password = 'x'")).toContain("'x'");
  });

  it("truncates very large statements with a marker", () => {
    const out = sanitizeSql("x".repeat(MAX_SQL_CHARS + 50));
    expect(out.length).toBeLessThan(MAX_SQL_CHARS + 100);
    expect(out).toContain("truncated");
  });

  it("drops the oldest entries and retries when storage is full", () => {
    for (let i = 0; i < 8; i++) useQueryHistory.getState().record({ ...base, sql: `select ${i}` });
    let calls = 0;
    vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => {
      if (calls++ < 2) throw new DOMException("full", "QuotaExceededError");
    });
    useQueryHistory.getState().record({ ...base, sql: "select newest" });
    const kept = useQueryHistory.getState().entries;
    expect(kept[0].sql).toBe("select newest");
    expect(kept.length).toBeLessThan(9);
    expect(calls).toBe(3);
  });
});
