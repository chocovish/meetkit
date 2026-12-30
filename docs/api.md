# HTTP API

What [`@meetkit/server`](server-sdk.md) does for JavaScript, any other language can do with a JWT library and an HTTP
client. This page also lists every setting, action and event.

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

In Python, for example:

```python
import jwt, time  # pip install pyjwt

token = jwt.encode({
    "iss": "devkey",
    "sub": "user_ann",
    "name": "Ann",
    "exp": int(time.time()) + 6 * 3600,
    "grants": {"room": "standup", "roomJoin": True, "role": "host", "roomRecord": True},
}, "secret", algorithm="HS256")
```

Joining twice with one identity replaces the first connection. An expired token no longer lets anyone
join, but doesn't end a meeting that is running.

## HTTP

Send `Authorization: Bearer <token>` with a token that has the grants the request needs. It needs neither `sub` nor
`room`. Errors come with a matching status and `{"error": "…"}`.

```sh
curl http://localhost:7880/v1/rooms -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" -d '{"name": "standup", "config": {"maxParticipants": 20}}'
```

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
| `POST /v1/render` `{source, room, options}` | Makes a video from a [raw recording](recording.md#raw), also from one that a [crash cut off](recording.md#after-a-crash). `source` is its path or the recording's id. It waits in the same queue as others. |
| `GET /v1/status` | What the server is [doing right now](#status). Needs `roomList`. |

## Status

`GET /v1/status`, or `getStatus()` in the SDK, answers with lists. Their lengths are the numbers, and every entry has
its id:

```ts
const { calls, recording, queued, composing } = await meetkit.getStatus();
console.log(calls.length, "calls,", composing.map((r) => `${r.id}: ${r.progress} %`));
```

| Field | |
|---|---|
| `calls` | [Rooms](#http) with someone in them: `sid`, `name`, `participantCount` and so on. |
| `recording` | Recordings that are running. Those with an `hlsUrl` are live streams. |
| `queued` | Recordings that wait for their video, the next one first. |
| `composing` | Videos being made, with `progress` in percent. |
| `composeLimit` | How many videos this server makes at a time. |
| `role` | `all`, `rtc` or `recorder`. |
| `redisConnected` | Only with Redis: whether it can be reached. |

With [separate recorders](separate-recorders.md), `queued` and `composing` cover all servers that share the
Redis, and `progress` can be 5 seconds old. `calls` and `recording` are always those of the server you ask.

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

Everything a host can do. The same list works from your backend with `POST /v1/rooms/{room}/actions` or
[`meetkit.moderate`](server-sdk.md#people-in-a-room), and from the browser with
[`room.moderate`](client-sdk.md#hosting). Each is `{ "type": … }` plus its fields. `?` marks those you can leave out.

**People**

| `type` | Fields | |
|---|---|---|
| `mute` | `identity`, `source?`, `sid?` | Without a source: everything they send. |
| `muteAll` | | All microphones except those of hosts and co-hosts. |
| `requestUnmute` | `identity`, `source` | Asks. Nobody can be unmuted from outside. |
| `remove` | `identity`, `reason?`, `ban?` | `ban` keeps them out until the room ends. They see the `reason`. |
| `setRole` | `identity`, `role` | At once, without reconnecting. Not higher than your own role. |
| `setPermissions` | `identity`, `canPublishSources` | What they may turn on, such as `["microphone"]`. `[]` for nothing. |
| `spotlight` | `identity?` | Highlights someone for everyone, and in recordings. Without an identity: nobody. |
| `lowerHand` | `identity` | |

**The door**

| `type` | Fields | |
|---|---|---|
| `setLocked` | `locked` | Nobody new gets in, except hosts and co-hosts. |
| `setWaitingRoom` | `enabled` | Turning it off lets everyone in who waits. |
| `admit`, `deny` | `identity` | |
| `admitAll` | | |

**Chat, questions and polls**

| `type` | Fields | |
|---|---|---|
| `setChat` | `enabled?`, `slowMode?` | Slow mode: seconds between one person's messages. |
| `deleteChat` | `messageId` | |
| `answerQuestion` | `questionId`, `answer?` | Without a text, it's marked as answered live. |
| `dismissQuestion` | `questionId` | |
| `createPoll` | `question`, `options`, `multiple?`, `liveResults?` | 2 to 20 options. |
| `closePoll` | `pollId` | Shows the results to everyone. |

**The room**

| `type` | Fields | |
|---|---|---|
| `setMetadata` | `metadata` | A text of up to 16 KB that everyone has in `room.info.metadata`, also those who come later. |
| `goLive` | | Webinars only. |
| `end` | | Hosts only. |

**Recording,** in the browser only with the `roomRecord` grant

| `type` | Fields | |
|---|---|---|
| `startRecording` | `options` | [Options](recording.md#options) |
| `stopRecording` | `recordingId` | |
| `pauseRecording` | `recordingId`, `paused` | The pause is left out of the video. |
| `setRecordingLayout` | `recordingId`, `layout` | [Layouts](recording.md#layouts) |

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
`track_unpublished`, `recording_started`, `recording_queued`, `recording_composing`, `recording_ended`, `webinar_live`,
`webinar_ended`.
What happens to a recording and when is described [here](recording.md#after-the-recording).

Answer with any 2xx status. Otherwise MeetKit tries again: for about 15 seconds, and `recording_ended` for about 9
minutes. `recording_composing` is sent only once, because the next one says more. Retries keep their `id`, so you can
ignore repeats. MeetKit has no database, so store what you need when an event arrives.
