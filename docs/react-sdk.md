# React SDK

`@meetkit/react` turns a room into React state. It gives you hooks and a few plain elements, and leaves the looks to
you: there is no finished screen to fight with.

```sh
npm install @meetkit/react @meetkit/client
```

New here? [Your first meeting](getting-started.md) builds a complete one in ten minutes.

**On this page:** [The room component](#the-room-component) · [Showing people](#showing-people) · [Hooks](#hooks) ·
[Recipes](#recipes) · [Four things to know](#four-things-to-know) · [Reference](#reference)

## The room component

`<MeetKitRoom>` joins when it appears and leaves when it goes. Everything inside can use the hooks.

```tsx
import { MeetKitRoom } from "@meetkit/react";

<MeetKitRoom
  server="https://meet.example.com"
  token={fetchToken}
  camera
  microphone
  onDisconnected={(reason, message) => router.push(`/goodbye?why=${reason}`)}
  onError={(error) => toast(error.message)}
>
  <Meeting />
</MeetKitRoom>
```

| Prop | |
|---|---|
| `server` | Address of the MeetKit server. |
| `token` | A function that fetches a token from [your backend](server-sdk.md#let-people-join). A string works too, until it expires. While it's `undefined`, nothing happens. |
| `camera`, `microphone` | Turn on after joining. An object chooses a device: `camera={{ deviceId }}`. |
| `options` | [Options of the room](client-sdk.md#the-room). Read once. |
| `onDisconnected(reason, message)` | The call is over: you left, were removed, or it couldn't be repaired. Not for short drops. |
| `onError(error)` | Joining failed: your token function threw, the room is full, the host refused, … Or a device couldn't be opened. `error.message` is made for people. |

**If joining fails, only `onError` is called,** not `onDisconnected`. Offer a way back there too. `room.localParticipant` is
still `undefined` then, while after a camera problem you are in the meeting.

**To leave,** call `room.disconnect()` and let `onDisconnected` show something else. Removing the component leaves too,
but silently.

## Showing people

```tsx
import { StartAudioButton, useTiles, VideoTrack } from "@meetkit/react";

function Stage() {
  const tiles = useTiles();
  return (
    <div className="grid">
      {tiles.map(({ participant, source, track }) => (
        <figure key={participant.identity + source} data-speaking={participant.isSpeaking}>
          {track && !track.muted ? <VideoTrack track={track} /> : <Avatar name={participant.name} />}
          <figcaption>{participant.name}</figcaption>
        </figure>
      ))}
      <StartAudioButton>Turn on sound</StartAudioButton>
    </div>
  );
}
```

- **`useTiles()`** gives shared screens first, then one tile for everyone with a camera, whether it's on or off. For
  only screens: `useTiles(["screenShare"])`.
- **`<VideoTrack>`** is an ordinary `<video>`. Give it a size with CSS, because MeetKit sends video that fits.
- **Sound needs no element.** You hear everyone. `<StartAudioButton>` only appears if the browser wants a click first,
  so always put it somewhere.

## Hooks

| Hook | Gives you | Re-renders |
|---|---|---|
| `useRoom()` | The [room](client-sdk.md#room) | on every change |
| `useRoomValue(select)` | One value from it | only when that value changes |
| `useRoomContext()` | The room, for calling methods | never |
| `useTiles(sources?)` | What to draw | on every change |
| `useParticipants()` | Everyone, you first | on every change |
| `useLocalParticipant()` | You, or `undefined` before joining | on every change |
| `useChat()` | `{ messages, send }` | on new messages |
| `useRoomEvent(event, handler)` | Calls you on an [event](client-sdk.md#events) | never |

Start with `useRoom()`. It's simple, and fast enough for normal meetings. In large rooms "every change" includes
everyone who starts to talk, so give small parts their own value:

```tsx
import { useRoomValue } from "@meetkit/react";

function RecordingBadge() {
  const recording = useRoomValue((room) => room.info?.recording ?? false);
  return recording ? <span>● Recording</span> : null;
}
```

## Recipes

Copy what you need. They only use what is described above.

### Buttons for camera, microphone and screen

```tsx
import type { TrackSource } from "@meetkit/client";
import { useRoom, useRoomEvent } from "@meetkit/react";
import { useState } from "react";

export function Controls() {
  const room = useRoom();
  const [problem, setProblem] = useState("");
  const me = room.localParticipant;
  // The camera was unplugged, for example, and there is no other.
  useRoomEvent("deviceFailed", (error) => setProblem(error.message));
  if (!me) return null;

  const may = (source: TrackSource) => me.permissions.canPublishSources.includes(source);
  const run = (work: Promise<void>) => {
    setProblem("");
    work.catch((e: Error) => setProblem(e.message));
  };
  return (
    <div role="toolbar">
      {may("microphone") && (
        <button aria-pressed={me.isMicrophoneOn} onClick={() => run(me.setMicrophoneEnabled(!me.isMicrophoneOn))}>
          Microphone
        </button>
      )}
      {may("camera") && (
        <button aria-pressed={me.isCameraOn} onClick={() => run(me.setCameraEnabled(!me.isCameraOn))}>
          Camera
        </button>
      )}
      {may("screenShare") && (
        <button
          aria-pressed={me.isScreenShareOn}
          onClick={() => run(me.setScreenShareEnabled(!me.isScreenShareOn, { audio: true }))}
        >
          Share screen
        </button>
      )}
      <button aria-pressed={Boolean(me.handRaisedAt)} onClick={() => run(me.setHandRaised(!me.handRaisedAt))}>
        ✋
      </button>
      <button onClick={() => room.disconnect()}>Leave</button>
      {problem && <p role="alert">{problem}</p>}
    </div>
  );
}
```

### A lobby with a camera preview

```tsx
import { createCameraTrack, type LocalTrack } from "@meetkit/client";
import { VideoTrack } from "@meetkit/react";
import { useEffect, useState } from "react";

export function Lobby({ onJoin }: { onJoin: (choice: { camera: boolean }) => void }) {
  const [camera, setCamera] = useState(true);
  const [preview, setPreview] = useState<LocalTrack>();
  const [problem, setProblem] = useState("");

  useEffect(() => {
    if (!camera) return;
    let track: LocalTrack | undefined;
    let gone = false;
    createCameraTrack().then(
      (t) => {
        if (gone) return t.stop();
        track = t;
        setPreview(t);
      },
      (e: Error) => setProblem(e.message),
    );
    return () => {
      gone = true;
      track?.stop(); // releases the camera
      setPreview(undefined);
    };
  }, [camera]);

  return (
    <div>
      {preview ? <VideoTrack track={preview} style={{ transform: "scaleX(-1)" }} /> : <p>Your camera is off.</p>}
      {problem && <p role="alert">{problem}</p>}
      <label>
        <input type="checkbox" checked={camera} onChange={(e) => setCamera(e.target.checked)} /> Camera
      </label>
      <button onClick={() => onJoin({ camera })}>Join</button>
    </div>
  );
}
```

Then show `<MeetKitRoom camera={choice.camera} …>` in its place.

### A menu to choose the camera

```tsx
import { listDevices, onDevicesChanged } from "@meetkit/client";
import { useLocalParticipant } from "@meetkit/react";
import { useEffect, useState } from "react";

export function CameraMenu() {
  const me = useLocalParticipant();
  const on = me?.isCameraOn;
  const [cameras, setCameras] = useState<MediaDeviceInfo[]>([]);

  useEffect(() => {
    const update = () => void listDevices("camera").then(setCameras);
    update();
    return onDevicesChanged(update);
  }, [on]); // names appear once permission was given

  if (!me?.camera) return null;
  return (
    <select value={me.camera.deviceId} onChange={(e) => me.camera?.restart({ deviceId: e.target.value })}>
      {cameras.map((c) => <option key={c.deviceId} value={c.deviceId}>{c.label}</option>)}
    </select>
  );
}
```

### People, with buttons for the host

```tsx
import { useRoom } from "@meetkit/react";

export function People() {
  const room = useRoom();
  const host = room.localParticipant?.permissions.canModerate;
  return (
    <ul>
      {room.allParticipants.map((p) => (
        <li key={p.identity}>
          {p.name} {p.isLocal && "(you)"} {!p.isMicrophoneOn && "🔇"} {p.handRaisedAt && "✋"}
          {host && !p.isLocal && (
            <>
              <button onClick={() => room.moderate({ type: "mute", identity: p.identity, source: "microphone" })}>Mute</button>
              <button onClick={() => room.moderate({ type: "remove", identity: p.identity })}>Remove</button>
            </>
          )}
        </li>
      ))}
    </ul>
  );
}
```

### A waiting room

For the one who waits, `room.state` is `waiting`. The host sees who is at the door in `room.waiting`:

```tsx
import { useRoom } from "@meetkit/react";
import type { ReactNode } from "react";

export function Door({ children }: { children: ReactNode }) {
  const room = useRoom();
  if (room.state === "waiting") {
    return <p>The host will let you in soon. <button onClick={() => room.disconnect()}>Leave</button></p>;
  }
  if (!room.localParticipant) return <p>Joining…</p>;
  return (
    <>
      {room.waiting.map((w) => (
        <p key={w.identity}>
          {w.name} would like to join.
          <button onClick={() => room.moderate({ type: "admit", identity: w.identity })}>Let in</button>
          <button onClick={() => room.moderate({ type: "deny", identity: w.identity })}>Refuse</button>
        </p>
      ))}
      {room.state === "reconnecting" && <p>Reconnecting…</p>}
      {children}
    </>
  );
}
```

Switch it on with `waitingRoom: true` when your backend [creates the room](server-sdk.md#rooms). Someone who was let in and
then reloads the page has to wait again.

### Chat

```tsx
import { useChat } from "@meetkit/react";
import { useState } from "react";

export function Chat() {
  const { messages, send } = useChat();
  const [text, setText] = useState("");
  return (
    <section>
      <ul>
        {messages.map((m) => (
          <li key={m.id}><b>{m.fromName}</b> {m.text} {m.to && <i>(private)</i>}</li>
        ))}
      </ul>
      <form
        onSubmit={async (e) => {
          e.preventDefault();
          await send(text); // send(text, "user_ann") writes to one person
          setText("");
        }}
      >
        <input value={text} onChange={(e) => setText(e.target.value)} required />
      </form>
    </section>
  );
}
```

### A record button

Appears only for people with the `roomRecord` grant:

```tsx
import { useRoom } from "@meetkit/react";

export function RecordButton() {
  const room = useRoom();
  if (!room.localParticipant?.permissions.canRecord) return null;
  const running = room.recordings.find((r) => ["starting", "active", "paused"].includes(r.status));
  return running ? (
    <button onClick={() => room.moderate({ type: "stopRecording", recordingId: running.id })}>Stop recording</button>
  ) : (
    <button onClick={() => room.moderate({ type: "startRecording", options: { layout: { type: "speaker" } } })}>
      Record
    </button>
  );
}
```

The finished video comes [to your backend](recording.md#a-complete-example), a while after the meeting.

### Reactions that float away

```tsx
import { useRoomContext, useRoomEvent } from "@meetkit/react";
import { useState } from "react";

export function Reactions() {
  const room = useRoomContext();
  const [flying, setFlying] = useState<{ id: string; emoji: string }[]>([]);
  useRoomEvent("reaction", (emoji) => {
    const id = crypto.randomUUID();
    setFlying((all) => [...all, { id, emoji }]);
    setTimeout(() => setFlying((all) => all.filter((r) => r.id !== id)), 3_000);
  });
  return (
    <>
      {["👍", "🎉", "😂"].map((e) => <button key={e} onClick={() => room.sendReaction(e)}>{e}</button>)}
      {flying.map((r) => <span key={r.id} className="float-up">{r.emoji}</span>)}
    </>
  );
}
```

### A webinar

One page for the stage and the audience:

```tsx
import { LiveStream, useRoom } from "@meetkit/react";

export function Webinar() {
  const room = useRoom();
  const me = room.localParticipant;
  if (!room.info || !me) return <p>Joining…</p>;
  if (room.info.stage === "backstage" && !me.permissions.canPublish) return <p>We'll start in a moment.</p>;
  return (
    <>
      {room.delivery === "hls" ? <LiveStream controls /> : <Stage />}
      <p>{room.info.attendeeCount} watching</p>
      {me.permissions.canModerate && room.info.stage === "backstage" && (
        <button onClick={() => room.moderate({ type: "goLive" })}>Go live</button>
      )}
    </>
  );
}
```

How to set one up, and how to reach thousands: [Webinars](webinars.md).

## Four things to know

**1. `useRoomValue` must return the same thing twice.** Making a new array or object in it causes an endless loop:

```tsx
import { useRoomValue, useParticipants } from "@meetkit/react";

function Names() {
  // Wrong: map() makes a new array every time.
  // const names = useRoomValue((room) => room.allParticipants.map((p) => p.name));

  // Right: a string, number or boolean, or something the room keeps itself, like room.chat.
  const names = useRoomValue((room) => room.allParticipants.map((p) => p.name).join(", "));

  // Also right: take everything, then calculate.
  const muted = useParticipants().filter((p) => !p.isMicrophoneOn);
  return <p>{names} ({muted.length} muted)</p>;
}
```

**2. A participant is one object that changes.** `React.memo` can't notice that, so a memoised tile with
`participant` as its prop goes stale. Leave `memo` away, or read changing values inside with `useRoomValue`.

**3. Keep `identity` the same.** The token function runs again after a long interruption. If it makes up a new identity
each time, the person comes back as a stranger. Take it from your login.

**4. It's a client component.** In Next.js, files that use it need `"use client"`. The package can be imported on the
server without harm, but only joins in the browser.

## Reference

**Components:** `<MeetKitRoom>`, `<RoomProvider room>` for a [`Room`](client-sdk.md#the-room) that you connect yourself,
`<VideoTrack track>`, `<LiveStream>`, `<StartAudioButton>`. The last three pass all other props to their `<video>` or
`<button>`.

**Hooks:** [above](#hooks).

**Everything else,** such as devices, errors, moderating and network checks, comes from
[`@meetkit/client`](client-sdk.md).

A meeting page and a webinar page to look around in are in [examples/web](../examples/web).
