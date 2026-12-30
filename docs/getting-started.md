# Your first meeting

In about ten minutes you'll have your own video meeting: two browser windows that see and hear each other, with
mute buttons, screen sharing and chat. We use Next.js here because it has a frontend and a backend in one project.
[Other stacks](#not-using-nextjs) work the same way.

## How it fits together

```
 Browser                         Your backend                    MeetKit server
 @meetkit/react                  @meetkit/server                 (one container)
    │                                 │                                │
    │ 1. "I want to join room demo"   │                                │
    ├────────────────────────────────►│                                │
    │ 2. a signed token               │                                │
    │◄────────────────────────────────┤                                │
    │ 3. joins with the token; video and sound flow                    │
    ├─────────────────────────────────────────────────────────────────►│
    │                                 │ 4. webhooks: who came, who     │
    │                                 │    left, recording is ready    │
    │                                 │◄───────────────────────────────┤
```

**The token is the heart of it.** It says who someone is, which room they may enter and what they may do there.
Only your backend can make one, because only your backend knows the API secret. MeetKit has no user accounts and no
database: your app decides everything.

## 1. Start a MeetKit server

You need [Docker](https://docs.docker.com/get-started/get-docker/).

```sh
docker run --rm --name meetkit -p 7880:7880 -p 7881:7881 -p 7882:7882/udp -e MEETKIT_PUBLIC_IP=127.0.0.1 vishalghosh28/meetkit --dev
```

<http://localhost:7880/healthz> should say `ok`. `--dev` accepts the API key `devkey` with the secret `secret`. That
is fine on your own computer and nowhere else.

## 2. Make an app

```sh
npx create-next-app@latest my-meetings --typescript --app --no-src-dir --yes
cd my-meetings
npm install @meetkit/server @meetkit/client @meetkit/react
```

Tell it where MeetKit is:

```ini
# .env.local
NEXT_PUBLIC_MEETKIT_URL=http://localhost:7880
MEETKIT_API_KEY=devkey
MEETKIT_API_SECRET=secret
```

Only the address starts with `NEXT_PUBLIC_`, because browsers need it. The secret must never reach a browser.

## 3. Hand out tokens

```ts
// app/api/meetkit-token/route.ts
import { createToken } from "@meetkit/server";

export async function POST(request: Request) {
  const { room, name, identity } = await request.json();

  // In a real app, take the identity and name from your login session, not from the request.
  // And check here whether this person may enter this room.
  const token = await createToken(
    { apiKey: process.env.MEETKIT_API_KEY!, apiSecret: process.env.MEETKIT_API_SECRET! },
    { room, name, identity },
  );
  return Response.json({ token });
}
```

## 4. Build the meeting

```tsx
// app/meeting.tsx
"use client";

import {
  MeetKitRoom,
  StartAudioButton,
  useChat,
  useRoom,
  useTiles,
  VideoTrack,
  type TrackReference,
} from "@meetkit/react";
import { useState, type FormEvent } from "react";

/** Asks for a name, then shows the meeting. */
export function MeetingPage({ room }: { room: string }) {
  const [me, setMe] = useState<{ name: string; identity: string }>();
  const [notice, setNotice] = useState("");

  if (!me) {
    const join = (e: FormEvent<HTMLFormElement>) => {
      e.preventDefault();
      setNotice("");
      setMe({ name: String(new FormData(e.currentTarget).get("name")), identity: crypto.randomUUID() });
    };
    return (
      <form className="lobby" onSubmit={join}>
        <h1>Join “{room}”</h1>
        {notice && <p role="alert">{notice}</p>}
        <input name="name" placeholder="Your name" aria-label="Your name" required autoFocus />
        <button>Join</button>
      </form>
    );
  }

  const fetchToken = async () => {
    const response = await fetch("/api/meetkit-token", {
      method: "POST",
      body: JSON.stringify({ room, ...me }),
    });
    if (!response.ok) throw new Error("Could not get a token.");
    return (await response.json()).token as string;
  };

  return (
    <MeetKitRoom
      server={process.env.NEXT_PUBLIC_MEETKIT_URL!}
      token={fetchToken}
      camera
      microphone
      onError={(error) => setNotice(error.message)}
      onDisconnected={(_reason, message) => {
        setNotice(message);
        setMe(undefined);
      }}
    >
      {notice && <p role="alert">{notice}</p>}
      <Meeting />
    </MeetKitRoom>
  );
}

function Meeting() {
  const room = useRoom();
  const tiles = useTiles();
  const me = room.localParticipant;
  if (!me) return <p>Joining…</p>;

  return (
    <main className="meeting">
      <div className="tiles">
        {tiles.map((tile) => (
          <Tile key={tile.participant.identity + tile.source} tile={tile} />
        ))}
      </div>
      <Chat />
      <footer>
        <button onClick={() => me.setMicrophoneEnabled(!me.isMicrophoneOn)}>
          {me.isMicrophoneOn ? "Mute" : "Unmute"}
        </button>
        <button onClick={() => me.setCameraEnabled(!me.isCameraOn)}>
          {me.isCameraOn ? "Stop camera" : "Start camera"}
        </button>
        <button onClick={() => me.setScreenShareEnabled(!me.isScreenShareOn).catch(() => {})}>
          {me.isScreenShareOn ? "Stop sharing" : "Share screen"}
        </button>
        <StartAudioButton />
        <button onClick={() => room.disconnect()}>Leave</button>
      </footer>
    </main>
  );
}

function Tile({ tile: { participant, source, track } }: { tile: TrackReference }) {
  return (
    <figure className={participant.isSpeaking ? "tile speaking" : "tile"}>
      {track && !track.muted ? (
        <VideoTrack track={track} style={{ objectFit: source === "screenShare" ? "contain" : "cover" }} />
      ) : (
        <span className="initial">{participant.name.slice(0, 1)}</span>
      )}
      <figcaption>
        {participant.name} {!participant.isMicrophoneOn && "🔇"}
      </figcaption>
    </figure>
  );
}

function Chat() {
  const { messages, send } = useChat();
  const submit = async (e: FormEvent<HTMLFormElement>) => {
    e.preventDefault();
    const form = e.currentTarget;
    await send(String(new FormData(form).get("text")));
    form.reset();
  };
  return (
    <aside>
      {messages.map((m) => (
        <p key={m.id}><b>{m.fromName}</b> {m.text}</p>
      ))}
      <form onSubmit={submit}>
        <input name="text" placeholder="Say something" aria-label="Message" required />
      </form>
    </aside>
  );
}
```

```tsx
// app/page.tsx
import { MeetingPage } from "./meeting";
import "./meeting.css";

export default function Home() {
  return <MeetingPage room="demo" />;
}
```

A little style. The one thing that matters is that tiles have a size, because MeetKit sends each video in the size
its element has:

```css
/* app/meeting.css */
.lobby { max-width: 20rem; margin: 20vh auto; display: grid; gap: 1rem; }
.meeting { height: 100dvh; display: grid; grid-template: 1fr auto / 1fr 16rem; gap: 0.5rem; padding: 0.5rem; }
.meeting aside { overflow: auto; }
.meeting footer { grid-column: 1 / -1; display: flex; gap: 0.5rem; justify-content: center; }
.tiles { display: grid; gap: 0.5rem; min-height: 0; grid-template-columns: repeat(auto-fit, minmax(18rem, 1fr)); grid-auto-rows: minmax(0, 1fr); }
.tile { position: relative; margin: 0; min-height: 0; border-radius: 0.75rem; overflow: hidden; background: #1c232b; color: white; display: grid; place-items: center; outline: 3px solid transparent; }
.tile.speaking { outline-color: #37c28a; }
.tile video { position: absolute; inset: 0; width: 100%; height: 100%; }
.tile figcaption { position: absolute; left: 0.5rem; bottom: 0.5rem; }
.initial { font-size: 3rem; }
.lobby input, .meeting input { width: 100%; padding: 0.5rem 0.75rem; border: 1px solid #8886; border-radius: 0.5rem; }
.lobby button, .meeting button { padding: 0.5rem 1rem; border-radius: 0.5rem; background: #2b6cb0; color: white; cursor: pointer; }
```

## 5. Try it

```sh
npm run dev
```

Open <http://localhost:3000> in two windows and join in both. You should see yourself twice. Try muting, sharing your
screen and writing in the chat. Make a window small and MeetKit sends it smaller video. Switch to another tab and it
sends none: nobody pays for pictures that nobody sees.

> **From another device?** Browsers only allow cameras on `https://` pages and on `localhost`. To try it on your phone,
> put both your app and MeetKit [behind HTTPS](deployment.md).

## Where to go from here

| I want to… | |
|---|---|
| let only signed-in people join, with hosts and guests | [Tokens and roles](server-sdk.md#let-people-join) |
| record meetings | [Recording](recording.md) |
| know when someone joins or a recording is ready | [Webhooks](server-sdk.md#webhooks) |
| add a lobby with a camera preview, a people list or a device menu | [React recipes](react-sdk.md#recipes) |
| run a webinar for hundreds of viewers | [Webinars](webinars.md) |
| put it online | [Deployment](deployment.md) |
| have my AI coding assistant do it | [The MeetKit skill](../skills/README.md) |

## Not using Next.js?

The same three parts, in any stack:

1. **A server route that answers with a token.** With Express:

   ```ts
   import { createToken } from "@meetkit/server";
   import express from "express";

   const app = express();
   app.use(express.json());
   app.post("/api/meetkit-token", async (req, res) => {
     const { room, name, identity } = req.body;
     const token = await createToken(
       { apiKey: process.env.MEETKIT_API_KEY!, apiSecret: process.env.MEETKIT_API_SECRET! },
       { room, name, identity },
     );
     res.json({ token });
   });
   app.listen(3001);
   ```

   Not JavaScript? A token is an ordinary JWT, so [any language](api.md#tokens) can make one.
2. **A page that joins.** The React code above works in Vite, Remix or anything else with React 18 or newer. Leave out
   `"use client"` and read the address the way your tool does it, such as `import.meta.env.VITE_MEETKIT_URL`. For
   Vue, Svelte or no framework at all, use the [client SDK](client-sdk.md).
3. **The MeetKit server,** started exactly as in step 1.
