# @meetkit/server

Tokens, rooms, recordings and webhooks for [MeetKit](https://github.com/chocovish/meetkit), from your backend. Runs on
Node, Bun, Deno and edge runtimes, and has no dependencies.

```sh
npm install @meetkit/server
```

```ts
import { MeetKitServer } from "@meetkit/server";

const meetkit = new MeetKitServer("https://meet.example.com", { apiKey: "key", apiSecret: "secret" });

// Let someone join:
const token = await meetkit.createToken({ identity: "user_ann", name: "Ann", room: "standup" });

// Record:
const recordingId = await meetkit.startRecording("standup", { layout: { type: "speaker" } });
```

Never use it in browser code: it needs your API secret.

[Your first meeting](https://github.com/chocovish/meetkit/blob/main/docs/getting-started.md) · [Guide and reference](https://github.com/chocovish/meetkit/blob/main/docs/server-sdk.md)
