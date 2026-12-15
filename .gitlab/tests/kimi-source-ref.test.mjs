import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

const gate = fileURLToPath(new URL("../../kimicode4lunarwing/kimi-cli/verify-source-ref.mjs", import.meta.url));

test("the in-image gate requires both sides of every reviewed field", (t) => {
  const dir = mkdtempSync(join(tmpdir(), "kimi-source-ref-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const version = "1.0.0";
  const sourceRef = "a".repeat(40);
  const verify = (name, missing) => {
    const release = { source_ref: sourceRef, tarball: "https://example.org/pkg.tgz", integrity: "sha512-abc" };
    const installed = { version, resolved: release.tarball, integrity: release.integrity };
    if (missing) {
      delete release[missing];
      delete installed[missing === "tarball" ? "resolved" : missing];
    }
    writeFileSync(join(dir, "source-ref.json"), JSON.stringify({ package: name, releases: { [version]: release } }));
    writeFileSync(join(dir, "package-lock.json"), JSON.stringify({ packages: { [`node_modules/${name}`]: installed } }));
    return spawnSync(process.execPath, [gate, dir], {
      encoding: "utf8",
      env: { KIMI_CODE_VERSION: version, KIMI_SOURCE_REF: sourceRef },
    });
  };
  const name = "@moonshot-ai/kimi-code";
  const good = verify(name);
  assert.equal(good.status, 0, good.stderr);
  for (const field of ["integrity", "tarball"]) {
    const refused = verify(name, field);
    assert.equal(refused.status, 1);
    assert.ok(refused.stderr.includes(field), refused.stderr);
  }
  assert.equal(verify("different-package").status, 1);
});
