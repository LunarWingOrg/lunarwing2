# Vendored frontend libraries

These libraries are vendored so the web gateway UI works in offline,
air-gapped, and private-network installs (no CDN dependency). Pinned
versions; keep the SRI hashes in `index.html` in sync when upgrading.

| File | Project | Version | License |
| --- | --- | --- | --- |
| `purify-3.5.3.min.js` | [DOMPurify](https://github.com/cure53/DOMPurify) | 3.5.3 | Apache-2.0 OR MPL-2.0 (`DOMPurify.LICENSE`, `DOMPurify.LICENSE-MPL`) |
| `marked-18.4.5.umd.js` | [marked](https://github.com/markedjs/marked) | 18.4.5 | MIT (`marked.LICENSE`) |

## Upgrade rules

1. **The filename carries the version, and the version is part of the cache
   key.** Both bundles are served `public, max-age=31536000, immutable`, and
   `index.html` is served `no-cache`. A browser that already cached
   `/vendor/<old>` will keep the old bytes for a year, so changing only the
   bytes and the `integrity` value makes the browser reject the cached copy
   and the renderer silently degrades to escaped plain text. Any content
   change therefore needs a new filename in `index.html`, the route in
   `server.rs`, and the `include_str!` there.
2. **Recompute SRI from the committed bytes.** The `integrity` attributes in
   `index.html` must be `sha384-` + base64 of SHA-384 over the exact file
   served by the gateway:

   ```bash
   openssl dgst -sha384 -binary ic/src/channels/web/static/vendor/purify-3.5.3.min.js | openssl base64 -A
   ```

   `channels::web::server::tests::vendor_script_integrity_matches_served_bytes`
   fails if the two drift apart, and
   `vendor_scripts_are_served_at_versioned_paths_only` checks the served
   bytes and cache header.
3. **Record provenance.** Add or update the artifact source, version and
   license in the table above and in the section below.

## Artifact sources (WI#1353)

Both bundles are the **verbatim bytes from the published npm tarballs**, not a
re-minified or CDN-transformed copy, so they can be re-fetched and compared
byte for byte. DOMPurify ships `dist/purify.min.js` minified upstream; marked
18.x ships only an unminified `lib/marked.umd.js`, so the vendored file is
unminified (75 KB, gzip-compressed by the gateway's `CompressionLayer`).

| File | Source path in tarball | npm tarball | tarball `sha512` (npm `dist.integrity`) |
| --- | --- | --- | --- |
| `purify-3.5.3.min.js` | `package/dist/purify.min.js` | `https://registry.npmjs.org/dompurify/-/dompurify-3.5.3.tgz` | `sha512-9BxfUHwd3IaEyVPtuPJtby9zT4rMmVY3KRJ3AloWZvEa2l1poVqHB+fknyv8ySOWDfNFXays4eEzqNP2/uesxQ==` |
| `marked-18.4.5.umd.js` | `package/lib/marked.umd.js` | `https://registry.npmjs.org/marked/-/marked-18.4.5.tgz` | `sha512-iabnNqolmUQPpe52I8bWvcPRrqf7Ytl5pxF1Yq3X0A1/+qiCQG0Oj4Pj63WwLuryY0E/Uc6hr852m0VfmKfjlA==` |

License files are likewise verbatim from the same tarballs: `LICENSE` and
`LICENSE-MPL` for DOMPurify (upstream split the previously combined file),
`LICENSE` for marked.

Verify a download before committing it:

```bash
npm pack dompurify@3.5.3 marked@18.4.5
sha512sum dompurify-3.5.3.tgz marked-18.4.5.tgz   # must match dist.integrity
```

## Rendering compatibility (WI#1353)

Checked with the shipped `renderMarkdown()` / `sanitizeRenderedHtml()` in
`app.js`, rendering the same inputs in headless Chromium under the gateway's
response policy and diffing the resulting DOM:

* DOMPurify 3.5.3 with marked 17.0.2 (step 1) — no differences from the
  previous pair.
* DOMPurify 3.5.3 with marked 18.4.5 (step 2, the committed pair) — no
  differences from step 1.

The covered cases are normal messages, tool output, links, fenced code with
copy buttons, escaped HTML error pages, prose that mentions HTML tags, and the
filtered constructs (`<script>`, `<style>`, `<iframe>`, `onerror`/`onload`
including a newline-split handler, inline `style`, and `javascript:` links).
marked 18 changed its package `type` to `module` and its default export to
ESM; the vendored UMD build still assigns the global `marked` with a
synchronous `marked.parse()`, which is the only API `app.js` uses. No parser
incompatibility was found, and no `app.js` change was needed.

`tests/e2e/scenarios/test_vendor_renderer.py` keeps the step 2 behaviour under
test. Step 1 is a historical comparison: it needs the pre-upgrade marked
bundle, which is no longer in the tree, so it is not part of the suite.
