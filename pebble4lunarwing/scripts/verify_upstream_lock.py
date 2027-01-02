#!/usr/bin/env python3
"""Check the reviewed Pebble lock override before a locked upstream build."""

import argparse
import hashlib
import pathlib
import re
import sys
import tomllib


# rustls/rustls-webpki: RUSTSEC-2026-0285 (TLS 1.3 handshake accepted across
# encryption-level boundaries; patched >= 0.23.45 / webpki 0.103.15).
# WI#409 additionally raises rustls to 0.23.46 for RUSTSEC-2026-0346/0347/
# 0348/0349 (session-secret Debug, ECH rejection, Brotli allocation, and
# unauthenticated key-exchange hints). The reviewed package allowlist stays
# the same; Dockerfile's digest pins the exact upgraded lock.
# 2026-10-20 (item 28, CVE-2026-111943): rustls-webpki raised to 0.103.16
# (RUSTSEC-2026-0382) and webpki-roots to 1.0.10 (RUSTSEC-2026-0381) — the
# distrusted emSign intermediate distrust pair; webpki-roots joins the
# allowlist for that raise.
# chacha20: 0.10.1 is yanked on crates.io (upstream's own pin); 0.10.2 is the
# identical-semver replacement, no advisory either way.
# 2026-10-24 (v2.1.7.0 item 3): quinn-proto 0.11.16 is affected by
# RUSTSEC-2026-0338/0339/0340/0341/0342 (QUIC DoS: remote panic, unbounded
# memory growth; patched >= 0.11.18 for 0338/0340 and >= 0.11.17 for
# 0339/0341/0342, all five clear at 0.11.19). quinn is locked through
# reqwest's weak `quinn?/ring` edge, `http3` is off by default, and no pebble
# build can compile it without an upstream manifest change (which would also
# change PEBBLE_REF and this lock), so it is lockfile-only for every pebble
# build — the pyo3 class .gitlab/scripts/check-lockfile-only-advisories.sh
# guards. quinn and quinn-udp move to the same patch levels as every other
# audited root (quinn 0.11.11 -> 0.11.12, quinn-udp 0.5.15 -> 0.5.16). Only
# the five bumped packages' version/checksum lines change; no dependency edge
# is re-pointed (run-214 NX-1).
# tokio 1.52.3 -> 1.53.3 clears RUSTSEC-2026-0386 (unsound safe AsyncFd
# constructors) and clipboard-win 5.4.1 -> 5.4.3 replaces a yanked pin, the
# same remediations already applied to the other roots on 2026-10-23.
# 2026-10-28 (advisory-db 40f5be6f): pulldown-cmark 0.13.4 is affected by
# RUSTSEC-2026-0414 (exponential event growth with ENABLE_WIKILINKS; patched
# >= 0.13.5). pebble renders model output through Options::all(), so the
# option is enabled and a few kilobytes of crafted Markdown can exhaust the
# worker's memory. 0.13.5 keeps the same dependency requirements and MSRV;
# only its version/checksum lines change (same recipe as the rows above).
# 2026-11-02: 0.13.6 fixes RUSTSEC-2026-0433 (quadratic parsing of nested
# image wikilinks with ENABLE_WIKILINKS), with the same package-only delta.
# 2026-11-11 (WI#610): rustix 1.1.4 -> 1.1.6 clears RUSTSEC-2026-0486
# (xattr functions mark unwritten bytes as initialized when given a
# zero-length buffer; affected >= 1.0.0, < 1.1.6). Re-pointing the `rustix`
# edge also changes fd-lock's whole record, so both names join the allowlist;
# no other package moves.
# 2026-11-22 (RUSTSEC-2026-0592): url 2.5.8 -> 2.5.9 clears a stack overflow
# in `Url::origin()` on nested `blob:` URLs (affected <= 2.5.8). url 2.5.9
# requires form_urlencoded ^1.2.3, so form_urlencoded 1.2.2 -> 1.2.3 moves
# with it; both keep their dependency edges, so only their version/checksum
# lines change.
# 2026-12-02: pin-project-lite 0.2.16-0.2.18 are yanked (0.2.19 fixes macro
# parsing that accepted project_replace together with PinnedDrop, breaking
# the drop guarantee). Upstream pins 0.2.17; 0.2.19 has the same (empty)
# normal dependency set, so only its version/checksum lines change.
# 2026-12-07 (WI#1087): serde_json 1.0.150 -> 1.0.157 clears
# RUSTSEC-2026-0649 (RawValue from a Map of untrusted data skips JSON
# validation) and RUSTSEC-2026-0650 (crafted "$serde_json::private::RawValue"
# bypasses the 128-level nesting limit and overflows the stack). Both are
# patched in 1.0.157 and the dependency set is unchanged, so only the
# version/checksum lines move.
# 2027-01-02 (WI#1358): tokio 1.53.3 -> 1.53.5 (newest patch on the 1.53 LTS
# line the brief pins; 1.53.4/1.53.5 are the only later releases on it) and
# rustls 0.23.46 -> 0.23.49. Both keep their dependency sets and MSRV, so only
# their version/checksum lines change.
# hyper is raised 1.10.1 -> 1.13.1 for the first time and joins the allowlist
# for that reason alone. At 1.13.1 hyper activates its `futures-channel`
# dependency only behind the `client` and `server` features, which the lock
# does not resolve, so the edge is dropped from hyper's record; every other
# hyper dependency (atomic-waker, bytes, futures-core, http, http-body,
# httparse, itoa, pin-project-lite, smallvec, tokio, want) stays. hyper 1.13.1
# also raises its optional `want` requirement to ^0.3.2, so want 0.3.1 -> 0.3.2
# moves with it and joins the allowlist too; want keeps its only edge
# (try-lock). h2 is not in this lock at all: the `http2` feature is off, so
# hyper's raised `h2 ^0.4.16` requirement (RUSTSEC-2026-0258) adds no record.
# The allowlist additions are therefore scoped to exactly two names: `hyper`
# and `want`, and the complete-record comparison below is unchanged, so an
# unexpected record, a metadata change or a digest mismatch still fails.
ALLOWED_PACKAGES = {
    "chacha20",
    "clipboard-win",
    "fd-lock",
    "form_urlencoded",
    "hyper",
    "pin-project-lite",
    "pulldown-cmark",
    "quinn",
    "quinn-proto",
    "quinn-udp",
    "rustix",
    "rustls",
    "rustls-webpki",
    "serde_json",
    "tokio",
    "url",
    "want",
    "webpki-roots",
}


