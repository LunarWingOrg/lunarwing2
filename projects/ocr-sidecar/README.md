# LunarWing OCR Sidecar

Lightweight OCR and vision analysis sidecar service for LunarWing. Provides a REST API for text extraction (Tesseract) and vision-language understanding (Qwen3-VL) with smart routing.

Inbound XMPP images are automatically sent to the versioned
`/v1/vision/analyze` endpoint when the daemon has `VISION_SERVICE_URL`
configured. The daemon applies `VISION_AUTH_TOKEN` at the host boundary when set,
injects bounded OCR/VL text into attachment context, and preserves original
image bytes for provider-native multimodal handling.
The explicit `vision-analyze` WASM tool uses the same host-injected credential,
scoped to the configured sidecar origin and versioned API path.

## Quick Start

```bash
# Build and run with Docker Compose
cd projects/ocr-sidecar
podman compose up --build

# Or with Podman
podman compose up --build

# Or run locally (requires Rust + Tesseract)
cargo run
```

## API

### POST /ocr
Extract text from an image (Phase 1, backward compatible).

**Request:**
```json
{
  "image": "<base64-encoded image>"
}
```

**Response:**
```json
{
  "text": "extracted text...",
  "engine": "tesseract",
  "model": null,
  "elapsed_ms": 142
}
```

### POST /vision/analyze
Unified vision analysis endpoint with smart routing (Phase 2).

**Request:**
```json
{
  "image": "<base64-encoded image>",
  "mode": "text | describe | auto",
  "prompt": "optional custom question",
  "ocr_lang": "eng",
  "detail_level": "low | medium | high"
}
```

| Field | Required | Description |
|-------|----------|-------------|
| `image` | yes | Base64-encoded image bytes (standard alphabet, no `data:` prefix). A filesystem path is rejected with an explanatory error: this service cannot read the caller's files. |
| `mode` | no | `text`=OCR only, `describe`=VL only, `auto`=smart routing (default: auto) |
| `prompt` | no | Custom question for VL backend |
| `ocr_lang` | no | Tesseract language (default: eng) |
| `detail_level` | no | Controls VL token budget (default: medium) |

**Response:**
```json
{
  "mode_used": "text | describe | hybrid",
  "ocr": {
    "full_text": "extracted text...",
    "blocks": [
      { "text": "block text", "confidence": 0.97, "bbox": [x1, y1, x2, y2] }
    ],
    "avg_confidence": 0.94
  },
  "vision": {
    "description": "A white pegasus with orange-highlighted mane...",
    "prompt_answer": "The left image has warmer orange tones."
  },
  "meta": {
    "backends_used": ["tesseract", "qwen3vl"],
    "latency_ms": 512,
    "tokens_used": 128,
    "degradation": "vision backend not configured (VL_URL unset); answered with OCR only"
  }
}
```

`meta.degradation` is omitted when the requested mode was fully honoured. It is
present when a `describe` (or vision-routed `auto`) request was answered by OCR
only, either because no vision backend is configured or because the vision call
failed — check it before treating `mode_used: "text"` as a normal OCR result.

**Smart Routing (`mode=auto`):**
1. Runs OCR first (always — cheap and fast)
2. If avg_confidence >= 0.85 AND prompt looks text-related → returns OCR only
3. If avg_confidence < 0.85 OR prompt is semantic/aesthetic → also runs VL, returns hybrid
4. Keyword heuristics: OCR-primary `["read", "say", "text", "extract"]`, VL-primary `["describe", "compare", "which", "looks", "color"]`

### GET /health
Health check endpoint on the dedicated operational listener (default
`http://127.0.0.1:8089/health`; no auth required). Keeping this listener
separate from the OCR API prevents saturated inference traffic from starving
health probes.

**Response:**
```json
{
  "status": "ok",
  "tesseract_version": "tesseract 5.3.1",
  "uptime_secs": 0,
  "vl_available": false
}
```

`vl_available` is `true` when `VL_URL` is configured.

### GET /metrics
Prometheus metrics endpoint on the API listener (default port `8088`; no auth
required). Emits `text/plain` Prometheus format.

**Enabled by default.** Disable with `ENABLE_PROMETHEUS=false`.

Exposes counters (`requests_total`, `cache_hits_total`, `errors_total`, `vl_tokens_used_total`), gauges (`cache_hit_ratio`, `cache_entries`, `vl_available`, `uptime_seconds`, `avg_latency_ms`), and histograms (`request_duration_seconds`, `ocr_confidence`).

```yaml
# Prometheus scrape config
scrape_configs:
  - job_name: 'lunarvision'
    scrape_interval: 15s
    static_configs:
      - targets: ['127.0.0.1:8088']
```

### GET /vision/metrics
JSON operational metrics endpoint (no auth required). It is available on both
the API listener (`8088`) and dedicated operational listener (`8089`), so the
host health pipeline needs only the published `vision_health` port.

