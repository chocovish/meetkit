# @meetkit/react

React hooks and unstyled components for [MeetKit](https://github.com/chocovish/meetkit) meetings and webinars.

```sh
npm install @meetkit/react @meetkit/client
```

```tsx
import { MeetKitRoom, StartAudioButton, useTiles, VideoTrack } from "@meetkit/react";

function Stage() {
  return (
    <>
      {useTiles().map(({ participant, source, track }) => (
        <figure key={participant.identity + source}>
          {track && !track.muted ? <VideoTrack track={track} /> : <b>{participant.name}</b>}
        </figure>
      ))}
      <StartAudioButton />
    </>
  );
}

<MeetKitRoom server="https://meet.example.com" token={fetchToken} camera microphone>
  <Stage />
</MeetKitRoom>
```

[Your first meeting](https://github.com/chocovish/meetkit/blob/main/docs/getting-started.md) · [Guide, recipes and reference](https://github.com/chocovish/meetkit/blob/main/docs/react-sdk.md)
