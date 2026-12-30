# Server SDK

`@meetkit/server` is the part that runs on your backend. It does three jobs:

1. **It lets people in** by signing tokens.
2. **It runs the show:** creates rooms, mutes people, starts recordings.
3. **It listens:** webhooks tell you what happened.

```sh
npm install @meetkit/server
```

It has no dependencies and runs on Node 20+, Bun, Deno and edge runtimes such as Cloudflare Workers.

```ts
// lib/meetkit.ts
import { MeetKitServer } from "@meetkit/server";

export const meetkit = new MeetKitServer(process.env.MEETKIT_URL!, {
  apiKey: process.env.MEETKIT_API_KEY!,
  apiSecret: process.env.MEETKIT_API_SECRET!,
});
```

The examples below use this `meetkit`. Creating it connects to nothing, so one for the whole app is fine.

> **Never import this package in browser code.** Whoever has the secret can make themselves host of any room.

**On this page:** [Let people join](#let-people-join) · [Rooms](#rooms) · [People](#people-in-a-room) ·
[Messages](#send-messages-from-your-backend) · [Recording](#recording) · [Webhooks](#webhooks) ·
[Status](#what-is-the-server-doing) · [Errors](#errors) · [All methods](#all-methods)

## Let people join

A token is a signed note that says: *this is Ann, she may enter room `standup`, and she is a host.*

```ts
const token = await meetkit.createToken({
  identity: user.id,
  name: user.name,
  room: "standup",
});
```

Send it to the browser, which passes it to `room.connect` or `<MeetKitRoom>`. Signing needs no network, so it's instant.

| Option | |
|---|---|
| `identity` | **Your** id for this person. Must be the same each time they join. If it joins twice, the second replaces the first. |
| `room` | The room's name, up to 128 bytes. The room appears when the first person joins. |
| `name` | Shown to others. |
| `metadata`, `attributes` | Anything about the person that others' browsers should know, such as an avatar. Visible to everyone. |
| `ttl` | Seconds in which the token can be used to join. 6 hours by default. It doesn't end a running call. |
| `grants` | What they may do. See below. |

### Roles

For most apps one word is enough:

```ts
await meetkit.createToken({
  identity: user.id,
  name: user.name,
  room: meeting.id,
  grants: {
    role: user.id === meeting.hostId ? "host" : "speaker",
    roomRecord: user.id === meeting.hostId,
  },
});
```

| Role | Camera and microphone | Mute, admit, remove others | End the room |
|---|---|---|---|
| `attendee` | no | no | no |
| `speaker` | yes | no | no |
| `cohost` | yes | yes, but not the host | no |
| `host` | yes | yes | yes |

Without a role, people are `speaker` in meetings and `attendee` in webinars. **Recording is separate:** even a host
needs `roomRecord` to start one from the browser.

### Recipes

```ts
import type { TokenOptions } from "@meetkit/server";

const recipes: Record<string, TokenOptions["grants"]> = {
  // Listens and chats, but has no camera or microphone.
  listener: { role: "attendee" },
  // Microphone only.
  audioOnly: { canPublishSources: ["microphone"] },
  // Watches without anyone noticing, for support or quality checks.
  invisible: { role: "attendee", hidden: true },
  // Walks past the waiting room, but is no moderator.
  expected: { skipWaitingRoom: true },
  // May change their own name and status with `localParticipant.update`.
  editable: { canUpdateMetadata: true },
};
const token = await meetkit.createToken({ identity: user.id, room: "standup", grants: recipes.listener });
```

They can be combined.

All grants are listed in the [HTTP reference](api.md#tokens).

### A complete route

```ts
// app/api/meetings/[id]/token/route.ts
import { meetkit } from "@/lib/meetkit";
import { db, getUser } from "@/lib/app"; // yours

export async function POST(request: Request, { params }: { params: Promise<{ id: string }> }) {
  const user = await getUser(request);
  if (!user) return Response.json({ error: "Please sign in." }, { status: 401 });

  const meeting = await db.meetings.find((await params).id);
  if (!meeting?.memberIds.includes(user.id)) {
    return Response.json({ error: "You aren't invited to this meeting." }, { status: 403 });
  }
  const isHost = meeting.hostId === user.id;
  const token = await meetkit.createToken({
    identity: user.id,
    name: user.name,
    room: meeting.id,
    grants: { role: isHost ? "host" : "speaker", roomRecord: isHost },
  });
  return Response.json({ token });
}
```

Who may join is decided here and nowhere else, so this is the route to get right.

## Rooms

A room without settings needs no preparation: it appears with the first person and goes with the last. Create it
yourself to give it settings:

```ts
await meetkit.createRoom("standup", {
  maxParticipants: 20,
  waitingRoom: true,
  webhookUrl: "https://example.com/api/meetkit",
});
```

Do it before anyone gets a token, or the first person may be faster than you. If the room exists already, you get an
error with status 409. Two requests can come at once, so treat that as fine:

```ts
import { MeetKitApiError, type RoomConfig } from "@meetkit/server";

async function ensureRoom(name: string, config: RoomConfig) {
  try {
    await meetkit.createRoom(name, config);
  } catch (e) {
    if (!(e instanceof MeetKitApiError && e.status === 409)) throw e;
  }
}
```

The settings you'll use most:

| Setting | What it does |
|---|---|
| `waitingRoom: true` | People wait until a host or co-host lets them in. |
| `maxParticipants: 20` | The 21st is told that the room is full. Hosts and co-hosts always get in. |
| `autoRecord: { options: {…} }` | Records every time, without anyone pressing a button. |
| `webhookUrl` | Where to send this room's [events](#webhooks). |
| `kind: "webinar"` | Only the stage is seen. See [webinars](webinars.md). |
| `emptyTimeout`, `departureTimeout` | How long to keep an empty room: 300 seconds before the first person, 20 after the last. |

[All settings](api.md#room-settings)

```ts
const rooms = await meetkit.listRooms();
const room = await meetkit.getRoom("standup"); // undefined if there is none
console.log(room?.participantCount, room?.recording);

await meetkit.endRoom("standup"); // everyone is disconnected, recordings are finished
```

> **MeetKit forgets.** A room's settings and chat are gone when it ends, which is 20 seconds after the last person left, or
> when the server restarts. Someone who joins after that gets a room without settings. So call `ensureRoom` whenever you
> hand out a token, not only when the meeting is planned. Keep what matters in your own database.

**With a waiting room, close the back door:** someone with a token from an earlier meeting could open the room again
without its waiting room, before you've created it. Set [`MEETKIT_AUTO_CREATE=off`](configuration.md#rooms-and-your-backend)
on the server, so that only your backend can create rooms. After a restart of the server, people then have to join again
instead of coming back by themselves. If you can't have that, make tokens short-lived instead: `ttl: 60` is enough to join.

## People in a room

```ts
const people = await meetkit.listParticipants("standup");
const ann = await meetkit.getParticipant("standup", "user_ann"); // undefined if she isn't there

const muted = !ann?.tracks.some((t) => t.source === "microphone" && !t.muted);
```

`moderate` does anything a host can do in the browser:

```ts
await meetkit.moderate("standup", { type: "mute", identity: "user_bob", source: "microphone" });
await meetkit.moderate("standup", { type: "setRole", identity: "user_bob", role: "cohost" });
await meetkit.moderate("standup", { type: "remove", identity: "user_eve", reason: "Your session has ended.", ban: true });
await meetkit.moderate("standup", { type: "setLocked", locked: true });
```

TypeScript suggests every action and its fields. They are also [listed with explanations](api.md#actions).

*Example: end a paid consultation after 30 minutes, with a warning.*

```ts
async function finishConsultation(room: string) {
  await meetkit.sendData(room, "5", { topic: "minutes-left" });
  setTimeout(() => meetkit.endRoom(room), 5 * 60_000);
}
```

## Send messages from your backend

```ts
const order = { id: 42, status: "paid" };
await meetkit.sendData("standup", JSON.stringify(order), { topic: "order" });
await meetkit.sendData("standup", "Your turn", { topic: "queue", to: ["user_ann"] });
```

Browsers receive the [`data` event](client-sdk.md#your-own-messages), with `from` unset because it came from you.
Messages reach those who are in the room at that moment and aren't stored.

## Recording

```ts
const recordingId = await meetkit.startRecording("standup", {
  layout: { type: "speaker" },
  path: "meetings/{room}/{id}.mp4",
});
// …
await meetkit.stopRecording("standup", recordingId);
```

It also stops by itself when the room ends. **The video isn't ready yet at that point.** It is made afterwards, and the
webhook `recording_ended` brings the file. A complete example with S3, a progress bar and the webhook is in
[Recording](recording.md#a-complete-example).

```ts
const recording = await meetkit.getRecording(recordingId);
console.log(recording?.status, recording?.progress); // "composing" 40

const all = await meetkit.listRecordings("standup");

// Make another video from a raw recording, or rescue one after a crash.
await meetkit.renderRecording(recordingId, { layout: { type: "grid" }, path: "rescued.mp4" });
```

## Webhooks

MeetKit sends a `POST` to your backend whenever something happens. Say where with `webhookUrl` when you create a
room, or with `MEETKIT_WEBHOOK_URLS` on the server for all rooms.

```ts
// app/api/meetkit/route.ts
import { meetkit } from "@/lib/meetkit";
import { db } from "@/lib/app"; // yours

export async function POST(request: Request) {
  // The body exactly as it arrived. Parsing it first would break the signature.
  const body = await request.text();
  let event;
  try {
    event = await meetkit.receiveWebhook(body, request.headers.get("authorization"));
  } catch {
    return new Response("Bad signature", { status: 401 });
  }

  switch (event.event) {
    case "participant_joined":
      await db.attendance.start(event.room.name, event.participant!.identity, new Date(event.createdAt));
      break;
    case "participant_left":
      await db.attendance.stop(event.room.name, event.participant!.identity, new Date(event.createdAt));
      break;
    case "recording_composing":
      await db.recordings.update(event.recording!.id, { progress: event.recording!.progress });
      break;
    case "recording_ended": {
      const { id, status, files, error } = event.recording!;
      await db.recordings.update(id, { status, path: files[0]?.path, error });
      break;
    }
  }
  return new Response();
}
```

With Express, make sure that nothing parses the body before you do:

```ts
import express from "express";

const app = express();
app.post("/api/meetkit", express.text({ type: "*/*" }), async (req, res) => {
  const event = await meetkit.receiveWebhook(req.body, req.headers.authorization);
  console.log(event.event, event.room.name);
  res.sendStatus(200);
});
```

| Event | When | Also has |
|---|---|---|
| `room_started`, `room_finished` | A room appears or is gone. | |
| `participant_joined`, `participant_left` | | `participant` |
| `track_published`, `track_unpublished` | A camera, microphone or screen was turned on for the first time, or is gone. Muting doesn't count. | `participant`, `track` |
| `recording_started` | | `recording` |
| `recording_queued` | It has ended and is stored safely. | `recording` |
| `recording_composing` | The video is being made: at the start, then about every 10 %. | `recording.progress` |
| `recording_ended` | The video is ready, or failed. | `recording.files` or `recording.error` |
| `webinar_live`, `webinar_ended` | | |

Good to know:

- **Answer quickly** with any 2xx status. Otherwise MeetKit tries again: for about 15 seconds, and `recording_ended`
  for about 9 minutes.
- **The same event can come twice.** Its `id` is then the same, so remember the ids you've handled, or write code that
  doesn't mind.
- **On your own computer,** a MeetKit server in Docker reaches your app at `http://host.docker.internal:3000`, not at
  `localhost`.

## What is the server doing?

```ts
const { calls, recording, queued, composing } = await meetkit.getStatus();

console.log(`${calls.length} calls, ${recording.length} being recorded, ${queued.length} waiting`);
for (const video of composing) console.log(video.id, `${video.progress} %`);
```

Enough for a small admin page. For graphs and alarms there is [`/metrics`](configuration.md#watching-over-it).
[All fields](api.md#status)

## Errors

Every method throws a `MeetKitApiError` if the server refuses, with a readable `message` and the HTTP `status`:

```ts
import { MeetKitApiError } from "@meetkit/server";

try {
  await meetkit.startRecording("standup", { width: 5000 });
} catch (e) {
  if (e instanceof MeetKitApiError) console.log(e.status, e.message);
  // 422 width and height must be between 160 and 3840
}
```

| `status` | Usually means |
|---|---|
| 400 | A setting that doesn't exist, often a typo. |
| 401 | The key or secret is wrong, or this computer's clock is. |
| 404 | No such room. `getRoom`, `getParticipant` and `getRecording` return `undefined` instead, and `endRoom` ignores it. |
| 409 | The room exists already, or the recording is still being worked on. |
| 422 | It makes no sense right now, for example muting someone who isn't there. |

If the server can't be reached at all, you get the error of `fetch` instead. Requests give up after 15 seconds.

## All methods

| Method | Returns |
|---|---|
| `createToken(options)` | `string` |
| `createRoom(name, config?)` | `RoomInfo` |
| `listRooms()` | `RoomInfo[]` |
| `getRoom(room)` | `RoomInfo` or `undefined` |
| `endRoom(room)` | |
| `listParticipants(room)` | `ParticipantInfo[]` |
| `getParticipant(room, identity)` | `ParticipantInfo` or `undefined` |
| `moderate(room, action)` | id of what was created, if anything |
| `sendData(room, payload, { topic, to })` | |
| `startRecording(room, options?)` | the recording's id |
| `stopRecording(room, recordingId)` | |
| `getRecording(id)` | `RecordingInfo` or `undefined` |
| `listRecordings(room)` | `RecordingInfo[]` |
| `renderRecording(source, options?, room?)` | `RecordingInfo` |
| `getStatus()` | `ServerStatus` |
| `receiveWebhook(body, authorization)` | `WebhookEvent`. Throws if it isn't genuine. |

All are asynchronous. `createToken` and `receiveWebhook` also exist as plain functions that take the credentials first,
for places where you have no server address:

```ts
import { createToken, receiveWebhook } from "@meetkit/server";

const credentials = { apiKey: "devkey", apiSecret: "secret" };
const token = await createToken(credentials, { identity: "user_ann", room: "standup" });
```

Not using JavaScript? Everything here is also plain [HTTP](api.md).
