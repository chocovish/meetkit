# Without React

The token route is the same as in [react.md](react.md#token-route). In the browser, `Room` does everything. This works in
plain JavaScript and as the core of a Vue, Svelte or Angular component.

```ts
import { Room, type Participant } from "@meetkit/client";

export async function join(server: string, meetingId: string, tiles: HTMLElement, onLeave: (message: string) => void) {
  const room = new Room();

  // One tile for each person. Drawing again on every change is enough, because attach() does nothing new for an
  // element that shows the track already.
  const elements = new Map<string, HTMLVideoElement>();
  const draw = () => {
    const wanted = new Set<string>();
    for (const p of room.allParticipants as Participant[]) {
      for (const track of [p.screenShare, p.camera]) {
        if (!track || track.muted) continue;
        const key = `${p.identity}/${track.source}`;
        wanted.add(key);
        let video = elements.get(key);
        if (!video) {
          video = document.createElement("video");
          elements.set(key, video);
          tiles.append(video);
        }
        if (!track.elements.has(video)) track.attach(video);
        video.title = p.name;
      }
    }
    for (const [key, video] of elements) {
      if (wanted.has(key)) continue;
      video.remove();
      elements.delete(key);
    }
  };

  // Listen before connecting, so that nobody is missed.
  room.on("changed", draw);
  room.on("disconnected", (_reason, message) => onLeave(message));

  await room.connect(server, async () => {
    const response = await fetch(`/api/meetings/${meetingId}/token`, { method: "POST" });
    if (!response.ok) throw new Error("You can't join this meeting.");
    return (await response.json()).token;
  });
  // Without a camera one can still take part.
  await room.localParticipant!.setMicrophoneEnabled(true).catch((e: Error) => console.warn(e.message));
  await room.localParticipant!.setCameraEnabled(true).catch((e: Error) => console.warn(e.message));
  return room;
}
```

- Give the videos a size with CSS: `video { width: 320px; aspect-ratio: 16 / 9; object-fit: cover; }`.
- Sound plays by itself. While `room.audioBlocked` is true, show a button that calls `room.startAudio()`.
- Call `room.disconnect()` when the component goes away.
- **Vue, Svelte and signals:** don't make the `Room` itself reactive, since proxies break it. Keep it in a plain variable
  (`shallowRef` or `markRaw` in Vue, `$state.raw` in Svelte). On `changed`, copy `room.version` into something reactive and
  read the room again when that changes.

| | |
|---|---|
| Buttons | `me.setMicrophoneEnabled(on)`, `me.setCameraEnabled(on)`, `me.setScreenShareEnabled(on)` in the click handler, with `me = room.localParticipant` |
| Chat | `room.chat`, `room.sendChat(text, toIdentity?)` |
| Hosting | `room.moderate({ type: "mute", identity, source: "microphone" })`, `room.waiting` |
| Own messages | `room.sendData(payload, { topic, to })` and the event `data` |
| Errors | `DisconnectedError.reason` and `DeviceError.kind`. Every `message` can be shown to people. |

More: <https://github.com/chocovish/meetkit/blob/main/docs/client-sdk.md>
