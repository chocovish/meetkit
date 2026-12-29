# Recording

The server records by itself. It never starts a browser: it takes the packets it already has, decodes only
the sizes the picture needs, draws them, and encodes once.

```ts
const id = await meetkit.startRecording("standup", {
  layout: { type: "speaker" },
  path: `videos/${org}/${video}/original.mp4`,
  // Both are optional. With them, the server needs no settings for storage and webhooks.
  storage: { type: "s3", endpoint, bucket, region, accessKey, secretKey },
  webhookUrl: "https://example.com/api/meetkit",
});
await meetkit.stopRecording("standup", id); // or let it end with the meeting
```

The webhook `recording_ended` says when the file is ready, seconds after the end. People with the
`roomRecord` grant can start one from the browser too, but only your backend can choose `path`, `storage` and
`webhookUrl`.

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
| `storage` | the server's | Another S3 bucket for this recording. |
| `webhookUrl` | the room's | Where to send [this recording's events](api.md#webhooks). |
| `hls`, `file` | off, on | Also, or only, a live stream. |

To pause, use the action `pauseRecording`. To record every meeting, use the room setting `autoRecord`.

## Modes

| `mode` | CPU, four cameras | Use it for |
|---|---|---|
| `live` | about 0.5 core for 1080p30 | A finished video right away. |
| `source` | about 0.02 core | One person exactly as their browser sent it. |
| `raw` | about 0.02 core | Deciding later. |

### Source

`{ mode: "source", identity }` copies that person's H.264 into the MP4, so nothing is lost and it costs
almost nothing. `source: "screenShare"` takes their screen instead. While there is nothing to copy, because
the camera is off or the browser sends VP8, MeetKit draws and encodes like `live`. The picture can change
size when their connection does. All common players can handle that, some video editors can't.

### Raw

`{ mode: "raw" }` stores everything as it was sent, in a `.mkraw` file. Make any number of videos from it:

```ts
await meetkit.renderRecording("standup/1700000000000-RE_x.mkraw", { layout: { type: "grid" }, path: "a.mp4" });
```

Or away from the server: `meetkit-server render in.mkraw out.mp4 '{"layout":{"type":"grid"}}'`. Rendering
is several times faster than real time.

## Storage and crashes

Files go to the recording folder, or straight to S3-compatible storage if `MEETKIT_S3_BUCKET` is set, without
a full copy on disk. AWS, R2, MinIO and bunny Storage's S3 preview have what it needs: multipart uploads.

If the server is killed, the next start finishes the file. At most the last few seconds are missing. With
S3 this also works from another machine, about five minutes later. A folder has to survive the restart, so
use a volume.

This doesn't cover recordings that were started with their own `storage`: MeetKit never saves those keys, so
after a crash it can't get back to the file.

Finished files are ordinary MP4s with the index in front, so they start playing at once. For that, files
over 8 MB keep up to 4 MB of space. After roughly four hours the index no longer fits there and goes to the
end, which some players take longer to open over the web.

## Names in other scripts

The container has fonts for Latin, Greek, Cyrillic, Arabic, Hebrew and the scripts of South and South-East
Asia. Chinese, Japanese and Korean would add about 100 MB. If you need them:

```dockerfile
FROM meetkit
RUN apt-get update && apt-get install -y --no-install-recommends fonts-noto-cjk && rm -rf /var/lib/apt/lists/*
```

Characters that no font has, such as emoji, are left out of names.

## Encoders and licences

- **H.264 and AAC are covered by patents.** Depending on where you are and what you do, you may need a licence
  from Via LA or others. MeetKit gives you none. Cisco's well-known arrangement for OpenH264 only covers
  binaries that come from Cisco, and has conditions. That is what MeetKit downloads when the system has none.
  The container uses Debian's instead.
- **AAC** comes from Fraunhofer's FDK library. Its own licence is free but asks for some things if you pass
  on binaries, such as including its text.
- **x264 instead of OpenH264:** build with `--build-arg FEATURES=x264`. In a test with a busy picture it was
  1 to 1.7 dB (SSIM) better at the same size, for about 0.1 core more. Its GPL and the FDK licence contradict
  each other, so run that image yourself but don't give it to others.

## Known limits

- Browsers don't say which colour standard their VP8 uses. Video drawn on a canvas, such as a virtual
  background, can look slightly different when sent as VP8, in the call as well as in the recording. H.264,
  which MeetKit prefers, has no such problem.
