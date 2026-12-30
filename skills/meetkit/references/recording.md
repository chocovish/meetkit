# Recording and webhooks

During the call MeetKit only stores what people send. **The MP4 is made after the recording has ended,** from a queue, at
about six times real time for 1080p. So never expect a file when `stopRecording` returns.

| Status | Webhook | Meaning |
|---|---|---|
| `starting`, `active`, `paused`, `ending` | `recording_started` | It runs. |
| `queued` | `recording_queued` | It has ended. The raw recording is stored. |
| `composing` | `recording_composing` | The video is being made. `recording.progress` is 0 to 99, sent about every 10 %. |
| `complete`, `failed` | `recording_ended` | `recording.files[0].path`, or `recording.error`. |

## Start it from the backend

```ts
// lib/record.ts
import { MeetKitServer } from "@meetkit/server";

const meetkit = new MeetKitServer(process.env.MEETKIT_URL!, {
  apiKey: process.env.MEETKIT_API_KEY!,
  apiSecret: process.env.MEETKIT_API_SECRET!,
});

export function record(room: string): Promise<string> {
  return meetkit.startRecording(room, {
    layout: { type: "speaker" }, // or grid, single-speaker, presentation, side-by-side, pinned, custom
    path: "meetings/{room}/{id}.mp4", // keep {id} or {time}, or a second recording overwrites the first
    // Leave out storage and webhookUrl if the MeetKit server has its own settings for them.
    storage: {
      type: "s3",
      endpoint: process.env.S3_ENDPOINT!,
      bucket: process.env.S3_BUCKET!,
      region: process.env.S3_REGION!,
      accessKey: process.env.S3_ACCESS_KEY!,
      secretKey: process.env.S3_SECRET_KEY!,
    },
    webhookUrl: `${process.env.PUBLIC_URL}/api/meetkit`,
  });
}
```

Start it once people are in. In a room that `createRoom` made and nobody has joined, it records an empty room. In one that
doesn't exist, it fails with 404. It stops with the room, or with `meetkit.stopRecording(room, id)`.

Save the state by the recording's id, but don't overwrite newer states: the webhook `recording_started` can arrive before
`startRecording` returns.

- **Every meeting:** `createRoom(name, { autoRecord: { options } })` before anyone joins.
- **A button in the browser** (as in [react.md](react.md#meeting-page)) needs the grant `roomRecord`, also for hosts. Say where
  its webhooks go when you create the room: `createRoom(name, { webhookUrl })`. This is the simplest way if the files may
  go where the MeetKit server puts them.
- **A button that calls the app's backend** is needed if you want to choose `path` or `storage`, which browsers can't.
  Everyone in the room sees the running recording in `room.recordings`, so the button finds its id there to stop it. The
  token needs no `roomRecord` then. Check on the backend who may record.
- **Tell people.** `room.info.recording` is true for everyone while it runs. Show it.

## Receive webhooks

```ts
// app/api/meetkit/route.ts
import { receiveWebhook, type WebhookEvent } from "@meetkit/server";
import { saveRecording } from "@/lib/app";

const credentials = { apiKey: process.env.MEETKIT_API_KEY!, apiSecret: process.env.MEETKIT_API_SECRET! };

export async function POST(request: Request) {
  let event: WebhookEvent;
  try {
    // The unparsed body, or the signature doesn't match.
    event = await receiveWebhook(credentials, await request.text(), request.headers.get("authorization"));
  } catch {
    return new Response("Bad signature", { status: 401 });
  }
  const r = event.recording;
  if (r) {
    await saveRecording(r.id, {
      room: r.room,
      status: r.status,
      progress: r.progress ?? null,
      path: r.files[0]?.path ?? null,
      error: r.error ?? null,
    });
  }
  return new Response();
}
```

- **Express:** the route must come before `app.use(express.json())` and before the login middleware:

  ```ts
  import { receiveWebhook } from "@meetkit/server";
  import express from "express";

  const app = express();
  const credentials = { apiKey: process.env.MEETKIT_API_KEY!, apiSecret: process.env.MEETKIT_API_SECRET! };
  app.post("/api/meetkit", express.text({ type: "*/*" }), async (req, res) => {
    const event = await receiveWebhook(credentials, req.body, req.headers.authorization).catch(() => undefined);
    if (!event) return res.sendStatus(401);
    console.log(event.event, event.recording?.status); // save it, as above
    res.sendStatus(200);
  });
  app.use(express.json());
  ```
- If the app has a login middleware, let this route through. Its signature protects it.
- The same event can come twice, with the same `event.id`, and rarely an older one after a newer one. Writing the same values
  twice does no harm. To be exact, store `event.createdAt` and skip older ones.
- Other events: `room_started`, `room_finished`, `participant_joined`, `participant_left`, `track_published`,
  `track_unpublished`, `webinar_live`, `webinar_ended`.
- **In development** MeetKit usually runs in Docker, where `localhost` is the container. Use
  `http://host.docker.internal:3000/api/meetkit`. On Linux add `--add-host=host.docker.internal:host-gateway` to
  `docker run`. A MeetKit that runs directly on the computer can use `localhost`.

## Show the video

**Without S3,** files are in the MeetKit server's recording folder (`/recordings` in the container), and `path` is relative to
it. MeetKit doesn't serve them: the app has to read them from a shared volume. For production, suggest S3.

**With S3,** `path` is the key in the bucket. Make a signed address for it with the app's S3 library when someone who may see it asks.
Don't make the bucket public.

## When it goes wrong

- **`failed`:** the raw recording is still there. `recording.rawFile.path` says where, and
  `meetkit.renderRecording(path, options)` tries again.
- **The server crashed:** people reconnect by themselves, but a new recording must be started. If the S3 keys are in the
  server's settings, it finishes the old one by itself. If they came with the request, it can't, because they are never
  saved. Three minutes after the crash, call:

  ```ts
  await meetkit.renderRecording(recordingId, { layout: { type: "speaker" }, path: "meetings/{room}/{id}.mp4", storage, webhookUrl });
  ```

  At most the last minute is missing.
- **What is it doing?** `await meetkit.getStatus()` lists `calls`, `recording`, `queued` and `composing`.

All options, layouts and errors: <https://github.com/chocovish/meetkit/blob/main/docs/recording.md>
