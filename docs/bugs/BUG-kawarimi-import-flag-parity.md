# Kawarimi import `--with-wasm` flag parity

> **Status: STILL-OPEN (source-verified against current source on 2026-12-20).**
> `import-tenant.sh` always adds `--with-wasm` internally but rejects an
> operator-supplied `--with-wasm`, unlike `build-tenant`.
>
> **Severity: Low.** CLI/documentation parity defect — the import still succeeds
> and WASM is always built; only an operator who mirrors the `build-tenant`
> flag surface gets an unexplained rejection. No tracking work item was opened.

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

The normal import command without the flag still builds WASM because the script
adds it internally. The import flag surface has since grown: `--with-kimi` was
added with full parity (`import-tenant.sh:155,1265,1293`), `--with-vision` is
also accepted (`import-tenant.sh:166`), `--with-lunardepth` and
`--with-opencode2` are accepted as well (`import-tenant.sh:158-163`), and the
retired `--with-nanocode` flag demonstrates a third resolution option —
recognize the flag and reject it with an explicit explanation
(`import-tenant.sh:152`). A future fix should accept and ignore/record
`--with-wasm`, reject it with a clear "WASM is always built" message, or remove
it from the documented import surface. No code change is made in this
documentation task.

## Verification record

Verified by current parser/build-argument inspection. A fresh run of the
Kawarimi flag harness (`ic/scripts/tests/test-kawarimi-import-flags.sh`) passed
all cases, including the related worker-flag forwarding paths, but it does not
exercise an explicit `--with-wasm` argument. No tenant import or Cargo command
was run. Re-verified on 2026-08-13 (revision `7e813db4`): the parser
(`import-tenant.sh:85-105`, reject arm `:102`), unconditional
`--with-wasm` build argument (`:1043`), and `--with-kimi` parity (`:94,1046`)
are all unchanged since the previous pass. Re-verified on 2026-08-20 (revision
`2d10832a`): parser arms, reject arm, unconditional `--with-wasm` build
argument, and `--with-kimi`/`--with-vision`/`--with-nanocode` arms are all
unchanged; the defect remains exactly as described. Re-verified on 2026-08-25
(revision `57e8a36f`): `import-tenant.sh` is byte-unchanged since the previous
pass — parser at `:85-105` (reject arm `:102`), unconditional `--with-wasm`
build argument at `:1043`, and the `--with-kimi` (`:94,1046`), `--with-vision`
(`:96`), and retired `--with-nanocode` (`:91`) arms all still match. The defect
remains open.

Re-verified on 2026-12-20 (revision `39fac98a1`): the defect remains open and
the behavior is unchanged, but every line reference drifted because the script
grew substantially (lunardepth, opencode2, and toolchains flags were added).
The parser now spans `:146-174` with the reject arm at `:172`; the unconditional
`--with-wasm` build argument is at `:1290`; `--with-kimi` is at `:155,1265,1293`;
`--with-vision` is at `:166`; `--with-lunardepth`/`--with-opencode2` at
`:158-163`; and the retired `--with-nanocode` rejection at `:152`. The usage
blocks at `:30-33` and `:935-938` still do not document `--with-wasm`. Severity
assessed as Low, so no separate tracking work item was opened.
