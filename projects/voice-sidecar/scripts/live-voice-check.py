#!/usr/bin/env python3
"""Live LunarVoice synthesis/selection evidence harness (WI#1252).

Posts the same short phrase to POST /v1/voice/synthesize for every configured
voice name, decodes the returned base64 WAV in-process, and records a compact
per-name verdict. Playability is asserted by structural WAV validation plus a
decoded-PCM check (declared data length matches the payload, the sample rate is
positive, and the PCM is not digital silence), which is stronger evidence than
byte length alone.

Usage:
    live-voice-check.py --base-url http://127.0.0.1:40030 \
        --token-file /run/user/<uid>/wi1252-token \
        --voices-json voices.json --out results.json

The token is read from a file so it never appears in argv, the environment of a
child, or the recorded artifact.
"""

from __future__ import annotations

import argparse
import base64
import json
import struct
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path

PHRASE = "LunarWing voice check."
WAV_HEADER_BYTES = 44


def post_synthesize(
    base_url: str,
    token: str,
    body: dict[str, object],
    timeout: float,
) -> tuple[int, dict[str, object] | None, str]:
    """POST one synthesize request and return (status, json-or-None, raw)."""
    request = urllib.request.Request(
        f"{base_url}/v1/voice/synthesize",
        data=json.dumps(body).encode("utf-8"),
        headers={
            "content-type": "application/json",
            "authorization": f"Bearer {token}",
        },
        method="POST",
    )
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            raw = response.read().decode("utf-8", errors="replace")
            return response.status, json.loads(raw), raw
    except urllib.error.HTTPError as error:
        raw = error.read().decode("utf-8", errors="replace")
        try:
            return error.code, json.loads(raw), raw
        except json.JSONDecodeError:
            return error.code, None, raw


def decode_wav(payload: bytes) -> dict[str, object]:
    """Structurally validate a RIFF/WAVE payload and summarize its PCM."""
    result: dict[str, object] = {
        "bytes": len(payload),
        "riff": payload[:4] == b"RIFF",
        "wave": payload[8:12] == b"WAVE",
        "pcm_ok": False,
        "sample_rate": 0,
        "channels": 0,
        "bits": 0,
        "declared_data_bytes": 0,
        "actual_data_bytes": 0,
        "nonzero_samples": 0,
        "peak": 0,
        "silent": True,
    }
    if len(payload) < WAV_HEADER_BYTES or not result["riff"] or not result["wave"]:
        return result
    channels, sample_rate, _, _, bits = struct.unpack_from("<HIIHH", payload, 22)
    declared = struct.unpack_from("<I", payload, 40)[0]
    actual = len(payload) - WAV_HEADER_BYTES
    pcm = payload[WAV_HEADER_BYTES:]
    sample_count = len(pcm) // 2
    nonzero = 0
    peak = 0
    for index in range(sample_count):
        value = struct.unpack_from("<h", pcm, index * 2)[0]
        if value:
            nonzero += 1
            magnitude = value if value > 0 else -value
            if magnitude > peak:
                peak = magnitude
    result.update(
        {
            "sample_rate": sample_rate,
            "channels": channels,
            "bits": bits,
            "declared_data_bytes": declared,
            "actual_data_bytes": actual,
            "nonzero_samples": nonzero,
            "peak": peak,
            "silent": nonzero == 0,
            "pcm_ok": (
                channels == 1
                and bits == 16
                and sample_rate > 0
                and declared == actual
                and sample_count > 0
                and nonzero > 0
            ),
        }
    )
    return result


