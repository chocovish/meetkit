import { checkNetwork, LocalTrack, type Participant, type TrackSource, type Transport } from "@meetkit/client";
import {
  MeetKitRoom,
  StartAudioButton,
  useChat,
  useRoom,
  useRoomContext,
  VideoTrack,
  type TrackReference,
} from "@meetkit/react";
import { StrictMode, useState, type FormEvent, type ReactNode } from "react";
import { createRoot } from "react-dom/client";
import "./style.css";

const query = new URLSearchParams(location.search);
const server = query.get("server") ?? import.meta.env.VITE_MEETKIT_URL ?? "http://localhost:7880";

async function fetchToken(kind: string, room: string, name: string, role: string): Promise<string> {
  const identity = query.get("identity") ?? "";
  const response = await fetch(`/api/token?${new URLSearchParams({ kind, room, name, role, identity })}`);
  return ((await response.json()) as { token: string }).token;
}

interface AppProps {
  kind?: "meeting" | "webinar";
  roles: string[];
  /** Turn on the camera and microphone on joining. */
  publishes: (role: string) => boolean;
  children: ReactNode;
}

/** The join form, then the room. `?name=…&room=…&role=…` skips the form. */
export function start({ kind = "meeting", roles, publishes, children }: AppProps) {
  function App() {
    const preset = query.get("name");
    const [who, setWho] = useState(
      preset ? { name: preset, room: query.get("room") ?? "demo", role: query.get("role") ?? roles[0]! } : undefined,
    );
    const [notice, setNotice] = useState("");

    if (!who) {
      const submit = (e: FormEvent<HTMLFormElement>) => {
        e.preventDefault();
        const form = new FormData(e.currentTarget);
        const read = (k: string) => String(form.get(k));
        setNotice("");
        setWho({ name: read("name"), room: read("room"), role: read("role") });
      };
      return (
        <form className="join" onSubmit={submit}>
          {notice && <p role="alert" className="notice">{notice}</p>}
          <label>Your name <input name="name" required autoFocus /></label>
          <label>Room <input name="room" required defaultValue="demo" /></label>
          <label>
            Role <select name="role">{roles.map((r) => <option key={r}>{r}</option>)}</select>
          </label>
          <button>Join</button>
        </form>
      );
    }
    const media = publishes(who.role) && query.get("media") !== "off";
    return (
      <MeetKitRoom
        server={server}
        options={{
          transport: (query.get("transport") ?? "auto") as Transport,
          delivery: (query.get("delivery") ?? "auto") as "auto" | "hls",
        }}
        token={() => fetchToken(kind, who.room, who.name, who.role)}
        camera={media}
        microphone={media}
        onError={(e) => setNotice(e.message)}
        onDisconnected={(_reason, message) => {
          setNotice(message);
          setWho(undefined);
        }}
      >
        <Debug />
        {notice && <p role="alert" className="notice">{notice}</p>}
        {children}
      </MeetKitRoom>
    );
  }
  createRoot(document.getElementById("root")!).render(<StrictMode><App /></StrictMode>);
}

/** Puts the room on `window`, to look around in the browser's console. */
function Debug() {
  Object.assign(window, { room: useRoomContext(), checkNetwork, LocalTrack });
  return null;
}

export function Tile({ tile }: { tile: TrackReference }) {
  const { participant: p, track, source } = tile;
  const screen = source === "screenShare";
  const visible = track && !track.muted;
  return (
    <div className={`tile ${screen ? "screen" : ""} ${p.isSpeaking && !screen ? "speaking" : ""}`}
      data-identity={p.identity} data-source={source}>
      {visible ? <VideoTrack track={track} /> : <div className="avatar">{p.name.slice(0, 1)}</div>}
      <span className="label">
        {p.name}{p.isLocal && " (you)"}{screen && " · screen"}
        {!screen && !p.isMicrophoneOn && " 🔇"}{p.handRaisedAt && " ✋"}
      </span>
    </div>
  );
}

export function Toggle(props: { on: boolean; onClick: () => unknown; children: ReactNode }) {
  const [problem, setProblem] = useState("");
  const click = async () => {
    setProblem("");
    try {
      await props.onClick();
    } catch (e) {
      setProblem((e as Error).message);
    }
  };
  return (
    <button className={props.on ? "on" : ""} aria-pressed={props.on} title={problem} onClick={click}>
      {props.children}{problem && " ⚠"}
    </button>
  );
}

export function MediaButtons() {
  const { localParticipant: me } = useRoom();
  if (!me) return null;
  const may = (s: TrackSource) => me.permissions.canPublish && me.permissions.canPublishSources.includes(s);
  return (
    <>
      {may("microphone") && <Toggle on={me.isMicrophoneOn} onClick={() => me.setMicrophoneEnabled(!me.isMicrophoneOn)}>Microphone</Toggle>}
      {may("camera") && <Toggle on={me.isCameraOn} onClick={() => me.setCameraEnabled(!me.isCameraOn)}>Camera</Toggle>}
      {may("screenShare") && <Toggle on={me.isScreenShareOn} onClick={() => me.setScreenShareEnabled(!me.isScreenShareOn, { audio: true })}>Share screen</Toggle>}
      <Toggle on={Boolean(me.handRaisedAt)} onClick={() => me.setHandRaised(!me.handRaisedAt)}>Raise hand</Toggle>
      <StartAudioButton className="on" />
    </>
  );
}

export function Chat() {
  const { messages, send } = useChat();
  const submit = (e: FormEvent<HTMLFormElement>) => {
    e.preventDefault();
    const form = e.currentTarget;
    void send(String(new FormData(form).get("text"))).then(() => form.reset(), (e: Error) => alert(e.message));
  };
  return (
    <section>
      <h3>Chat</h3>
      <ul>{messages.map((m) => <li key={m.id}><b>{m.fromName}:</b> {m.text}</li>)}</ul>
      <form onSubmit={submit}><input name="text" aria-label="Message" placeholder="Message" required /></form>
    </section>
  );
}

export function PersonActions({ person }: { person: Participant }) {
  const room = useRoom();
  if (!room.localParticipant?.permissions.canModerate || person.isLocal) return null;
  const { identity } = person;
  return (
    <>
      {" "}<button onClick={() => void room.moderate({ type: "mute", identity })}>Mute</button>
      {" "}<button onClick={() => void room.moderate({ type: "remove", identity })}>Remove</button>
    </>
  );
}
