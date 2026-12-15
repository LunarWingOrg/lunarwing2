#!/usr/bin/env node
// WI#1190: in-image gate for the kimi lane's commit pin.
//
// The lane installs an npm tarball, so KIMI_SOURCE_REF is provenance metadata
// rather than an install path: without this gate nothing in the image ties the
// commit to the version that `npm ci` actually installs, and the build would
// publish a provenance record naming a commit the image was never built from.
// The reviewed map (source-ref.json) names, per version, the commit, tarball
// and integrity hash; this script refuses any pair that disagrees with it.
//
// Usage: node verify-source-ref.mjs [directory]   (default /opt/kimi-cli)
// Reads KIMI_CODE_VERSION and KIMI_SOURCE_REF from the environment.

import { readFileSync } from "node:fs";
import { join } from "node:path";
import process from "node:process";

const directory = process.argv[2] || "/opt/kimi-cli";
const version = process.env.KIMI_CODE_VERSION || "";
const sourceRef = process.env.KIMI_SOURCE_REF || "";

function fail(message) {
  console.error(`kimi source-ref: ${message}`);
  process.exit(1);
}

function readJson(name) {
  try {
    return JSON.parse(readFileSync(join(directory, name), "utf8"));
  } catch (error) {
    fail(`cannot read ${name}: ${error.message}`);
    return undefined;
  }
}

const map = readJson("source-ref.json");
const lock = readJson("package-lock.json");
const releases = (map && map.releases) || {};
const packageName = (map && map.package) || "";

if (packageName !== "@moonshot-ai/kimi-code" || !version) {
  fail("expected @moonshot-ai/kimi-code and a non-empty KIMI_CODE_VERSION");
}
if (!/^[0-9a-f]{40}$/.test(sourceRef)) {
  fail(`KIMI_SOURCE_REF must pin a full 40-hex commit, got ${JSON.stringify(sourceRef)}`);
}
const release = releases[version];
if (!release) {
  fail(`source-ref.json has no reviewed entry for version ${JSON.stringify(version)}`);
}
if (release.source_ref !== sourceRef) {
  fail(
    `${version} was built from ${release.source_ref}, not ${sourceRef}; ` +
      "move KIMI_SOURCE_REF and source-ref.json together with KIMI_CODE_VERSION",
  );
}
const installed = ((lock && lock.packages) || {})[`node_modules/${packageName}`];
if (!installed || installed.version !== version) {
  fail(`package-lock.json does not install ${packageName}@${version}`);
}
if (typeof release.tarball !== "string" || !release.tarball.trim() || installed.resolved !== release.tarball) {
  fail(`package-lock.json tarball ${installed.resolved} differs from the reviewed ${release.tarball}`);
}
if (typeof release.integrity !== "string" || !release.integrity.trim() || installed.integrity !== release.integrity) {
  fail("package-lock.json integrity differs from the reviewed integrity");
}
console.log(`kimi source-ref: ${packageName}@${version} verified at ${sourceRef}`);
