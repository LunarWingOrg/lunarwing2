# Kawarimi import `--with-wasm` flag parity

> **Status: STILL-OPEN (source-verified against current source on 2026-12-20).**
> `import-tenant.sh` always adds `--with-wasm` internally but rejects an
> operator-supplied `--with-wasm`, unlike `build-tenant`.
>
> **Severity: Low.** Import aborts if the operator explicitly passes the flag.
> Omitting it lets the build step include WASM as usual. No tracking work
> item was opened.

## Current behavior

- The import parser rejects unknown flags at
  `ic/scripts/import-tenant.sh:146-174` (reject arm at `:172`); `--with-wasm` is
  not a case arm.
- The build argument array unconditionally includes `--with-wasm`
  (`import-tenant.sh:1290`).
- The related `--with-opencode` omission is fixed and documented in
  [`history/BUG-FIXED-kawarimi-import-opencode.md`](history/BUG-FIXED-kawarimi-import-opencode.md).

Thus an operator who mirrors the `build-tenant` flag surface receives
`unknown arg: --with-wasm`, even though WASM is always built by the import flow.
This is a CLI/documentation parity defect, not a worker-build failure.

## Reproduction

```bash
sudo ic/scripts/import-tenant.sh /path/to/bundle.tar --with-wasm
# unknown arg: --with-wasm
```

The parser accepts `--with-kimi` (`import-tenant.sh:155,1265,1293`),
`--with-opencode2` (`:156,1266,1294`), `--with-lunardepth` (`:159,1267,1295`)
and `--with-vision` (`:166`). It explicitly explains why it rejects the
retired `--with-nanocode` flag (`:152`). The usage blocks (`:30-33,935-938`)
omit `--with-wasm`. A future fix could accept the redundant flag or explain
that import already includes WASM.

## Verification record

The August 2026 checks (`7e813db4`, `2d10832a`, `57e8a36f`) found the same
mismatch. On 2026-12-20 (`39fac98a1`), all 97 assertions in
`ic/scripts/tests/test-kawarimi-import-flags.sh` passed. A separate check
ran just the argument parser (`import-tenant.sh:146-175`): it accepted all
five worker switches and rejected explicit `--with-wasm` with exit 2 and
the message above. No tenant was imported.