**Response:**
```json
{
  "total_requests": 1523,
  "ocr_requests": 987,
  "vision_requests": 536,
  "cache_hits": 342,
  "cache_misses": 194,
  "rate_limited": 12,
  "cache_hit_rate": 0.638,
  "avg_latency_ms": 245
}
```

## Authentication

Set `LUNARWING_AUTH_TOKEN` to require bearer authentication on the OCR and
vision-analysis POST APIs:

```bash
export LUNARWING_AUTH_TOKEN="your-secret-token"
```

Authenticated requests use:
```
Authorization: Bearer <token>
```

Operational (`/health`, `/vision/metrics`, `/metrics`) and OpenAPI endpoints
remain unauthenticated; bind or publish them only on trusted interfaces.

## CLI Wrapper

The `ic-ocr` script wraps the API for easy command-line usage:

```bash
# Basic OCR (backward compatible)
./ic-ocr /tmp/screenshot.png

# Full JSON response
./ic-ocr --json /tmp/screenshot.png

# Vision analysis with auto-routing
./ic-ocr --mode auto /tmp/screenshot.png

# Vision analysis with custom prompt
./ic-ocr --mode describe --prompt "What colors are in this image?" /tmp/screenshot.png

# Custom port
OCR_PORT=8088 ./ic-ocr /tmp/screenshot.png
```

## Environment Variables

| Variable | Default | Description |
|----------|---------|-------------|
| `OCR_PORT` | `8088` | HTTP server port (OCR + vision API, Prometheus and JSON metrics) |
| `OCR_HEALTH_PORT` | `8089` | Dedicated operational port (`/health` and `/vision/metrics`) |
| `LUNARWING_AUTH_TOKEN` | none | Bearer token for OCR and vision-analysis POST APIs |
| `VL_URL` | none | Vision-Language backend URL (e.g., llama.cpp OpenAI-compatible endpoint) |
| `VL_API_KEY` | none | API key for VL backend (optional) |
| `VL_MODEL` | `qwen3-vl` | VL model name |
| `VL_TIMEOUT_SECS` | `30` | Timeout for VL backend requests |
| `ENABLE_PADDLEOCR` | `false` | Enable PaddleOCR fallback when Tesseract confidence < 0.7 |
| `ENABLE_CACHE` | `true` | Enable response caching (5 min TTL) |
| `ENABLE_PROMETHEUS` | `true` | Enable `/metrics` Prometheus endpoint |
| `RATE_LIMIT_PER_SECOND` | `10` | Per-IP rate limit for OCR/vision endpoints |

## Supported Image Formats

- PNG
- JPEG
- WebP
- TIFF

Maximum decoded image size: 10MB. The HTTP request-body limit includes room
for base64 expansion and JSON framing; decoded bytes are checked separately.

## Error Responses

All errors return JSON:
```json
{
  "error": "error_code",
  "detail": "Human-readable message",
  "code": 400
}
```

Common error codes:
- `401` - Unauthorized (missing/invalid token)
- `413` - Payload Too Large (>10MB)
- `415` - Unsupported Media Type (invalid image format)
- `400` - Bad Request (malformed JSON or base64)
- `429` - Too Many Requests (rate limit exceeded)
- `500` - OCR Engine Failure

## Deployment

### Docker
```bash
docker build -t lunarwing/ocr-sidecar .
docker run -p 127.0.0.1:8088:8088 -p 127.0.0.1:8089:8089 \
  -e LUNARWING_AUTH_TOKEN=secret lunarwing/ocr-sidecar
```

### Podman
```bash
podman build -t lunarwing/ocr-sidecar .
podman run -p 127.0.0.1:8088:8088 -p 127.0.0.1:8089:8089 \
  -e LUNARWING_AUTH_TOKEN=secret lunarwing/ocr-sidecar
```

### External instance on a GPU host

A LunarWing host can use a LunarVision instance on another machine. The remote
base URL must be an **HTTPS origin** (no credentials, path, query, or fragment),
and the remote sidecar must set a strong `LUNARWING_AUTH_TOKEN`. Keep the
sidecar's HTTP listeners bound to loopback and terminate TLS with a reverse
proxy or private-network ingress. For example, Caddy can preserve the dedicated
operational listener while presenting one origin to clients:

```caddyfile
vision.example.com {
    handle /health {
        reverse_proxy 127.0.0.1:8089
    }
    handle /vision/metrics {
        reverse_proxy 127.0.0.1:8089
    }
    handle {
        reverse_proxy 127.0.0.1:8088
    }
}
```

Restrict ingress to trusted LunarWing hosts or a private VPN. `/health` and
`/vision/metrics` are intentionally unauthenticated; the analysis APIs require
the bearer token. Use a certificate trusted by the client machine's system
trust store—there is no insecure TLS bypass.

For a managed tenant, place the matching bearer token in a root-readable,
one-line file and switch atomically:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh configure-vision-external luna1 \
  --url https://vision.example.com \
  --token-file /root/lunarvision-luna1.token
