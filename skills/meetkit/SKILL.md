---
name: meetkit
description: Add video calls, meetings, webinars, screen sharing, in-call chat or call recording to an app with MeetKit (@meetkit/server, @meetkit/client, @meetkit/react). Use when the user wants to build, change or debug anything with MeetKit, including join tokens, meeting pages, waiting rooms, recording to S3, recording webhooks, webinars and polls, or people who can't see or hear each other.
license: MIT OR Apache-2.0
---

# Adding MeetKit to an app

MeetKit is a self-hosted server for meetings, webinars and recording, with three npm packages:

| Package | Runs in | For |
|---|---|---|
| `@meetkit/server` | the backend only | Signing join tokens, creating rooms, recording, webhooks |
| `@meetkit/client` | the browser | The `Room`, in any framework |
| `@meetkit/react` | the browser | Hooks and unstyled elements around that `Room` |

The flow never changes: the browser asks **the app's own backend** for a token, the backend checks who is asking and
signs one, the browser joins the MeetKit server with it. MeetKit has no accounts and no database.

## How to work

### 1. Look at the app first

Find out, from the code and not by asking:

- framework, router, package manager, TypeScript or not, how styles are done
- **where the logged-in user comes from on the server.** That gives `identity` and `name`.
- what a meeting belongs to (a project, a booking, a class) and how the app decides who may see that. The same check
  decides who gets a token.
- how the app reads its settings, and where environment variables are documented

Ask only what the code can't tell and what changes the result, usually just: who is the host? If there is an owner or
creator, assume that person and say so.

### 2. Have a server

For development, if `http://localhost:7880/healthz` doesn't answer `ok`:

```sh
docker run -d --name meetkit -p 7880:7880 -p 7881:7881 -p 7882:7882/udp -e MEETKIT_PUBLIC_IP=127.0.0.1 vishalghosh28/meetkit --dev
```

It accepts the key `devkey` with the secret `secret`. That is for development only: never use them in production settings.

### 3. Install and configure

Install `@meetkit/server` for the backend, and `@meetkit/react` with `@meetkit/client` (or only the client) for the
frontend. All three must have the same version.

| Setting | For | |
|---|---|---|
| `NEXT_PUBLIC_MEETKIT_URL`, `VITE_MEETKIT_URL` or similar | the browser | The MeetKit server's address |
| `MEETKIT_URL` | the backend | The same address. Only to create rooms, record or moderate |
| `MEETKIT_API_KEY`, `MEETKIT_API_SECRET` | the backend only | |
| `PUBLIC_URL` | the backend | The app's own address **as the MeetKit server reaches it**. Only for webhooks |
| `S3_…` | the backend | Only if recordings should go to the app's own bucket |

Follow the app's naming, and add them to its example env file without real values. Vite reads `.env` from the folder of
its config, so if that isn't where the app's `.env` is, set `envDir`.

### 4. Write the token route, then the meeting page

- **React:** [references/react.md](references/react.md) has a token route for Next.js and Express, and a complete meeting
  page to adapt.
- **Vue, Svelte, plain JavaScript:** [references/client.md](references/client.md)

Match the app's own components and styles. The code there is a start, not the finished look.

### 5. Add what was asked for

- Recording, S3, webhooks, progress, crashes: [references/recording.md](references/recording.md)
- Webinars, questions, polls, streams for big audiences: [references/webinars.md](references/webinars.md)
- A waiting room: [references/react.md](references/react.md#room-settings-and-the-waiting-room)
- Muting, removing, asking to unmute: [references/react.md](references/react.md#hosts)
- Chat: [references/react.md](references/react.md#chat)

### 6. Check that it works

1. Type-check and build.
2. Ask the token route for a token, once as someone who may join and once as someone who may not.
3. Join in two browser windows, as two different users. With browser tools, start Chrome with
   `--use-fake-device-for-media-stream --use-fake-ui-for-media-stream --disable-gpu`. Without the last one the fake camera
   can stop after one picture. Each window must show two videos that move.
4. Leave, and see that the page goes somewhere sensible.

If something doesn't work: [references/troubleshooting.md](references/troubleshooting.md). Say what you checked and what
you couldn't.

## Rules

**Security**

- `@meetkit/server` and the API secret never reach browser code. No `NEXT_PUBLIC_` or `VITE_` in front of the secret.
- Take `identity` and `name` from the session on the server, never from the request. Whoever can choose their identity can
  be anybody.
- Decide `role` and `roomRecord` on the server. Refuse the token if the person may not join. That is the only door.
- If the room has a waiting room or other settings, create it on each token request and pass `ttl: 60`. An old token could
  otherwise open the room again without them.
- Use an id that nobody can guess, such as the meeting's database id, as the room's name.
- Always verify webhooks with `receiveWebhook` and the **unparsed** body.

**Things that go wrong easily**

- `identity` must be the same each time one person joins. A random one on every fetch makes them a stranger after a
  reconnect. Two tabs with the same identity throw each other out, which is intended.
- Pass a **function** as `token`, so that long calls can get a new one.
- Videos need a size from CSS. MeetKit sends video that fits the element, and none to an element without a height.
- Show an avatar while `!track || track.muted`. A camera that is off still has a track.
- Don't add `<audio>` elements. Sound plays by itself. Do put `<StartAudioButton />` on the page, or `startAudio()` behind a
  button, for browsers that want a click first.
- Start screen sharing directly in a click handler.
- `useRoomValue(select)` must not create a new array or object, or React loops for ever. Select strings, numbers,
  booleans, or something the room keeps, such as `room.chat`.
- Participants are objects that change in place, so `React.memo` on a `participant` prop makes tiles go stale.
- In Next.js, everything that uses the hooks needs `"use client"`.
- `mute` without `source` turns off the camera too. Say `source: "microphone"`.
- When joining fails, only `onError` fires, not `onDisconnected`. Show a way back in both cases.
- Even a host needs the grant `roomRecord` to record from the browser.
- The video isn't ready when a recording stops. Wait for the webhook `recording_ended`.

**Don't guess names.** The types are the documentation of the installed version, with comments:
`node_modules/@meetkit/server/dist/index.d.ts`, `node_modules/@meetkit/react/dist/index.d.ts`,
`node_modules/@meetkit/client/dist/room.d.ts`, and `protocol.gen.d.ts` in the client for every setting, action and event.
If something from this skill isn't in there, the installed version is older: this skill describes 0.2.

It isn't LiveKit, Twilio or Daily, though some names look alike. Don't mix them up.

## More

Full documentation: <https://github.com/chocovish/meetkit/tree/main/docs>. MeetKit has no mobile SDKs, phone dial-in,
RTMP or end-to-end encryption. If the user needs one of these, say so before you build.
