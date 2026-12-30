# @meetkit/client

Meetings and webinars in the browser, for [MeetKit](https://github.com/chocovish/meetkit). Works with any framework. For
React there is also [`@meetkit/react`](https://www.npmjs.com/package/@meetkit/react).

```sh
npm install @meetkit/client
```

```ts
import { Room } from "@meetkit/client";

const room = new Room();
room.on("trackAdded", (track) => {
  if (track.kind === "video") document.body.append(track.attach());
});
await room.connect("https://meet.example.com", fetchToken); // from your backend
await room.localParticipant!.setMicrophoneEnabled(true);
await room.localParticipant!.setCameraEnabled(true);
```

[Your first meeting](https://github.com/chocovish/meetkit/blob/main/docs/getting-started.md) · [Guide and reference](https://github.com/chocovish/meetkit/blob/main/docs/client-sdk.md)