def evaluate(
    status: int,
    payload: dict[str, object] | None,
    requested: str | None,
    expect_ok: bool,
) -> dict[str, object]:
    """Build one evidence record from a synthesize response."""
    record: dict[str, object] = {
        "requested": requested if requested is not None else "<omitted>",
        "status": status,
    }
    if status != 200 or payload is None:
        record["error"] = (payload or {}).get("error", "<unparsed>")
        record["detail"] = (payload or {}).get("detail", "")
        record["playable"] = False
        record["verdict"] = "PASS" if not expect_ok else "FAIL"
        return record
    audio_b64 = str(payload.get("audio", ""))
    try:
        raw_audio = base64.b64decode(audio_b64, validate=True)
    except Exception as error:  # noqa: BLE001 - recorded, not raised
        record["decode_error"] = str(error)
        record["playable"] = False
        record["verdict"] = "FAIL"
        return record
    wav = decode_wav(raw_audio)
    record["echoed_voice"] = payload.get("voice")
    record["format"] = payload.get("format")
    record["sample_rate_field"] = payload.get("sample_rate")
    record["duration_ms"] = payload.get("duration_ms")
    record["wav"] = wav
    record["playable"] = bool(wav["pcm_ok"])
    record["echo_ok"] = (
        True if requested is None else payload.get("voice") == requested
    )
    record["verdict"] = "PASS" if (record["playable"] and record["echo_ok"]) else "FAIL"
    return record


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--base-url", required=True)
    parser.add_argument("--token-file", required=True)
    parser.add_argument("--voices-json", required=True)
    parser.add_argument("--out", required=True)
    parser.add_argument("--timeout", type=float, default=120.0)
    parser.add_argument("--rate-limit-per-sec", type=float, default=4.0)
    parser.add_argument("--save-audio-dir", default="")
    parser.add_argument(
        "--mode", default="all", choices=["all", "names", "misc", "speaker"]
    )
    args = parser.parse_args()

    token = Path(args.token_file).read_text(encoding="utf-8").strip()
    if not token:
        print("empty token file", file=sys.stderr)
        return 2
    voices = json.loads(Path(args.voices_json).read_text(encoding="utf-8"))["voices"]
    interval = 1.0 / args.rate_limit_per_sec

    results: dict[str, object] = {
        "phrase": PHRASE,
        "base_url": args.base_url,
        "started_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "names": [],
        "misc": [],
    }

    def run(body: dict[str, object], requested: str | None, expect_ok: bool) -> dict:
        status, payload, _ = post_synthesize(
            args.base_url, token, body, args.timeout
        )
        record = evaluate(status, payload, requested, expect_ok)
        time.sleep(interval)
        return record

    if args.mode in ("all", "names"):
        for name in voices:
            record = run({"text": PHRASE, "voice": name}, name, True)
            if args.save_audio_dir and record.get("playable"):
                # Re-request is unnecessary; audio is not retained in the record.
                pass
            results["names"].append(record)
            print(
                f"{record['verdict']:4} {record['status']} "
                f"{name:14} echo={record.get('echoed_voice')!r} "
                f"bytes={record.get('wav', {}).get('bytes')}",
                flush=True,
            )

    if args.mode == "speaker":
        # Resolve name -> speaker id by comparing the decoded PCM of a name
        # request against raw numeric speaker-id requests. A name matches the
        # speaker whose PCM is byte-identical, which identifies the resolved
        # speaker without relying on payload length.
        raw: dict[str, bytes] = {}
        for label, body, requested in [
            ("name", {"text": PHRASE, "voice": "af_heart"}, "af_heart"),
            ("id_3", {"text": PHRASE, "voice": "3"}, "3"),
            ("id_0", {"text": PHRASE, "voice": "0"}, "0"),
            ("name_alloy", {"text": PHRASE, "voice": "af_alloy"}, "af_alloy"),
        ]:
            status, payload, _ = post_synthesize(
                args.base_url, token, body, args.timeout
            )
            if status != 200 or payload is None:
                results["speaker"] = {
                    "label": label,
                    "status": status,
                    "verdict": "FAIL",
                }
                Path(args.out).write_text(
                    json.dumps(results, indent=1), encoding="utf-8"
                )
                print(f"FAIL {label} status={status}")
                return 1
            raw[label] = base64.b64decode(str(payload["audio"]))
            results.setdefault("speaker_pcm", {})[label] = len(raw[label])
            time.sleep(interval)
        name_pcm = raw["name"]
        matched = [label for label in ("id_3", "id_0") if raw[label] == name_pcm]
        alloy_matches_id0 = raw["name_alloy"] == raw["id_0"]
        heart_matches_id3 = raw["name"] == raw["id_3"]
        heart_matches_id0 = raw["name"] == raw["id_0"]
        results["speaker"] = {
            "af_heart_matches_speaker_3": heart_matches_id3,
            "af_heart_matches_speaker_0": heart_matches_id0,
            "af_alloy_matches_speaker_0": alloy_matches_id0,
            "pcm_identical_matches": matched,
            "verdict": "PASS"
            if (heart_matches_id3 and not heart_matches_id0 and alloy_matches_id0)
            else "FAIL",
        }
        Path(args.out).write_text(json.dumps(results, indent=1), encoding="utf-8")
        print(json.dumps(results["speaker"], indent=1))
        return 0 if results["speaker"]["verdict"] == "PASS" else 1

    if args.mode in ("all", "misc"):
        misc: list[dict[str, object]] = []
        misc.append(("omitted", run({"text": PHRASE}, None, True)))
        misc.append(("empty", run({"text": PHRASE, "voice": ""}, None, True)))
        misc.append(
            ("unknown", run({"text": PHRASE, "voice": "no_such_voice_xyz"}, "no_such_voice_xyz", False))
        )
        results["misc"] = [{"case": case, **record} for case, record in misc]
        for case, record in misc:
            print(
                f"{record['verdict']:4} {record['status']} case={case} "
                f"echo={record.get('echoed_voice')!r} error={record.get('error')!r}",
                flush=True,
            )

    Path(args.out).write_text(json.dumps(results, indent=1), encoding="utf-8")
    names = results["names"]
    failed = [r for r in names if r["verdict"] != "PASS"]
    print(f"\nnames: {len(names) - len(failed)}/{len(names)} PASS")
    if failed:
        for record in failed:
            print(f"  FAIL {record['requested']} status={record['status']}")
    return 0 if not failed else 1


if __name__ == "__main__":
    raise SystemExit(main())
