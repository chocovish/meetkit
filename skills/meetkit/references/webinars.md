# Webinars

Only the stage is seen and heard: hosts, co-hosts and speakers. Attendees watch, chat, ask and vote.

Create the room before anyone joins. Without this it becomes a normal meeting:

```ts
await meetkit.createRoom("launch", {
  kind: "webinar",
  // A stream for those beyond the first 100, about 3 seconds behind.
  hls: { layout: { type: "presentation" }, width: 1280, height: 720, file: false },
  hlsAfter: 100,
  autoRecord: { options: { layout: { type: "presentation" } } }, // only if it should be recorded
});
```

Tokens: `role: "host"` or `"speaker"` for the stage. In webinars people without a role are attendees. A 409 from
`createRoom` means that it exists already.

It starts `backstage`: the stage can talk, attendees wait until a host does `goLive`.

```tsx
import { LiveStream, MeetKitRoom, useRoom } from "@meetkit/react";

export function WebinarPage({ server, fetchToken, onStage }: { server: string; fetchToken: () => Promise<string>; onStage: boolean }) {
  // Attendees have no camera, so don't ask for one.
  return (
    <MeetKitRoom server={server} token={fetchToken} camera={onStage} microphone={onStage}>
      <Webinar />
    </MeetKitRoom>
  );
}

function Webinar() {
  const room = useRoom();
  const me = room.localParticipant;
  if (!room.info || !me) return <p>Joining…</p>;
  const { canModerate, canPublish } = me.permissions;
  return (
    <>
      {room.info.stage === "backstage" && !canPublish ? (
        <p>We'll start in a moment.</p>
      ) : room.delivery === "hls" ? (
        <LiveStream controls />
      ) : (
        <Stage />
      )}
      {canModerate && room.info.stage === "backstage" && (
        <button onClick={() => room.moderate({ type: "goLive" })}>Go live</button>
      )}

      <h2>Questions</h2>
      {[...room.questions].sort((a, b) => b.upvotes - a.upvotes).map((q) => (
        <p key={q.id}>
          <button onClick={() => room.upvoteQuestion(q.id)}>▲ {q.upvotes}</button> {q.text} {q.answered && "✓"}
          {canModerate && !q.answered && (
            <button onClick={() => room.moderate({ type: "answerQuestion", questionId: q.id })}>Answered</button>
          )}
        </p>
      ))}

      {room.polls.map((p) => (
        <fieldset key={p.id} disabled={!p.open}>
          <legend>{p.question}</legend>
          {p.options.map((option, i) => (
            <button key={option} onClick={() => room.votePoll(p.id, [i])}>
              {option} {p.results && `${p.results[i]} of ${p.voters}`}
            </button>
          ))}
        </fieldset>
      ))}
    </>
  );
}
```

`<Stage />` is the grid of tiles from [react.md](react.md#meeting-page).

| | |
|---|---|
| Ask | `room.askQuestion(text, { anonymous: true })` |
| Make a poll | `room.moderate({ type: "createPoll", question, options, liveResults: true })`, later `closePoll` |
| Bring someone on stage | `room.moderate({ type: "setRole", identity, role: "speaker" })`. They can turn on their camera at once, without joining again. `attendee` sends them back. |
| End it | `room.moderate({ type: "end" })` |

- **Always handle `room.delivery === "hls"`** if the room has `hls`. Those viewers get no tracks at all.
- Attendees see the stage and a number (`room.info.attendeeCount`), not each other. Moderators see everyone.
- One room sends about 100 videos well: one speaker to 100 direct viewers, two speakers to 50. Set `hlsAfter` accordingly.
- For large audiences put a CDN in front of `/hls` and set `MEETKIT_HLS_URL` on the server.

More: <https://github.com/chocovish/meetkit/blob/main/docs/webinars.md>
