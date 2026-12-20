#!/usr/bin/env python3
"""Recompute the OMEMO-PQXDH known-answer transcript vectors.

This script encodes only the transcript definitions written in
``docs/plans/OMEMO_PQ_EXTENSION_PLAN.md`` (gate G7). It does not read the
peer's proto-XEP, the peer's fork, or any LunarWing source: the point is to
check that the transcripts as *written in the plan* are unambiguous enough to
be implemented without re-deriving them from the peer's specification.

It proves the plan's transcription. It is **not** interoperability evidence
and does not discharge gate G7: no LunarWing code produced these bytes, no
session was established and no peer was contacted.

Vectors are the peer's published known-answer values at proto-XEP revision
0.0.16 (monocles chat, commit f2bfba88dbf229b6d65f490d9aba8c7a41efe590).

Exits 0 when every vector matches, 1 otherwise. Standard library only.
"""

import hashlib
import struct
import sys

# Transcript labels and algorithm identifiers, as the plan writes them.
BUNDLE_LABEL = b"monocles:omemo2:pq-bundle:v4"
KEM_BINDING_LABEL = b"monocles:omemo2:kem-binding:v2"
KEX_AUTH_LABEL = b"monocles:omemo2:kex-auth:v1"

PQ_IK_ALG = b"ML-DSA-87"
KEM_ALG = b"ML-KEM-1024"


def u32(value):
    """Big-endian u32, as every transcript length and id field is encoded."""
    return struct.pack(">I", value)


def lp(value):
    """Length-prefixed field: u32_be(len(value)) || value."""
    return u32(len(value)) + value


def sha3_512(value):
    return hashlib.sha3_512(value).digest()


def bundle_identity_transcript(ik, pq_ik, signed_prekey_id, spk, kem_binding):
    """G7 / peer 4.9.1: the bytes both signatures cover."""
    return (
        BUNDLE_LABEL
        + lp(PQ_IK_ALG)
        + lp(ik)
        + lp(pq_ik)
        + u32(signed_prekey_id)
        + lp(spk)
        + lp(kem_binding)
    )


def kem_manifest(kem_prekeys):
    """Peer 4.9.1: 64 zero bytes when the bundle has no <kem-pk>, else the
    SHA3-512 over every <kem-pk> in bundle document order."""
    if not kem_prekeys:
        return b"\x00" * 64
    encoded = b"".join(u32(key_id) + lp(pub) for key_id, pub in kem_prekeys)
    return sha3_512(encoded)


def kem_binding(kem_spk_id, kem_spk, kem_prekeys):
    """G7 / peer 4.9.1: binds every ML-KEM prekey in the bundle."""
    return sha3_512(
        KEM_BINDING_LABEL
        + lp(KEM_ALG)
        + u32(kem_spk_id)
        + lp(kem_spk)
        + lp(kem_manifest(kem_prekeys))
    )


def kex_auth_transcript(sender, sid, ik, pq_ik, entries):
    """G7 / peer 4.9.7: the <pq-auth> handshake transcript.

    ``entries`` are (bare_jid, rid, decoded_key_bytes) triples. Each bare JID
    is lowercased with Unicode default case mapping; the resource is removed
    by the caller and no other JID normalization is applied. Entries are
    sorted by (JID bytes, rid, digest).
    """
    rows = sorted(
        (jid.lower().encode("utf-8"), rid, sha3_512(content))
        for jid, rid, content in entries
    )
    transcript = (
        KEX_AUTH_LABEL
        + lp(PQ_IK_ALG)
        + lp(sender.lower().encode("utf-8"))
        + u32(sid)
        + lp(ik)
        + lp(pq_ik)
        + u32(len(rows))
    )
    for jid_bytes, rid, digest in rows:
        transcript += lp(jid_bytes) + u32(rid) + u32(len(digest)) + digest
    return transcript


# Shared fixtures: the peer's 33-byte type-prefixed key encodings.
IK = b"\x05" + b"\x11" * 32
PQ_IK = b"\x22" * 2592
SPK = b"\x05" + b"\x33" * 32


def vector_bundle_transcript():
    digest = sha3_512(
        bundle_identity_transcript(
            ik=IK,
            pq_ik=PQ_IK,
            signed_prekey_id=7,
            spk=SPK,
            kem_binding=b"\x44" * 64,
        )
    )
    expected = (
        "51006cbeb032541274a0222b2b2e6ef68250803ccd9f8921ffcd8a93b4be7028"
        "dec4c46f0dfb1d50a3add5593871157dd0c1ce958d5aa35f320ffbdafcfd621a"
    )
    return "bundle identity transcript (4.9.1)", digest.hex(), expected


def vector_kem_binding():
    digest = kem_binding(
        kem_spk_id=1,
        kem_spk=b"\xAA" * 4,
        kem_prekeys=[(2, b"\xBB" * 3), (3, b"\xCC" * 5)],
    )
    expected = (
        "7f93e76279a9e5c4dffe34e20c809fb2d1ef8dafaebf26742725aa4a1eba4d0f"
        "fac892689509fa655a04fb8a6d6c0beff91f757ab714b6cb8c8cd3303c8c98f2"
    )
    return "kem binding (4.9.1)", digest.hex(), expected


def vector_handshake():
    digest = sha3_512(
        kex_auth_transcript(
            sender="Alice@Example.com",
            sid=42,
            ik=IK,
            pq_ik=PQ_IK,
            entries=[
                ("Bob@Example.org", 12, b"\x55" * 40),
                ("alice@example.com", 7, b"\x66" * 50),
                ("alice@example.com", 3, b"\x77" * 30),
            ],
        )
    )
    expected = (
        "281cdeaf99a47eadaa3d51a49ae09c743afc7478b943d9995f7db71ef0533679"
        "988c4923ebf5ed8c1e1407c199fe6a0dee8439c6f2385cbb527b924bb9859248"
    )
    return "handshake transcript (4.9.7)", digest.hex(), expected


def main():
    vectors = [vector_bundle_transcript(), vector_kem_binding(), vector_handshake()]
    failures = 0
    for name, computed, expected in vectors:
        matched = computed == expected
        failures += 0 if matched else 1
        print(f"{'match   ' if matched else 'MISMATCH'}  {name}")
        if not matched:
            print(f"          computed {computed}")
            print(f"          expected {expected}")

    if failures:
        print(f"\n{failures} of {len(vectors)} vectors did not reproduce.")
        return 1
    print(f"\nAll {len(vectors)} vectors reproduce from the plan's prose.")
    print("This validates the transcription only; it does not discharge gate G7.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
