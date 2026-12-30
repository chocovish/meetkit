# Webinars

A webinar is a room where only the stage is seen and heard: hosts, co-hosts and speakers. Everyone else watches, asks
and votes.

```ts
await meetkit.createRoom("launch", {
  kind: "webinar",
  hls: { layout: { type: "presentation" }, width: 1280, height: 720, file: false },
  hlsAfter: 100,
  autoRecord: { options: { layout: { type: "presentation" } } },
});
const token = await meetkit.createToken({ identity: user.id, name: user.name, room: "launch" }); // an attendee
```

- **Backstage.** It starts with the stage talking among itself while attendees wait. `goLive` starts the
  show, `end` closes it. `room.info.stage` is `backstage`, `live` or `ended`.
- **Attendees** can chat, react, raise a hand, ask questions, upvote and vote in polls. They see the stage and
  how many are watching, not each other. Moderators see everyone.
- **Bring someone on stage** with `setRole` and `speaker`. They stay connected and can turn on their camera
  at once. `attendee` takes them back.
- **Questions:** `askQuestion`, `upvoteQuestion`, then `answerQuestion` or `dismissQuestion`.
- **Polls:** `createPoll`, `votePoll`, `closePoll`. `liveResults` shows totals before it closes.

## Big audiences

Attendees watch in one of two ways:

| | Directly (WebRTC) | Stream (HLS) |
|---|---|---|
| Behind the stage | well under a second | about 3 seconds, more on slow networks |
| Costs the server | bandwidth per viewer | one encoder for all, and bandwidth unless a CDN sends it |
| Network | UDP or TCP to the media port | anything that opens websites |

Set `hls` to have a stream and `hlsAfter` to say how many may watch directly. [About 100](scaling.md#what-fills-up-first) is
a good number for one speaker, and fewer if several cameras are on. Later ones get the stream. So
does anyone whose network lets nothing else through. Chat, questions and polls stay instant either way, and
someone brought on stage changes to a direct connection by themselves.

In your page, show one or the other. [A complete component](react-sdk.md#a-webinar):

```tsx
import { LiveStream, useRoomValue } from "@meetkit/react";

function Picture() {
  const delivery = useRoomValue((room) => room.delivery);
  return delivery === "hls" ? <LiveStream controls /> : <Stage />;
}
```

For a large audience put a CDN in front of `/hls` and give its address as `MEETKIT_HLS_URL`. The files say how
long they may be kept. Whoever knows a stream's address can watch: its random id is the only protection.
`hls` takes the same options as a [recording](recording.md#options). Leave out `file: false` to record the webinar
with the same options too. The stream is composed while the webinar runs, on the server it runs on, and the MP4
[afterwards](recording.md#after-the-recording).
