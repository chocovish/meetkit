# Scaling

**Start with one server.** It's enough for longer than you may think, and nothing in your app has to change when you add
to it later. This page says what fills up first and what helps then.

| You notice | Do this |
|---|---|
| Many meetings at the same time, CPU or network is full | [A bigger server](#a-bigger-server), then [several](#several-call-servers) |
| Finished videos take long, or calls suffer while they are made | [Separate recorders](#many-recordings) |
| A webinar with more than about 100 viewers | [A stream](#a-big-audience) |
| One meeting with more than about 12 cameras on | [Fewer or smaller videos](#a-big-meeting) |

## What fills up first

**The network,** nearly always. A server receives each video once and sends it to everyone who watches. So count what it
sends:

```
videos sent  =  cameras × (people − 1)        4 people:    4 × 3   =    12
                                             12 people:   12 × 11  =   132
                                              1 speaker, 100 viewers:  100
```

At full 720p a video takes up to 1.7 Mbit/s, so 1 Gbit/s carries about 600 of them. That is some 50 meetings of four.
Small tiles take a third of it or less.

**Then the CPU of a single room.** Each room runs on one CPU core, so more cores mean more rooms but not bigger ones. We
measured one room in Docker on an AMD Ryzen 5 9600X, with cameras in constant movement and everyone watching everyone:

| In one room | Videos sent | CPU cores | What people get |
|---|---|---|---|
| 6 people with cameras | 30 | 0.3 | everything |
| 12 people with cameras | 132 | 0.9 | everything |
| 20 people with cameras | 380 | 1.2 | all videos, but less sharp |
| 30 people with cameras | 870 | 1.2 | many videos pause |
| 1 camera, 100 viewers | 100 | 1.0 | everything |
| 1 camera, 200 viewers | 200 | 1.2 | less sharp, now and then a missing picture |
| 1 camera, 300 viewers | 300 | 1.2 | joining takes up to 40 seconds, video stutters |

**About 100 to 130 videos per room are fine.** Beyond that MeetKit first sends smaller videos, then fewer, and keeps the
sound going. Your numbers depend on your CPU, so [measure](../bench/run.sh) before a big event.

## A bigger server

More cores carry more rooms. MeetKit uses up to 8 for media, and `MEETKIT_WORKERS` changes that. By CPU alone, a core does
about six meetings of four. Check that the network keeps up.

## A big meeting

The browser only asks for videos it shows, in the size it shows them. So the best thing is also the simplest: **don't show
everyone at once.**

- Show those who talk, for example 9 tiles, and let people scroll to the others. Tiles out of view cost nothing.
- Let people join with their camera off if there are many.
- If most only listen, make it a [webinar](webinars.md) and bring people on stage when they have something to say.

## A big audience

With `hls`, viewers above `hlsAfter` get a stream, about 3 seconds behind. The server makes it once, for any number of
viewers, with half a CPU core:

```ts
await meetkit.createRoom("launch", {
  kind: "webinar",
  hls: { layout: { type: "presentation" }, width: 1280, height: 720, file: false },
  hlsAfter: 100,
});
```

**Put a CDN in front of `/hls`** and set `MEETKIT_HLS_URL` to its address. Then the CDN sends the video, and your server
hardly notices whether a thousand people watch or ten thousand. What stays with the server is one WebSocket for each
viewer, for chat, questions and polls. We haven't tested how many of those one server takes. [More](webinars.md#big-audiences)

## Many recordings

Recording costs next to nothing during the call. Making the video afterwards takes two cores for a sixth of its length.

1. **Let it queue.** By default a server makes one video at a time, so calls keep their CPU.
2. **Let others do it.** With Redis and S3, add as many [recorders](separate-recorders.md) as you like, at any time:

```sh
docker compose up -d --scale recorder=5
```

Add one when `meetkit_jobs_waiting` stays above zero for longer than people like to wait.

## Several call servers

**A room lives on one server.** Servers don't share rooms, so two people who should meet must be sent to the same one. Your
backend decides which:

```
                            ┌─────────────────────────────┐
             "Join, please" │        Your backend         │
 Ann, Bob ─────────────────►│  meeting 42 is on server B  │
    │                       └─────────────────────────────┘
    │   token + address of B
    │                       ┌────────────┐ ┌────────────┐
    └──────────────────────►│  server B  │ │  server A  │──► other meetings
                            └─────┬──────┘ └─────┬──────┘
                                  └───► Redis ◄──┘
                                          │ videos to make
                                  recorder, recorder, …
```

Give every server its own address, such as `a.meet.example.com` and `b.meet.example.com`, with its own ports. **Don't put
them behind one load balancer,** which would send Ann to one server and Bob to the other. All get the same `MEETKIT_KEYS`,
and the same Redis and S3 if you use [separate recorders](separate-recorders.md).

**1. Pick a server once per meeting, and remember it:**

```ts
// lib/servers.ts
import { MeetKitServer } from "@meetkit/server";
import { db } from "@/lib/app"; // yours

const credentials = { apiKey: process.env.MEETKIT_API_KEY!, apiSecret: process.env.MEETKIT_API_SECRET! };

// MEETKIT_URLS=https://a.meet.example.com,https://b.meet.example.com
const servers = process.env.MEETKIT_URLS!.split(",");

export const meetkitAt = (url: string) => new MeetKitServer(url, credentials);

/** The server with the fewest people. One that doesn't answer isn't picked. */
async function quietest(): Promise<string> {
  const loads = await Promise.all(
    servers.map(async (url) => {
      try {
        const { calls } = await meetkitAt(url).getStatus();
        return { url, people: calls.reduce((sum, room) => sum + room.participantCount, 0) };
      } catch {
        return { url, people: Infinity };
      }
    }),
  );
  const best = loads.reduce((a, b) => (b.people < a.people ? b : a));
  if (best.people === Infinity) throw new Error("No MeetKit server answers.");
  return best.url;
}

/** Where a meeting takes place. */
export async function serverOf(meetingId: string): Promise<string> {
  const known: string | undefined = await db.meetings.getServer(meetingId);
  // Two people may come at the same moment. The first one's choice must win:
  // UPDATE meetings SET server = $2 WHERE id = $1 AND server IS NULL, then read it again.
  return known ?? db.meetings.setServerOnce(meetingId, await quietest());
}
```

**2. Tell the browser where to go,** together with the token:

```ts
// app/api/meetings/[id]/join/route.ts
import { meetkitAt, serverOf } from "@/lib/servers";
import { getUser } from "@/lib/app"; // yours

export async function POST(request: Request, { params }: { params: Promise<{ id: string }> }) {
  const { id } = await params;
  const user = await getUser(request); // and check here whether they may join
  const server = await serverOf(id);
  const token = await meetkitAt(server).createToken({ identity: user.id, name: user.name, room: id });
  return Response.json({ server, token });
}
```

```tsx
import { MeetKitRoom } from "@meetkit/react";
import { useEffect, useState } from "react";

export function Join({ id }: { id: string }) {
  const [server, setServer] = useState<string>();
  const join = async (): Promise<{ server: string; token: string }> =>
    (await fetch(`/api/meetings/${id}/join`, { method: "POST" })).json();

  useEffect(() => void join().then((answer) => setServer(answer.server)), [id]);

  if (!server) return <p>One moment…</p>;
  return (
    <MeetKitRoom server={server} token={async () => (await join()).token} camera microphone>
      <Meeting />
    </MeetKitRoom>
  );
}
```

**3. Ask the right server** for everything about a meeting: `meetkitAt(await serverOf(id)).startRecording(id)`. Webhooks
from all servers can go to the same address, and tell you the room.

### Adding, updating and losing one

- **Add:** put its address in `MEETKIT_URLS`. New meetings go there, running ones stay.
- **Update or remove:** take its address out of the list, wait until its `getStatus().calls` is empty, then stop it.
  Nobody notices. Forget the server of a meeting when it ends (webhook `room_finished`), so that the next one can take
  place elsewhere.
- **If one breaks,** its meetings are interrupted. People reconnect by themselves if it comes back within 90 seconds. If it
  doesn't, clear the server of those meetings and let people join again.
- `getStatus()` lists the `calls` of the server you ask. `queued` and `composing` cover all that share a Redis.

## Watch these

| | From | Means |
|---|---|---|
| CPU of the busiest core | your host | At 100 %, one room is too big. The average hides that. |
| Traffic out | your host, or `meetkit_sent_bytes_total` | Near the limit, everyone's video gets worse. |
| `meetkit_jobs_waiting` | [`/metrics`](configuration.md#watching-over-it) | Time for another recorder. |
| `calls`, `participantCount` | [`getStatus()`](server-sdk.md#what-is-the-server-doing) | How full each server is. |

## What doesn't scale

One room can't be spread over several servers. For conversations with hundreds of people on camera at once, MeetKit is the
wrong tool. For a stage and a big audience, use a [stream](#a-big-audience).
