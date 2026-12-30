# Configuration

The server is configured with environment variables. Only `MEETKIT_KEYS` is required.

| Variable | Default | Meaning |
|---|---|---|
| `MEETKIT_KEYS` | none | API keys: `key:secret`, separated by commas. A secret needs at least 32 characters. The first one signs webhooks. |
| `PORT` | `7880` | HTTP API and WebSocket. Put HTTPS in front of it. |
| `MEETKIT_BIND_IP` | `0.0.0.0` | Address to listen on. |
| `MEETKIT_ROLE` | `all` | `rtc` only does calls, `recorder` only makes videos. See [separate recorders](separate-recorders.md). |
| `MEETKIT_REDIS_URL` | none | `redis://` or `rediss://`, where servers share the videos to make. Required for the roles `rtc` and `recorder`. |

Make a secret with `openssl rand -hex 32`. `meetkit-server --dev` starts without any settings and accepts
the key `devkey` with the secret `secret`. Never use that on a server others can reach.

## Media

| Variable | Default | Meaning |
|---|---|---|
| `MEETKIT_UDP_PORT` | `7882` | UDP media port, or `off`. |
| `MEETKIT_TCP_PORT` | `7881` | TCP media port, or `off`. On Railway: the port its TCP proxy forwards to. |
| `MEETKIT_PUBLIC_IP` | none | Address browsers reach both ports at. Needed when the machine doesn't have it itself, as in most clouds and containers. |
| `MEETKIT_UDP_ADVERTISE` | from the above | `host:port` for UDP, if different. Several separated by commas. |
| `MEETKIT_TCP_ADVERTISE` | from the above | `host:port` for TCP, if different. On Railway: its TCP proxy. |
| `MEETKIT_STUN_SERVER` | none | Finds our address from outside, for hosts without incoming UDP. On Railway: `stun.cloudflare.com:3478`. `off` turns it off. |
| `MEETKIT_TURN_URLS`, `MEETKIT_TURN_SECRET` | none | Your TURN relays, separated by commas, and their shared secret (`use-auth-secret` in coturn). |
| `MEETKIT_ICE_SERVERS` | none | Relays with fixed credentials instead: `[{"urls":["turns:…"],"username":"…","credential":"…"}]`. |
| `MEETKIT_WORKERS` | CPU cores, at most 8 | Threads that forward media. A room lives on one of them. |

See [deployment.md](deployment.md) for which of these your host needs.

## Rooms and your backend

| Variable | Default | Meaning |
|---|---|---|
| `MEETKIT_AUTO_CREATE` | on | Joining a room that doesn't exist creates it. `off` means only your backend can. |
| `MEETKIT_WEBHOOK_URLS` | none | Where to send [events](api.md#webhooks) of rooms and recordings that don't name an address, separated by commas. |

## Recording

| Variable | Default | Meaning |
|---|---|---|
| `MEETKIT_RECORDING` | on | `off` turns recording and HLS off. |
| `MEETKIT_RECORDING_DIR` | `recordings` | Folder for local recordings. `/recordings` in the container. |
| `MEETKIT_S3_BUCKET` | none | Store recordings in this bucket instead. Also needs the endpoint and both keys. |
| `MEETKIT_S3_ENDPOINT` | | Such as `https://<account>.r2.cloudflarestorage.com`. |
| `MEETKIT_S3_ACCESS_KEY`, `MEETKIT_S3_SECRET_KEY` | | |
| `MEETKIT_S3_REGION` | `auto` | |
| `MEETKIT_S3_PATH_STYLE` | on | `off` puts the bucket in the host name. |
| `MEETKIT_COMPOSE_LIMIT` | `1` | Videos made at the same time on this server, [after the recordings](recording.md#after-the-recording). Recording itself has no limit. |
| `MEETKIT_ENCODER_THREADS` | `1` | Per video. More only helps above 1080p30. |
| `MEETKIT_ASSET_DIR` | none | Folder with logos that recording options may name. |
| `MEETKIT_FONT_DIR` | none | More fonts for names. |
| `MEETKIT_HLS_URL` | `/hls` | Address in front of `/<id>/live.m3u8`, if you put a CDN there. |

## Watching over it

| Variable | Default | Meaning |
|---|---|---|
| `MEETKIT_METRICS_TOKEN` | none | Turns on `/metrics` in Prometheus format, for requests with `Authorization: Bearer <token>`. |
| `MEETKIT_LOG_FORMAT` | text | `json` for log collectors. |
| `RUST_LOG` | `info` | Log level, such as `meetkit_core=debug`. |

`/healthz` answers `ok`, or status 503 while shutting down.

`meetkit_jobs_running` counts the videos being made on a server. `meetkit_jobs_waiting` counts those that wait, and
with Redis every server reports all of them, so it tells you when to add a recorder.
