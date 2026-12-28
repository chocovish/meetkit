import { useParticipants, useRoom, useTiles } from "@meetkit/react";
import { Chat, MediaButtons, PersonActions, start, Tile, Toggle } from "./common.js";

function RecordButton() {
  const room = useRoom();
  if (!room.localParticipant?.permissions.canRecord) return null;
  const active = room.recordings.find((r) => ["starting", "active", "paused"].includes(r.status));
  const toggle = () =>
    active
      ? room.moderate({ type: "stopRecording", recordingId: active.id })
      : room.moderate({ type: "startRecording", options: { layout: { type: "speaker" } } });
  return <Toggle on={Boolean(active)} onClick={toggle}>{active ? "Stop recording" : "Record"}</Toggle>;
}

function Meeting() {
  const room = useRoom();
  const tiles = useTiles();
  const people = useParticipants();
  if (room.state === "waiting") return <p className="notice">Waiting for the host to let you in…</p>;
  if (room.state === "connecting") return <p className="notice">Joining…</p>;
  return (
    <div className="app">
      <main className="stage">
        {tiles.map((t) => <Tile key={`${t.participant.identity}/${t.source}`} tile={t} />)}
      </main>
      <aside className="side">
        {room.state === "reconnecting" && <p className="notice">Reconnecting…</p>}
        {room.info?.recording && <p>● Recording</p>}
        <h3>People ({people.length})</h3>
        <ul>{people.map((p) => <li key={p.identity}>{p.name}<PersonActions person={p} /></li>)}</ul>
        {room.waiting.map((w) => (
          <p key={w.identity}>
            {w.name} is waiting{" "}
            <button onClick={() => void room.moderate({ type: "admit", identity: w.identity })}>Admit</button>
          </p>
        ))}
        <Chat />
      </aside>
      <footer className="bar">
        <MediaButtons />
        <RecordButton />
        <button className="danger" onClick={() => room.disconnect()}>Leave</button>
      </footer>
    </div>
  );
}

start({ roles: ["speaker", "host"], publishes: () => true, children: <Meeting /> });