def package_records(lock: dict) -> dict[tuple[str, str, str], dict]:
    records = {}
    packages = lock.get("package")
    if not isinstance(packages, list) or not packages:
        raise ValueError("Cargo.lock must contain package records")
    for package in packages:
        if not isinstance(package, dict):
            raise ValueError("invalid Cargo.lock package record")
        name, version, source = (
            package.get("name"), package.get("version"), package.get("source", "")
        )
        if not all(isinstance(field, str) for field in (name, version, source)):
            raise ValueError("invalid Cargo.lock package identity")
        identity = (name, version, source)
        if identity in records:
            raise ValueError(f"duplicate Cargo.lock package: {identity}")
        records[identity] = package
    return records


def check_package_delta(upstream: dict, patched: dict) -> None:
    # Compare the entire record, not textual version-line hunks. Additions,
    # removals and changes to checksums/sources/dependencies count equally.
    before = package_records(upstream)
    after = package_records(patched)
    changed = {
        identity[0]
        for identity in before.keys() | after.keys()
        if before.get(identity) != after.get(identity)
    }
    if not changed:
        raise ValueError("Cargo.lock override is a no-op — the pinned upstream lock no longer needs patching")
    extra = changed - ALLOWED_PACKAGES
    if extra:
        raise ValueError(f"Cargo.lock delta outside allowlist: {sorted(extra)}")
    before_metadata = {key: value for key, value in upstream.items() if key != "package"}
    after_metadata = {key: value for key, value in patched.items() if key != "package"}
    if before_metadata != after_metadata:
        raise ValueError("Cargo.lock metadata changed outside package allowlist")
    for name in sorted(changed):
        print(f"override: {name}")


def verify(upstream: pathlib.Path, patched: pathlib.Path, expected_digest: str) -> None:
    if not re.fullmatch(r"[0-9a-f]{64}", expected_digest):
        raise ValueError("expected lock SHA256 must be 64 lowercase hex characters")
    patched_bytes = patched.read_bytes()
    if hashlib.sha256(patched_bytes).hexdigest() != expected_digest:
        raise ValueError("patched Pebble Cargo.lock SHA256 does not match the reviewed pin")
    check_package_delta(
        tomllib.loads(upstream.read_text(encoding="utf-8")),
        tomllib.loads(patched_bytes.decode("utf-8")),
    )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("upstream", type=pathlib.Path)
    parser.add_argument("patched", type=pathlib.Path)
    parser.add_argument("expected_digest")
    args = parser.parse_args()
    try:
        verify(args.upstream, args.patched, args.expected_digest)
    except (OSError, UnicodeError, ValueError) as error:
        print(f"ERROR: {error}", file=sys.stderr)
        return 1
    print("Verified Pebble lock SHA256 and reviewed package-only delta.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
