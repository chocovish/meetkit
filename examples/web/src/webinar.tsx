import { LiveStream, useParticipants, useRoom, useTiles } from "@meetkit/react";
import { type FormEvent } from "react";
import { Chat, MediaButtons, start, Tile } from "./common.js";

function Questions() {
  const room = useRoom();
  const moderator = room.localParticipant?.permissions.canModerate;
  const ask = (e: FormEvent<HTMLFormElement>) => {
    e.preventDefault();
    const form = e.currentTarget;
    void room.askQuestion(String(new FormData(form).get("text"))).then(() => form.reset());
  };
  return (
    <section>
      <h3>Questions</h3>
      <ul>
        {[...room.questions].sort((a, b) => b.upvotes - a.upvotes).map((q) => (
          <li key={q.id}>
            <button aria-label="Upvote" onClick={() => void room.upvoteQuestion(q.id)}>▲ {q.upvotes}</button>{" "}
            {q.text}{q.answered && " ✓"}{q.answer && <i> {q.answer}</i>}
            {moderator && !q.answered && (
              <button onClick={() => void room.moderate({ type: "answerQuestion", questionId: q.id })}>Answered</button>
            )}
          </li>
        ))}
      </ul>
      <form onSubmit={ask}><input name="text" aria-label="Question" placeholder="Ask a question" required /></form>
    </section>
  );
}

function Polls() {
  const room = useRoom();
  return room.polls.map((p) => (
    <section key={p.id}>
      <h3>{p.question}</h3>
      {p.options.map((o, i) => (
        <p key={o}>
          <button disabled={!p.open} onClick={() => void room.votePoll(p.id, [i])}>{o}</button>{" "}
          {p.results && `${p.results[i]} of ${p.voters}`}
        </p>
      ))}
    </section>
  ));
}

function HostControls() {
  const room = useRoom();
  const people = useParticipants();
  if (!room.localParticipant?.permissions.canModerate) return null;
  const setRole = (identity: string, role: "speaker" | "attendee") => void room.moderate({ type: "setRole", identity, role });
  return (
    <section>
      <h3>People</h3>
      <ul>
        {people.filter((p) => !p.isLocal).map((p) => (
          <li key={p.identity}>
            {p.name}{p.handRaisedAt && " ✋"}{" "}
            {p.role === "attendee" && <button onClick={() => setRole(p.identity, "speaker")}>Bring on stage</button>}
            {p.role === "speaker" && <button onClick={() => setRole(p.identity, "attendee")}>Back to audience</button>}
          </li>
        ))}
      </ul>
      <button onClick={() => void room.moderate({ type: "createPoll", question: "How is it so far?", options: ["Great", "Fine", "Too long"], liveResults: true })}>
        Start a poll
      </button>
    </section>
  );
}

function Webinar() {
  const room = useRoom();
  const tiles = useTiles();
  const moderator = room.localParticipant?.permissions.canModerate;
  if (!room.info) return <p className="notice">Joining…</p>;
  const { stage, attendeeCount } = room.info;
  return (
    <div className="app">
      <main className="stage">
        {stage === "backstage" && !room.localParticipant?.permissions.canPublish
          ? <p className="notice">The webinar hasn't started yet.</p>
          : room.delivery === "hls"
          ? <LiveStream className="stream" controls />
          : tiles.map((t) => <Tile key={`${t.participant.identity}/${t.source}`} tile={t} />)}
      </main>
      <aside className="side">
        {room.state === "reconnecting" && <p className="notice">Reconnecting…</p>}
        <p>{stage === "live" ? "● Live" : "Backstage"} · {attendeeCount} watching</p>
        <HostControls />
        <Polls />
        <Questions />
        <Chat />
      </aside>
      <footer className="bar">
        <MediaButtons />
        {moderator && stage === "backstage" && <button className="on" onClick={() => void room.moderate({ type: "goLive" })}>Go live</button>}
        {moderator && <button className="danger" onClick={() => void room.moderate({ type: "end" })}>End for everyone</button>}
        <button onClick={() => room.disconnect()}>Leave</button>
      </footer>
    </div>
  );
}

start({ kind: "webinar", roles: ["attendee", "speaker", "host"], publishes: (r) => r !== "attendee", children: <Webinar /> });
