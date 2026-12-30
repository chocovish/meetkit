# Recording

```ts
const recordingId = await meetkit.startRecording("standup", { layout: { type: "speaker" } });
```

That's all it takes. When the meeting ends, or you call `stopRecording`, you get an MP4.

**On this page:** [How it works](#how-it-works) · [A complete example](#a-complete-example) · [Layouts](#layouts) ·
[Options](#options) · [After the recording](#after-the-recording) · [Modes](#modes) ·
[Where files go](#where-files-go) · [After a crash](#after-a-crash) · [Good to know](#good-to-know)

## How it works

Many systems film a meeting with a hidden browser, which costs a lot of computing power for as long as people talk.
MeetKit works like a photographer who develops the pictures later:

```
 During the call                      After it
 ───────────────                      ────────
 store what everyone sends   ──►   wait in   ──►   draw the layout,   ──►   delete the
 as it is ("raw")                  a queue         encode an MP4            raw recording
 costs next to nothing                             costs 2 cores for
                                                   1/6 of its length
 recording_started          recording_queued    recording_composing         recording_ended
```

- **Calls stay smooth.** Recording takes almost no CPU while people talk.
- **The video comes a little later:** about ten minutes for an hour in 1080p, plus the time for those before it in the
  queue.
- **You can change your mind.** Keep the raw recording and make other videos from it, with other layouts.

## A complete example

A meeting that is recorded to your own S3 bucket, with a progress bar for whoever waits for the video.

**1. Start it.** With `storage` and `webhookUrl` in the request, the MeetKit server needs no settings for them, and each
of your customers can have their own bucket.

```ts
// app/api/meetings/[id]/record/route.ts
import { meetkit } from "@/lib/meetkit";
import { db } from "@/lib/app"; // yours

export async function POST(_request: Request, { params }: { params: Promise<{ id: string }> }) {
  const { id: room } = await params; // check here whether this person may record
  const recordingId = await meetkit.startRecording(room, {
    layout: { type: "speaker" },
    path: "meetings/{room}/{id}.mp4",
    storage: {
      type: "s3",
      endpoint: process.env.S3_ENDPOINT!, // https://s3.eu-central-1.amazonaws.com
      bucket: process.env.S3_BUCKET!,
      region: process.env.S3_REGION!,
      accessKey: process.env.S3_ACCESS_KEY!,
      secretKey: process.env.S3_SECRET_KEY!,
    },
    webhookUrl: "https://example.com/api/meetkit",
  });
  await db.recordings.create({ id: recordingId, room, status: "active" });
  return Response.json({ recordingId });
}
```

**2. Listen.** Every step arrives as a webhook.

```ts
// app/api/meetkit/route.ts
import { meetkit } from "@/lib/meetkit";
import { db } from "@/lib/app"; // yours

export async function POST(request: Request) {
  const event = await meetkit.receiveWebhook(await request.text(), request.headers.get("authorization"));
  const recording = event.recording;
  if (recording) {
    await db.recordings.update(recording.id, {
      status: recording.status, // active, queued, composing, complete or failed
      progress: recording.progress ?? null, // 0 to 99 while composing
      path: recording.files[0]?.path ?? null,
      seconds: Math.round(recording.durationMs / 1000),
      error: recording.error ?? null,
    });
  }
  return new Response();
}
```

**3. Show it.** From your own database, since the meeting may be long over:

```tsx
export function RecordingStatus({ recording }: { recording: SavedRecording }) {
  switch (recording.status) {
    case "active": return <p>● Recording</p>;
    case "queued": return <p>Your video is next in line.</p>;
    case "composing": return <progress max={100} value={recording.progress ?? 0} />;
    case "complete": return <a href={`/recordings/${recording.id}`}>Watch the video</a>;
    default: return <p>Something went wrong. We're looking into it.</p>;
  }
}
```

People with the `roomRecord` grant can also start a recording [from the browser](react-sdk.md#a-record-button). Only
your backend can choose `path`, `rawPath`, `storage` and `webhookUrl`, though.

- **It records what is there.** Started in a room that you created but nobody has joined, it records an empty room, until
  that closes. Start it once people are in, or use `autoRecord` below.
- **Webhooks can overtake each other.** `recording_started` may arrive before `startRecording` returns, and a repeated
  `recording_composing` after `recording_ended`. If that matters to you, ignore events with an older `createdAt`.

**To record every meeting,** put it into the room's settings instead:

```ts
await meetkit.createRoom("standup", {
  autoRecord: { options: { layout: { type: "speaker" } }, minParticipants: 2 },
});
```

## Layouts

| `layout` | Picture |
|---|---|
| `{type: "grid"}` | Everyone in equal tiles, up to 25. |
| `{type: "speaker"}` | Whoever talks is large, up to six others in a strip. |
| `{type: "single-speaker"}` | Only whoever talks. |
| `{type: "pinned", identity}` | One person throughout. |
| `{type: "presentation", presenter}` | Seminar: the shared screen with the presenter in a corner (`bottom-right`, `bottom-left`, `top-right`, `top-left`), beside it (`side`) or `hidden`. Like `speaker` while nobody shares. |
| `{type: "side-by-side", left, right}` | Two people. Without identities, the first two. |
| `{type: "custom", tiles}` | Yours. Each tile has `x`, `y`, `width`, `height` from 0 to 1, `fit` and `content`: `participant`, `active-speaker`, `screen-share` or `index`. |

Change it at any time with the action `setRecordingLayout`. The picture only moves to someone who has talked
for a second, and stays at least 2.5 seconds, so a cough doesn't switch it. A moderator's `spotlight` wins
over who is talking.

```ts
// Slides with the presenter beside them, once someone starts to share.
await meetkit.moderate("standup", {
  type: "setRecordingLayout",
  recordingId,
  layout: { type: "presentation", presenter: "side" },
});

// An interview: both guests, and the slides below.
await meetkit.startRecording("interview", {
  layout: {
    type: "custom",
    tiles: [
      { x: 0, y: 0, width: 0.5, height: 0.5, content: { type: "participant", identity: "user_ann" } },
      { x: 0.5, y: 0, width: 0.5, height: 0.5, content: { type: "participant", identity: "user_bob" } },
      { x: 0, y: 0.5, width: 1, height: 0.5, content: { type: "screen-share" }, fit: "contain" },
    ],
  },
});
```

## Options

| Option | Default | |
|---|---|---|
| `width`, `height`, `fps` | 1920, 1080, 30 | Up to 3840 and 60. |
| `videoBitrate` | by size | About 4.4 Mbit/s for 1080p30, 2 for 720p30. |
| `audioBitrate` | 128000 | |
| `audioOnly` | off | Makes an M4A. |
| `showNames`, `showCameraOff` | on | Name labels, and tiles with initials for cameras that are off. |
| `stageOnly` | on | Leaves webinar attendees out. |
| `exclude` | | Identities that are never seen or heard. |
| `background`, `logo` | `#111418` | The logo is a PNG or JPEG: base64, or a file in `MEETKIT_ASSET_DIR`. |
| `maxDuration` | none | Seconds. |
| `soloAudio` with `identity` | off | Only that person's sound. |
| `path` | `{room}/{time}-{id}.mp4` | Knows `{room}`, `{time}` and `{id}`. |
| `keepRaw` | off | Keeps what the video was made from, to [make others](#raw). |
| `rawPath` | `raw/{room}/{time}-{id}.mkraw` | Where that is stored in the meantime. |
| `storage` | the server's | Another S3 bucket for this recording. |
| `webhookUrl` | the room's | Where to send [this recording's events](api.md#webhooks). |
| `hls`, `file` | off, on | `hls: true, file: false` makes a [live stream](webinars.md#big-audiences) instead. For a file too, start a second recording. |

To pause, use the action [`pauseRecording`](api.md#actions).

*A podcast:* `{ audioOnly: true }`. *Portrait for phones:* `{ width: 1080, height: 1920, layout: { type: "single-speaker" } }`.
*Small files:* `{ width: 1280, height: 720, videoBitrate: 1_000_000 }`.

## After the recording

A recording that has ended waits in a queue until its video is made:

| Status | Webhook | |
|---|---|---|
| `starting`, `active`, `paused`, `ending` | `recording_started` | It runs. |
| `queued` | `recording_queued` | It has ended and is stored safely. |
| `composing` | `recording_composing` | The video is being made. `progress` says how far it is, in percent. |
| `complete`, `failed` | `recording_ended` | The video is in `files`, or `error` says why not. |

`recording_composing` comes when the work starts, with `progress` 0, and then about every ten percent. For a short video
the steps are larger. The end is always `recording_ended`, never 100 percent. If a recorder dies and another one starts
over, `progress` starts at 0 again. You can also [ask](api.md#status) at any time.

A 1080p video takes about a sixth of its length to make, so ten minutes for an hour. The server makes one at a time,
so that calls keep their CPU. `MEETKIT_COMPOSE_LIMIT` allows more. To keep this work away from the calls altogether,
use [separate recorders](separate-recorders.md).

Once the video is stored, the raw recording it was made from is deleted, unless you set `keepRaw`. If the video
can't be made, the raw recording always stays. `rawFile` in the webhook says where it is, and
`renderRecording` tries again.

Live streams for webinars are the exception: they are composed while the webinar runs, and aren't part of the queue.

## Modes

| `mode` | Use it for |
|---|---|
| `composed` | A video with any of the layouts. |
| `source` | One person exactly as their browser sent it. |
| `raw` | Deciding later. |

Up to version 0.1, `composed` was called `live`. The server still understands that.

### Source

`{ mode: "source", identity }` copies that person's H.264 into the MP4, so nothing is lost and it costs
almost nothing. `source: "screenShare"` takes their screen instead. While there is nothing to copy, because
the camera is off or the browser sends VP8, MeetKit draws and encodes like `composed`. The picture can change
size when their connection does. All common players can handle that, some video editors can't.

### Raw

`{ mode: "raw" }` stores everything as it was sent, in a `.mkraw` file, and makes no video. Make any number of
videos from it whenever you like:

```ts
await meetkit.renderRecording("standup/1700000000000-RE_x.mkraw", { layout: { type: "grid" }, path: "a.mp4" });
```

Or away from the server: `meetkit-server render in.mkraw out.mp4 '{"layout":{"type":"grid"}}'`.
The same works with what `keepRaw` kept.

## Where files go

| You set | Files go to |
|---|---|
| nothing | the recording folder on the server: `/recordings` in the container. Use a volume. |
| [`MEETKIT_S3_…`](configuration.md#recording) on the server | that bucket |
| `storage` in the request | the bucket in the request |

S3 uploads happen while people talk, without a full copy on disk. AWS, R2, MinIO and bunny Storage's S3 preview work:
they need to support multipart uploads. The keys need permission to read, write, list and delete.

Finished files are ordinary MP4s with the index in front, so they start playing at once. For that, files
over 8 MB keep up to 4 MB of space. After roughly four hours the index no longer fits there and goes to the
end, which some players take longer to open over the web.

## After a crash

Raw recordings are stored as they come in, so a crash costs the end and not the whole. What happens next depends on
where the S3 keys are:

| Files are in | At most lost | Then |
|---|---|---|
| a folder | the last few seconds | The server finishes the recording at its next start. |
| the server's own S3 bucket | the last minute | The same, about five minutes after the crash. Another server with the same settings can do it too. |
| a bucket from the request | the last minute | **You ask for it.** MeetKit never saves the keys you send, so it can't get back in by itself. |

The meeting itself goes on: people reconnect by themselves. A new recording has to be started, and becomes a second
video.

### Asking for it

If the server or a recorder crashed and no `recording_ended` comes, make the video from what was stored until then:

```ts
await meetkit.renderRecording(recordingId, {
  layout: { type: "speaker" },
  path: "meetings/{room}/{id}.mp4",
  storage, // the same as when it was started
  webhookUrl: "https://example.com/api/meetkit",
});
```

- `recordingId` is what `startRecording` returned. If `recording_queued` had already come, send the path from its
  `rawFile` instead. The recording was complete then, and its video gets a new id, which the answer contains.
- Leave out `storage` if it was the server's own.
- The options aren't remembered, so send the layout and size again.

MeetKit completes the interrupted upload, makes the video in the usual queue and sends the usual webhooks. A recording
that was cut off keeps its id. The raw file stays, so delete it yourself when you no longer need it. Before 8 MB or a
minute have been recorded, nothing is in S3 yet and there is nothing to save.

| Error | Why |
|---|---|
| 404 | Nothing was stored, or it isn't in this storage. |
| 409 | The recording is running, or its video is being made already. Within three minutes of a crash MeetKit can't tell, and the message says how long to wait. |
| 422 | The options are wrong. Nothing was changed. |
| 502 | The storage can't be reached or refused the keys. |

**Stopping the server normally** is no crash. It finishes recordings and makes the videos it has time for. The others are
made after the next start, except those with their own `storage`: they end as `failed`, and `rawFile` says where the raw
recording is. With [Redis](separate-recorders.md), waiting videos are safe in every case.

## Good to know

### Names in other scripts

The container has fonts for Latin, Greek, Cyrillic, Arabic, Hebrew and the scripts of South and South-East
Asia. Chinese, Japanese and Korean would add about 100 MB. If you need them:

```dockerfile
FROM meetkit
RUN apt-get update && apt-get install -y --no-install-recommends fonts-noto-cjk && rm -rf /var/lib/apt/lists/*
```

Characters that no font has, such as emoji, are left out of names.

### Encoders and licences

- **H.264 and AAC are covered by patents.** Depending on where you are and what you do, you may need a licence
  from Via LA or others. MeetKit gives you none. Cisco's well-known arrangement for OpenH264 only covers
  binaries that come from Cisco, and has conditions. That is what MeetKit downloads when the system has none.
  The container uses Debian's instead.
- **AAC** comes from Fraunhofer's FDK library. Its own licence is free but asks for some things if you pass
  on binaries, such as including its text.
- **x264 instead of OpenH264:** build with `--build-arg FEATURES=x264`. In a test with a busy picture it was
  1 to 1.7 dB (SSIM) better at the same size, for about 0.1 core more. Its GPL and the FDK licence contradict
  each other, so run that image yourself but don't give it to others.

### Known limits

- Browsers don't say which colour standard their VP8 uses. Video drawn on a canvas, such as a virtual
  background, can look slightly different when sent as VP8, in the call as well as in the recording. H.264,
  which MeetKit prefers, has no such problem.
