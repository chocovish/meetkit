# Separate recorders

Making a video from an hour of meeting takes about ten minutes and two CPU cores. If that happens once in a while, one
server is all you need, and you can close this page. If it happens all day, move the work away from your calls:

```
                     ┌──────────────────┐
 Browsers ◄─────────►│  MeetKit (rtc)   │──── stores what people send ────►┌──────┐
 Your backend ──────►│  does the calls  │                                  │  S3  │
                     └────────┬─────────┘                 ┌───────────────►│      │
                              │ "RE_x is ready to         │ reads that,    └──────┘
                              │  become a video"          │ stores the MP4
                              ▼                           │
                          ┌───────┐    next job   ┌───────┴──────────┐
                          │ Redis │──────────────►│ MeetKit          │──► webhook to your backend:
                          └───────┘               │ (recorder) × any │    recording_ended
                                                  └──────────────────┘
```

**Your backend doesn't change.** It talks to the `rtc` server as before, and gets the same webhooks.

## Try it

This file has everything, including an S3 server. Save it as `compose.yml` and run
`docker compose up --scale recorder=2`:

```yaml
# compose.yml
x-meetkit: &meetkit
  image: vishalghosh28/meetkit
  environment: &settings
    MEETKIT_KEYS: mykey:change-me-to-32-or-more-characters
    MEETKIT_REDIS_URL: redis://:change-me@redis:6379
  depends_on: [redis, s3]
  restart: unless-stopped
  stop_grace_period: 30s

services:
  rtc:
    <<: *meetkit
    environment:
      <<: *settings
      MEETKIT_ROLE: rtc
      MEETKIT_PUBLIC_IP: 127.0.0.1
      MEETKIT_S3_ENDPOINT: http://s3:7070
      MEETKIT_S3_BUCKET: recordings
      MEETKIT_S3_REGION: us-east-1
      MEETKIT_S3_ACCESS_KEY: mykey
      MEETKIT_S3_SECRET_KEY: change-me-too
    ports: ["7880:7880", "7881:7881", "7882:7882/udp"]

  recorder:
    <<: *meetkit
    environment:
      <<: *settings
      MEETKIT_ROLE: recorder

  redis:
    image: redis:7-alpine
    command: redis-server --requirepass change-me --appendonly yes --maxmemory-policy noeviction
    volumes: [redis:/data]

  # Stands in for S3, R2 or whatever you use. Its files are in the folder "recordings" beside this one.
  s3:
    image: versity/versitygw
    command: posix --sidecar /details /data
    environment:
      ROOT_ACCESS_KEY: mykey
      ROOT_SECRET_KEY: change-me-too
    volumes: ["./recordings:/data/recordings", "details:/details"]

volumes:
  redis:
  details:
```

Record a call, end it, and watch the folder `recordings`: first the raw recording is in `raw/`, and shortly after, the
video takes its place. `docker compose logs -f recorder` shows which of the two recorders does the work.

## The three roles

All use the same image. `MEETKIT_ROLE` makes the difference:

| `MEETKIT_ROLE` | Calls | Makes videos | Needs |
|---|---|---|---|
| `all`, the default | yes | yes. With Redis it also helps others. | nothing |
| `rtc` | yes | no, only [live streams](webinars.md#big-audiences) | Redis, S3 |
| `recorder` | no | yes | Redis |

- **S3 is required,** because the servers don't share a disk. An `rtc` server refuses to store a recording locally,
  except with `mode: "raw"`.
- **A recorder needs no S3 settings:** where the files are comes with the job. It opens no media ports, and its `PORT`
  only answers `/healthz`, `/metrics` and [`/v1/status`](api.md#status).
- **Give all of them the same `MEETKIT_KEYS`.** Recorders sign webhooks with the first one.

## How many recorders?

Each makes one video at a time, about six times faster than real time at 1080p. So **one recorder with two cores keeps
up with about six hours of recording per hour.** But many meetings end on the hour, so the real question is how long
people may wait. When ten one-hour meetings end together, the last video is ready after an hour and forty minutes with
one recorder, and after twenty minutes with five.

You can add and remove recorders at any time. `queued` in [`getStatus()`](server-sdk.md#what-is-the-server-doing), or the
metric `meetkit_jobs_waiting`, tells you when. On a server with many cores, `MEETKIT_COMPOSE_LIMIT` makes several videos at
once.

## When something breaks

| | |
|---|---|
| **A recorder is stopped** | It gives its job back at once, and another one starts it over. |
| **A recorder crashes** | Another one starts its job over after a minute. After three attempts the recording is `failed`. |
| **No recorder is running** | Jobs wait in Redis until there is one. |
| **Redis can't be reached** | Calls and recordings go on. Jobs are added as soon as it is back. |
| **The `rtc` server crashes** | See [After a crash](recording.md#after-a-crash). |

The raw recording is only deleted once the video is stored, so the video can always be made again.

## Redis

Needs version 6.2 or newer.

- **Keep it private and give it a password.** A job contains the keys to your storage until it is done.
- **Turn on `appendonly`,** or a restart of Redis loses the jobs that wait.
- **Leave `maxmemory-policy` at `noeviction`,** or full memory does.
