# Building a frontend

[`@meetkit/client`](https://www.npmjs.com/package/@meetkit/client) works with any framework.
[`@meetkit/react`](https://www.npmjs.com/package/@meetkit/react) adds hooks and a few unstyled elements.
[examples/web](../examples/web) has a complete meeting page and webinar page.

## React

```tsx
import { MeetKitRoom, StartAudioButton, useLocalParticipant, useTiles, VideoTrack } from "@meetkit/react";

function Stage() {
  const me = useLocalParticipant();
  return (
    <>
      {useTiles().map(({ participant, source, track }) => (
        <figure key={participant.identity + source}>
          {track && !track.muted ? <VideoTrack track={track} /> : <b>{participant.name}</b>}
        </figure>
      ))}
      <button onClick={() => me?.setScreenShareEnabled(true)}>Share screen</button>
      <StartAudioButton />
    </>
  );
}

<MeetKitRoom server="https://meet.example.com" token={fetchToken} camera microphone>
  <Stage />
</MeetKitRoom>
```

- Pass a function as `token` if you can. After a long interruption the client then gets a new one.
- You don't need an element for sound. Everyone is heard as soon as the browser allows it, and
  `<StartAudioButton>` only appears while it doesn't.
- `useRoom()` re-renders on every change. `useRoomValue(select)` only does when the selected value changes.
- `useRoomEvent(event, handler)`, `useParticipants()`, `useChat()` and `<LiveStream>` cover the rest. For
  calling methods without re-rendering there is `useRoomContext()`.

## Without React

```ts
import { Room } from "@meetkit/client";

const room = new Room();
room.on("trackAdded", (track) => {
  if (track.kind === "video") document.body.append(track.attach());
});
await room.connect("https://meet.example.com", token);
await room.localParticipant!.setMicrophoneEnabled(true);
await room.localParticipant!.setCameraEnabled(true);
```

`room.on(…)` returns a function that stops listening. The event `changed` fires once after any batch of
changes, which makes it the only one you need for re-rendering.

## Good to know

- **Video follows the page.** Each video arrives in the size its element has, and not at all while hidden or
  scrolled away. If you use `track.mediaStreamTrack` without an element, set `adaptiveStream: false`.
- **Devices:** `listDevices(kind)`, `onDevicesChanged`, `localTrack.restart({ deviceId })`,
  `room.setAudioOutput(deviceId)`. For a preview before joining, `createCameraTrack()` and later
  `localParticipant.publishTrack(track)`.
- **Your own effects:** `localTrack.replaceMedia(…)` swaps in a processed track, such as a blurred
  background from a canvas.
- **Before a meeting:** `browserSupport()` says what is missing, and `checkNetwork(server, token)` tries UDP
  and TCP in about five seconds. Give it a token for a throwaway room.
- **During one:** `connectionQualityChanged`, `room.rtt` and `room.connectionInfo()`.
- **Errors** meant for people have a readable `message`. A `DeviceError` says whether permission was refused
  or the device is missing or in use.
- **Your own messages:** `room.sendData(payload, { topic, to })` and the `data` event. They arrive reliably
  and in order.
- **Recording:** `room.info.recording` is true for everyone while it runs. Show it.

## Try it

```sh
npm install && npm run build
cargo run --release -p meetkit-server -- --dev
npm run dev -w meetkit-example-web
```

Open `http://localhost:5173/?name=Ann&role=host` and `http://localhost:5173/?name=Bob`, or the same with
`webinar.html`. The example hands out any role to anyone, so don't put it online.
