# React: token route and meeting page

- [Token route](#token-route): Next.js, Express
- [Meeting page](#meeting-page)
- [Hosts](#hosts): mute, remove, ask to unmute
- [Chat](#chat)
- [Pick a part of the room](#pick-a-part-of-the-room)

## Token route

Next.js (App Router). Replace `getUser` and `findMeeting` with what the app has.

```ts
// app/api/meetings/[id]/token/route.ts
import { createToken } from "@meetkit/server";
import { findMeeting, getUser } from "@/lib/app";

export async function POST(request: Request, { params }: { params: Promise<{ id: string }> }) {
  const user = await getUser(request);
  if (!user) return Response.json({ error: "Please sign in." }, { status: 401 });
  const meeting = await findMeeting((await params).id);
  if (!meeting?.memberIds.includes(user.id)) return Response.json({ error: "Not found." }, { status: 404 });

  const isHost = meeting.ownerId === user.id;
  const token = await createToken(
    { apiKey: process.env.MEETKIT_API_KEY!, apiSecret: process.env.MEETKIT_API_SECRET! },
    {
      identity: user.id,
      name: user.name,
      room: meeting.id,
      grants: { role: isHost ? "host" : "speaker", roomRecord: isHost },
    },
  );
  return Response.json({ token });
}
```

Express: the same inside a handler.

```ts
import { createToken } from "@meetkit/server";
import express from "express";

const app = express();
app.post("/api/meetings/:id/token", requireLogin, async (req, res) => {
  const meeting = await findMeeting(req.params.id);
  if (!meeting?.memberIds.includes(req.user.id)) return res.status(404).json({ error: "Not found." });
  const isHost = meeting.ownerId === req.user.id;
  const token = await createToken(
    { apiKey: process.env.MEETKIT_API_KEY!, apiSecret: process.env.MEETKIT_API_SECRET! },
    {
      identity: req.user.id,
      name: req.user.name,
      room: meeting.id,
      grants: { role: isHost ? "host" : "speaker", roomRecord: isHost },
    },
  );
  res.json({ token });
});
```

Roles: `attendee` (watches and chats), `speaker` (the default in meetings), `cohost` (also moderates), `host` (also ends the
room). Other useful grants: `canPublishSources: ["microphone"]`, `hidden`, `skipWaitingRoom`, `canUpdateMetadata`.

In a plain JavaScript backend, leave out the `!` and the types.

### Room settings and the waiting room

A room that nobody created has no settings: no waiting room, no limit, no `webhookUrl`. It ends 20 seconds after the last
person left and forgets them. So create it **in the token route, on each request**. A 409 means that it exists already:

```ts
import { MeetKitApiError, MeetKitServer } from "@meetkit/server";

const meetkit = new MeetKitServer(process.env.MEETKIT_URL!, {
  apiKey: process.env.MEETKIT_API_KEY!,
  apiSecret: process.env.MEETKIT_API_SECRET!,
});

export async function ensureRoom(name: string) {
  try {
    await meetkit.createRoom(name, {
      waitingRoom: true,
      maxParticipants: 20,
      webhookUrl: `${process.env.PUBLIC_URL}/api/meetkit`, // only if the app wants events
    });
  } catch (e) {
    if (!(e instanceof MeetKitApiError && e.status === 409)) throw e;
  }
}
```

- **With a waiting room, pass `ttl: 60` to `createToken`.** Tokens last 6 hours by default. An old one could otherwise open the
  room again without its waiting room. `MEETKIT_AUTO_CREATE=off` on the MeetKit server rules that out: only the backend can
  create rooms then, but people have to join again after the server restarts.
- Signing a token needs no connection to MeetKit, but `createRoom` does. Answer with a readable error if it fails.
- Hosts and co-hosts skip the waiting room. Someone who was let in and reloads the page has to wait again.

## Meeting page

```tsx
// meeting.tsx
"use client";

import type { TrackSource } from "@meetkit/client";
import {
  MeetKitRoom,
  StartAudioButton,
  useRoom,
  useRoomEvent,
  useTiles,
  VideoTrack,
  type TrackReference,
} from "@meetkit/react";
import { useState } from "react";

interface Props {
  /** Address of the MeetKit server. */
  server: string;
  meetingId: string;
  /** Called when it's over, with a sentence to show. */
  onLeave: (message: string) => void;
}

/** Opens the camera and joins at once, so show it after a click on "Join". */
export function Meeting({ server, meetingId, onLeave }: Props) {
  const [problem, setProblem] = useState("");
  const fetchToken = async (): Promise<string> => {
    const response = await fetch(`/api/meetings/${meetingId}/token`, { method: "POST" });
    const body = await response.json().catch(() => ({}));
    if (!response.ok) throw new Error(body.error ?? "You can't join this meeting.");
    return body.token;
  };
  // onError: joining failed (token refused, room full, not admitted), or a device couldn't be opened.
  // onDisconnected: it's over after joining. Never both for the same thing.
  return (
    <MeetKitRoom
      server={server}
      token={fetchToken}
      camera
      microphone
      onError={(e) => setProblem(e.message)}
      onDisconnected={(_reason, message) => onLeave(message)}
    >
      {problem && <p role="alert">{problem}</p>}
      <Inside failed={problem} onLeave={onLeave} />
    </MeetKitRoom>
  );
}

function Inside({ failed, onLeave }: { failed: string; onLeave: (message: string) => void }) {
  const room = useRoom();
  const tiles = useTiles();
  if (!room.localParticipant) {
    if (failed) return <button onClick={() => onLeave(failed)}>Back</button>;
    return (
      <p>
        {room.state === "waiting" ? "The host will let you in soon. " : "Joining… "}
        <button onClick={() => onLeave("You left.")}>Leave</button>
      </p>
    );
  }
  return (
    <div className="mk-meeting">
      {room.state === "reconnecting" && <p role="status">Reconnecting…</p>}
      {room.info?.recording && <p role="status">● This meeting is being recorded</p>}
      <div className="mk-tiles">
        {tiles.map((t) => <Tile key={`${t.participant.identity}/${t.source}`} tile={t} />)}
      </div>
      <WaitingPeople />
      <Controls />
    </div>
  );
}

function Tile({ tile: { participant: p, source, track } }: { tile: TrackReference }) {
  const screen = source === "screenShare";
  return (
    <figure className="mk-tile" data-speaking={p.isSpeaking && !screen}>
      {track && !track.muted ? (
        <VideoTrack track={track} style={{ objectFit: screen ? "contain" : "cover" }} />
      ) : (
        <span aria-hidden>{p.name.slice(0, 1).toUpperCase()}</span>
      )}
      <figcaption>
        {p.name}{p.isLocal && " (you)"}{screen && " · screen"}{!screen && !p.isMicrophoneOn && " · muted"}
      </figcaption>
    </figure>
  );
}

function Controls() {
  const room = useRoom();
  const [problem, setProblem] = useState("");
  const me = room.localParticipant;
  // Later, when a device is unplugged and there is no other.
  useRoomEvent("deviceFailed", (e) => setProblem(e.message));
  if (!me) return null;
  const may = (source: TrackSource) => me.permissions.canPublishSources.includes(source);
  const run = (work: Promise<unknown>) => {
    setProblem("");
    work.catch((e: Error) => setProblem(e.message));
  };
  const recording = room.recordings.find((r) => ["starting", "active", "paused"].includes(r.status));
  return (
    <div role="toolbar" aria-label="Call">
      {may("microphone") && (
        <button aria-pressed={me.isMicrophoneOn} onClick={() => run(me.setMicrophoneEnabled(!me.isMicrophoneOn))}>
          Microphone
        </button>
      )}
      {may("camera") && (
        <button aria-pressed={me.isCameraOn} onClick={() => run(me.setCameraEnabled(!me.isCameraOn))}>Camera</button>
      )}
      {may("screenShare") && (
        <button aria-pressed={me.isScreenShareOn} onClick={() => run(me.setScreenShareEnabled(!me.isScreenShareOn))}>
          Share screen
        </button>
      )}
      {me.permissions.canRecord && (
        <button
          aria-pressed={Boolean(recording)}
          onClick={() =>
            run(
              recording
                ? room.moderate({ type: "stopRecording", recordingId: recording.id })
                : room.moderate({ type: "startRecording", options: { layout: { type: "speaker" } } }),
            )
          }
        >
          Record
        </button>
      )}
      <StartAudioButton>Turn on sound</StartAudioButton>
      {me.role === "host" && (
        <button onClick={() => run(room.moderate({ type: "end" }))}>End for everyone</button>
      )}
      <button onClick={() => room.disconnect()}>Leave</button>
      {problem && <p role="alert">{problem}</p>}
    </div>
  );
}

/** Without this, nobody can be let in when the room has a waiting room. Empty for everyone but hosts and co-hosts. */
function WaitingPeople() {
  const room = useRoom();
  return room.waiting.map((w) => (
    <p key={w.identity} role="status">
      {w.name} is waiting
      <button onClick={() => room.moderate({ type: "admit", identity: w.identity }).catch(console.error)}>Let in</button>
      <button onClick={() => room.moderate({ type: "deny", identity: w.identity }).catch(console.error)}>Refuse</button>
    </p>
  ));
}
```

The layout matters more than the looks. Whatever the app uses for styles, tiles need a size and the video must fill its
tile:

```css
.mk-meeting { height: 100dvh; display: flex; flex-direction: column; }
.mk-tiles { flex: 1; min-height: 0; display: grid; gap: 8px; grid-template-columns: repeat(auto-fit, minmax(280px, 1fr)); grid-auto-rows: minmax(0, 1fr); }
.mk-tile { position: relative; margin: 0; min-height: 0; overflow: hidden; display: grid; place-items: center; background: #1c232b; color: #fff; }
.mk-tile video { position: absolute; inset: 0; width: 100%; height: 100%; }
.mk-tile figcaption { position: absolute; left: 8px; bottom: 8px; }
.mk-tile[data-speaking="true"] { outline: 3px solid #37c28a; }
```

`<MeetKitRoom>` joins when it appears and leaves when it goes, so `onLeave` should take it off the page. In strict mode it
still joins only once.

## Hosts

```tsx
import type { ModerationAction } from "@meetkit/client";
import { useRoom, useRoomEvent } from "@meetkit/react";
import { useState } from "react";

export function People() {
  const room = useRoom();
  const [problem, setProblem] = useState("");
  const moderates = room.localParticipant?.permissions.canModerate;
  const run = (action: ModerationAction) => room.moderate(action).then(() => setProblem(""), (e: Error) => setProblem(e.message));
  return (
    <ul>
      {room.allParticipants.map((p) => (
        <li key={p.identity}>
          {p.name} {p.handRaisedAt && "✋"}
          {moderates && !p.isLocal && (
            <>
              {/* Without a source, the camera would go off too. */}
              <button onClick={() => run({ type: "mute", identity: p.identity, source: "microphone" })}>Mute</button>
              <button onClick={() => run({ type: "requestUnmute", identity: p.identity, source: "microphone" })}>
                Ask to unmute
              </button>
              <button onClick={() => run({ type: "remove", identity: p.identity })}>Remove</button>
            </>
          )}
        </li>
      ))}
      {problem && <li role="alert">{problem}</li>}
    </ul>
  );
}

/** Nobody can be unmuted from outside, only asked. */
export function UnmuteRequest() {
  const room = useRoom();
  const [by, setBy] = useState<string>();
  useRoomEvent("unmuteRequested", (source, name) => source === "microphone" && setBy(name ?? "The host"));
  if (!by) return null;
  return (
    <div role="alertdialog">
      {by} asks you to unmute.
      <button onClick={() => { setBy(undefined); void room.localParticipant?.setMicrophoneEnabled(true); }}>Unmute</button>
      <button onClick={() => setBy(undefined)}>Not now</button>
    </div>
  );
}
```

All actions are in `ModerationAction` in `protocol.gen.d.ts`. The backend can do the same with
`meetkit.moderate(room, action)`.

## Chat

```tsx
import { useChat } from "@meetkit/react";
import { useState } from "react";

export function Chat() {
  const { messages, send } = useChat();
  const [text, setText] = useState("");
  const [problem, setProblem] = useState("");
  return (
    <section aria-label="Chat">
      <ul>{messages.map((m) => <li key={m.id}><b>{m.fromName}</b> {m.text}</li>)}</ul>
      <form
        onSubmit={(e) => {
          e.preventDefault();
          send(text).then(() => { setText(""); setProblem(""); }, (e: Error) => setProblem(e.message));
        }}
      >
        <input aria-label="Message" value={text} onChange={(e) => setText(e.target.value)} required />
      </form>
      {problem && <p role="alert">{problem}</p>}
    </section>
  );
}
```

## Pick a part of the room

| Hook | Use it for |
|---|---|
| `useRoom()` | The normal choice. Re-renders on every change. |
| `useRoomValue((r) => r.info?.recording)` | One value, in large rooms. |
| `useRoomContext()` | Calling methods without re-rendering. |
| `useTiles(["screenShare", "camera"])` | What to draw. |
| `useRoomEvent("reaction", handler)` | Things that happen once. |

Devices (`listDevices`, `track.restart({ deviceId })`), a preview before joining (`createCameraTrack`) and network checks
(`checkNetwork`) come from `@meetkit/client`. Ready-made parts:
<https://github.com/chocovish/meetkit/blob/main/docs/react-sdk.md#recipes>
