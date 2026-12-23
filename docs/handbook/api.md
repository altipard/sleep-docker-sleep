# HTTP API

Base: `http://<admin.bind>` (default `http://127.0.0.1:9900`). With `admin.token` set,
`/api/*`, `/_sds/check/*` and `/_sds/wait/*` require the header `X-SDS-Token: <token>` or
`Authorization: Bearer <token>`; otherwise `401`.

Interactive documentation (Swagger UI) is at `http://<admin.bind>/docs`, linked from the
web overview; the OpenAPI 3.1 specification is at `/openapi.json`. Both need no token.
Swagger UI and its assets are embedded in the binary and served locally; no CDN or
internet connection is needed and no third-party script runs in the admin origin.

## Overview

| Method | Path | Response |
|---|---|---|
| GET | `/healthz` | `ok` (text) |
| GET | `/` | web overview (HTML) |
| GET | `/docs` | Swagger UI (HTML) |
| GET | `/openapi.json` | OpenAPI specification |
| GET | `/_sds/check/<group>` | forward-auth, see [Reverse proxy](reverse-proxy.md) |
| GET | `/_sds/wait/<group>` | waiting page (HTML), `503` while not `running`, `404` for an unknown group |
| GET | `/api/v1/status` | overall state (JSON) |
| GET | `/api/v1/groups/<group>` | one group (JSON), `404` if unknown |
| POST | `/api/v1/groups/<group>/wake` | `202` immediately; with `?wait=true` blocking: `200` ready, `502` start failed, `504` timeout, `503` overloaded; `409` while on hold |
| POST | `/api/v1/groups/<group>/sleep` | `202` |
| POST | `/api/v1/groups/<group>/hold` | `202`; stops the group and blocks every wake until release |
| POST | `/api/v1/groups/<group>/release` | `202`; lifts the hold, does not start the group |
| GET | `/api/v1/events` | server-sent events: `status` (every 2 s and on every event) and `event` |

## `GET /api/v1/status`

```json
{
  "version": "0.1.0",
  "now_ms": 1792694670391,
  "uptime_ms": 47923,
  "docker": "unix:///var/run/docker.sock",
  "last_discovery_ms": 1792694652487,
  "warnings": [],
  "defaults": {
    "idle_timeout": "30m",
    "busy_check": false,
    "busy_cpu": 5,
    "busy_net": 50,
    "start_timeout": "1m 30s",
    "stop_timeout": "20s",
    "start_grace": "5s",
    "health": "docker",
    "wake": "hold",
    "hold_timeout": "1m",
    "max_waiters": 200
  },
  "groups": [
    {
      "name": "shop",
      "state": "running",
      "held": false,
      "state_since_ms": 1792694670314,
      "last_activity_ms": 1792694670323,
      "inflight": 0,
      "requests_total": 5,
      "wakes_total": 2,
      "sleeps_total": 1,
      "members": [
        { "name": "shop-app-1", "id": "73b46efff4f4", "running": true, "health": "healthy",
          "usage": { "cpu_millicores": 340, "memory_bytes": 186646528, "net_bytes_per_sec": 20480 } }
      ],
      "usage": { "cpu_millicores": 340, "memory_bytes": 186646528, "net_bytes_per_sec": 20480 },
      "last_usage": { "cpu_millicores": 340, "memory_bytes": 186646528, "net_bytes_per_sec": 20480 },
      "busy": "shop-app-1: 34% CPU",
      "last_busy_ms": 1792694668120,
      "last_error": null,
      "warnings": [],
      "source": "labels",
      "settings": {
        "idle_timeout": "15m",
        "busy_check": true,
        "busy_cpu": 5,
        "busy_net": 50,
        "start_timeout": "1m 30s",
        "stop_timeout": "20s",
        "start_grace": "5s",
        "health": "docker",
        "wake": "hold",
        "hold_timeout": "1m",
        "max_waiters": 200
      }
    }
  ],
  "events": [
    { "ts_ms": 1792694670314, "group": "shop", "kind": "waking", "message": "starting 1 container(s)" }
  ]
}
```

Times are Unix milliseconds. The remaining time until sleep is
`max(last_activity_ms, last_busy_ms) + idle_timeout - now_ms` (only while
`state = running`; without `last_activity_ms`, `state_since_ms` takes its place). While
`busy` is set there is none: the time starts when the load is over. With `busy_check` a
result of zero or less means the group waits for a measurement without load, not that it
is about to stop.

`usage` is the average over the last 15 seconds: `cpu_millicores` (1000 = one core),
`memory_bytes` (without the inactive page cache) and `net_bytes_per_sec` (received plus
sent, `null` when Docker has no values, e.g. with host networking). A member's `usage` is
`null` while it is not running or not measured yet; the first values appear about 15
seconds after a start. The group's `usage` is the sum of its containers and `null` unless
all of them are measured. `last_usage` keeps the last sum while the group sleeps and is
`null` after a restart of `sds`. `busy` and `last_busy_ms` are only set with
[`busy_check`](configuration.md#busy-check).

`defaults` holds the default settings of this daemon: the
[`[defaults]`](configuration.md#defaults-and-group-settings) of `sds.toml`, with the built-in values for
everything not set there. `settings` of a group are the effective values; where they differ
from `defaults`, the group's labels or its `[groups.<name>]` entry set them.

`state`: `stopped`, `starting`, `running`, `stopping`, `failed`. `held` is `true` while
the group is on hold (see [Operations](operations.md#keeping-a-group-down)).
A member's `health`: `none`, `starting`, `healthy`, `unhealthy`.
`source`: `labels` or `config`.
An event's `kind`: `discovered`, `removed`, `waking`, `running`, `start_failed`,
`sleeping`, `stopped`, `stop_failed`, `external`, `held`, `released`, `warning`.

## Examples

```bash
# all sleeping groups
curl -s http://127.0.0.1:9900/api/v1/status | jq -r '.groups[] | select(.state=="stopped") | .name'

# groups with their own idle timeout
curl -s http://127.0.0.1:9900/api/v1/status | jq -r '.defaults.idle_timeout as $d | .groups[] | select(.settings.idle_timeout != $d) | .name'

# wake a group and wait (an operator wake: it also retries right after a failed start)
curl -s -X POST 'http://127.0.0.1:9900/api/v1/groups/shop/wake?wait=true' | jq .result

# keep a group stopped for maintenance, then hand it back to traffic
curl -s -X POST http://127.0.0.1:9900/api/v1/groups/shop/hold
curl -s -X POST http://127.0.0.1:9900/api/v1/groups/shop/release

# with admin.token set
curl -s -H "X-SDS-Token: $SDS_TOKEN" http://127.0.0.1:9900/api/v1/status

# live events
curl -N http://127.0.0.1:9900/api/v1/events

# the specification, e.g. for a client generator
curl -s http://127.0.0.1:9900/openapi.json
```
