# Backend API

Your backend does three things: it signs tokens that let people join, it calls MeetKit's HTTP API, and it
receives webhooks. In Node, [`@meetkit/server`](https://www.npmjs.com/package/@meetkit/server) covers all three:

```ts
import { MeetKitServer } from "@meetkit/server";

const meetkit = new MeetKitServer("https://meet.example.com", { apiKey, apiSecret });

// When a signed-in user opens a meeting:
const token = await meetkit.createToken({
  identity: user.id,
  name: user.name,
  room: meeting.id,
  grants: { role: "host", roomRecord: true },
});
```

It also runs on Deno, Bun and edge runtimes, since it only uses `fetch` and Web Crypto.

## Tokens

A token is a JSON Web Token signed with HS256. `iss` is the API key, `sub` the identity and `exp` the
expiry. `name`, `metadata` and `attributes` are shown to others. `grants` says what the person may do:

| Grant | Meaning |
|---|---|
| `room`, `roomJoin` | The room this token is for. `createToken` sets both. |
| `role` | `attendee`, `speaker`, `cohost` or `host`. Without it: `speaker` in meetings, `attendee` in webinars. |
| `roomRecord` | Start and stop recordings. Also for hosts, who can't without it. |
| `canPublish`, `canPublishSources`, `canSubscribe`, `canPublishData`, `canUpdateMetadata` | Change what the role allows. |
| `hidden` | Join without others noticing. |
| `skipWaitingRoom` | Come straight in. |
| `roomCreate`, `roomList`, `roomAdmin` | For your backend's own requests. |

| Role | Publishes | Moderates | Ends the room |
|---|---|---|---|
| `attendee` | no | no | no |
| `speaker` | yes | no | no |
| `cohost` | yes | yes | no |
| `host` | yes | yes | yes |

Joining twice with one identity replaces the first connection. An expired token no longer lets anyone
join, but doesn't end a meeting that is running.

## HTTP

Send `Authorization: Bearer <token>`, with the grants the request needs. Errors come with a matching
status and `{"error": "…"}`.

| Request | Does |
|---|---|
| `POST /v1/rooms` `{name, config}` | Creates a room with settings. 409 if it exists. |
| `GET /v1/rooms`, `GET /v1/rooms/{room}` | Lists rooms, or describes one. |
| `DELETE /v1/rooms/{room}` | Ends a room for everyone. |
| `GET /v1/rooms/{room}/participants[/{identity}]` | Who is in, and their tracks. |
| `POST /v1/rooms/{room}/actions` | Any [action](#actions). Answers `{created}` with the id of what it made. |
| `POST /v1/rooms/{room}/data` `{payload, topic, to}` | Sends data (base64) to everyone or to some identities. |
| `GET /v1/rooms/{room}/recordings`, `GET /v1/recordings/{id}` | State of recordings. |
| `POST /v1/recordings/{id}/stop` | Stops one. |
| `POST /v1/render` `{source, room, options}` | Makes a video from a [raw recording](recording.md#raw). |

## Room settings

All are optional. Without your backend creating it, a room appears with the defaults when someone joins.

| Setting | Default | |
|---|---|---|
| `kind` | `meeting` | Or [`webinar`](webinars.md). |
| `metadata` | | Text shown to everyone. |
| `webhookUrl` | the server's | Where to send this room's [events](#webhooks). |
| `maxParticipants` | 0, no limit | |
| `emptyTimeout`, `departureTimeout` | 300, 20 | Seconds to keep a room nobody joined, or everybody left. |
| `waitingRoom`, `locked` | off | |
| `chatEnabled`, `chatSlowMode` | on, 0 | Slow mode: seconds between one person's messages. |
| `audioSlots` | 3 | How many people are heard at once. The loudest win. |
| `codecs` | `["h264","vp8"]` | In order of preference. |
| `startBackstage` | on | Webinars only. |
| `autoRecord` | | `{options, minParticipants}`: record by itself. |
| `hls`, `hlsAfter` | | A stream for viewers. See [webinars.md](webinars.md#big-audiences). |

## Actions

The same list works from your backend and, for people allowed to, from the browser with
`room.moderate(…)`. Each is `{ "type": … }` plus its fields:

- People: `mute`, `muteAll`, `requestUnmute`, `remove` (with `ban`), `setRole`, `setPermissions`,
  `spotlight`, `lowerHand`
- The door: `setLocked`, `setWaitingRoom`, `admit`, `admitAll`, `deny`
- Chat, questions and polls: `setChat`, `deleteChat`, `answerQuestion`, `dismissQuestion`, `createPoll`,
  `closePoll`
- The room: `setMetadata`, `goLive`, `end`
- Recording: `startRecording`, `stopRecording`, `pauseRecording`, `setRecordingLayout`

The types in `@meetkit/server` and `@meetkit/client` describe every field.

## Webhooks

Say where to send events in your requests, so the server needs no settings for it:

- `webhookUrl` in the [room settings](#room-settings) gets everything that happens in the room.
- `webhookUrl` in the [recording options](recording.md#options) gets that recording's events instead of the
  room's address.

Rooms without one use `MEETKIT_WEBHOOK_URLS`, if it is set. That includes rooms that appear by themselves
because someone joined, so create the room before you hand out a token. Participants never see the address.

Each event is a `POST` with JSON, signed with your first API key:

```ts
export async function POST(request: Request) {
  // The body exactly as received: parsing it first would break the signature.
  const event = await meetkit.receiveWebhook(await request.text(), request.headers.get("authorization"));
  if (event.event === "recording_ended") {
    const { status, files } = event.recording!;
  }
  return new Response();
}
```

Events: `room_started`, `room_finished`, `participant_joined`, `participant_left`, `track_published`,
`track_unpublished`, `recording_started`, `recording_ended`, `webinar_live`, `webinar_ended`.

Answer with any 2xx status. Otherwise MeetKit tries again: for about 15 seconds, and `recording_ended` for
about 9 minutes. Retries keep their `id`, so you can ignore repeats. MeetKit has no database, so store what
you need when an event arrives.