```

The command health-checks the remote instance before changing configuration,
removes the tenant's local LunarVision unit/container, stores only the URL in
the ports registry, updates the mode-`0600` daemon environment, and restarts the
daemon if it is running. `start-tenant` subsequently verifies the external
instance without trying to start a local sidecar. Return to local operation with:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh configure-vision-local luna1
```

For an unmanaged single-node daemon, set `VISION_SERVICE_URL` to the HTTPS
origin and `VISION_AUTH_TOKEN` to the matching token before startup. The
`vision-analyze` tool receives the URL from the host, permits only that exact
origin's `/v1/` POST endpoints, and injects the token inside the host boundary.

### systemd and OpenRC

For production multi-tenant deployments, use `ic/scripts/lunarwing-mt-admin.sh`.
Local mode renders systemd user Quadlets (with a supervised fallback on older
Podman) or OpenRC health and crash-supervisor units, publishes registry-assigned
API and health ports, recreates stale containers when image/env/port contracts
change, and refuses a start that never becomes healthy. External mode uses the
operator-managed HTTPS lifecycle described above. See `PODMAN_DEPLOYMENT.md`
for the standalone local-service templates.

## Architecture

```
┌─────────────────────────────────────────────────┐
│         Vision Service (Rust/warp)              │
│         API 8088 · operations 8089              │
│                                                 │
│  Phase 1:                                       │
│  ┌──────────────────┐                           │
│  │  POST /ocr       │──→ Tesseract              │
│  └──────────────────┘                           │
│                                                 │
│  Phase 2:                                       │
│  ┌──────────────────┐   ┌─────────────────────┐ │
│  │ POST /vision/    │   │  Smart Router       │ │
│  │      analyze     │──→│                     │ │
│  └──────────────────┘   │  ┌───────────────┐  │ │
│                         │  │ OCR Engine    │  │ │
│                         │  │ Tesseract ────┤  │ │
│                         │  └───────────────┘  │ │
│                         │  ┌───────────────┐  │ │
│                         │  │ VL Engine     │  │ │
│                         │  │ Qwen3-VL ─────┤  │ │
│                         │  │ (llama.cpp)   │  │ │
│                         │  └───────────────┘  │ │
│                         │  ┌───────────────┐  │ │
│                         │  │ Response      │  │ │
│                         │  │ Merger        │  │ │
│                         │  └───────────────┘  │ │
│                         └─────────────────────┘ │
│                                                 │
│  ┌──────────────────┐                           │
│  │  GET /health     │──→ backend status check   │
│  └──────────────────┘                           │
└─────────────────────────────────────────────────┘

External:
  ic-ocr (bash) ──→ POST /ocr
  LunarWing (http tool) ──→ POST /vision/analyze
  WASM tool (Phase 4)   ──→ POST /vision/analyze
```

## Phase 3 Features

### PaddleOCR Fallback
When `ENABLE_PADDLEOCR=true`, if Tesseract confidence < 0.7, the service automatically tries PaddleOCR and uses the better result.

### Response Caching
When `ENABLE_CACHE=true` (default), responses are cached for 5 minutes based on image hash + prompt + mode. Identical requests return cached results instantly.

### Rate Limiting
All `/ocr` and `/vision/analyze` endpoints are rate-limited per IP (default: 10 req/s). Excess requests receive `429 Too Many Requests` with "Rate limit exceeded".

### Metrics
`GET /vision/metrics` provides real-time counters for requests, cache performance, and rate limiting.

## Phase 4: WASM Tool Integration

The `vision-analyze-tool` WASM component provides native LunarWing integration.

### Installation

```bash
# Build the WASM component
cd ic/tools-src/vision-analyze
cargo build --target wasm32-wasi --release

# Register with LunarWing
lunarwing tool install target/wasm32-wasi/release/vision_analyze_tool.wasm
```

### Usage from LunarWing

```
@vision_analyze image="<base64-data>" mode="auto"
@vision_analyze image="<base64-data>" mode="describe" prompt="What colors are in this image?"
@vision_analyze image="<base64-data>" mode="text" ocr_lang="eng"
```

### Tool Parameters

| Parameter | Required | Description |
|-----------|----------|-------------|
| `image` | yes | Base64-encoded image bytes. A workspace path is rejected with an explanatory error — base64-encode the file first. |
| `mode` | no | `text`, `describe`, or `auto` (default: auto) |
| `prompt` | no | Custom question for vision analysis |
| `ocr_lang` | no | OCR language code (default: eng) |

### Environment Variables

| Variable | Default | Description |
|----------|---------|-------------|
| `VISION_SERVICE_URL` | `http://127.0.0.1:8088` | Vision service endpoint |
| `VISION_AUTH_TOKEN` | none | Bearer token for authentication |

## License

AGPLv3 — same as LunarWing
