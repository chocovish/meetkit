# When it doesn't work

Look in this order: the browser's console, `room.state`, the answer of the token route, `docker logs meetkit`.

## Can't join

| What you see | Usual reason |
|---|---|
| "The access token is invalid or has expired." | The key or secret isn't the server's. The token has no `room`. A clock is wrong. |
| Nothing happens at all | `token` is `undefined`, so `<MeetKitRoom>` waits. |
| The WebSocket fails | Wrong address, or an `https://` page with an `http://` MeetKit address: browsers forbid that. `localhost` is the exception. |
| It stays at "waiting" | The room has a waiting room, and no host admits. |
| "You joined from another window or device." | Two tabs with the same `identity`. For testing, log in as two users. |
| People land in different rooms | Different `room` names, or several MeetKit servers behind one address. A room lives on one server. |

## Joined, but no picture or sound

| What you see | Usual reason |
|---|---|
| Nobody sees anybody, but chat works | Media doesn't get through. Ports 7882/udp and 7881/tcp must be reachable, and `MEETKIT_PUBLIC_IP` must be the address that browsers can reach: `127.0.0.1` on your own computer, the server's public address elsewhere. |
| Videos are missing only in an automated browser | Chrome's fake camera can stop after one picture. Add `--disable-gpu`. |
| Muting someone also turns off their camera | `mute` without `source` means everything. |
| One video stays black | Its element has no height. Or `track.muted` is true, and an avatar should be shown. |
| Videos vanish when scrolled away | Intended. They come back. With `mediaStreamTrack` and no element, use `adaptiveStream: false` or `track.setPreferredSize`. |
| No sound | The browser wants a click: `room.audioBlocked` is true. Show `<StartAudioButton />`. |
| "Permission to use the camera was denied." | The person or the system refused. Also, cameras only work on HTTPS and `localhost`, not on `http://192.168.…`. |
| The camera is in use | Another app or tab has it. On Windows, two different browsers can't share one. |
| Works at home, not in an office | Its network blocks UDP and unusual ports. See `checkNetwork` and TURN in the deployment docs. |

`await room.connectionInfo()` shows whether media flows, and over UDP, TCP or a relay. `sending` or `receiving` without a value
means that there is no connection.

## Recording

| What you see | Usual reason |
|---|---|
| "you may not do that" | The token has no `roomRecord`. Hosts need it too. |
| "only your backend can set the storage, paths and webhookUrl" | The browser sent them. Start the recording from the backend. |
| The recording ended, but there is no file | It is still being made. Wait for `recording_ended`, or look at `getStatus()`. |
| No webhook arrives | The address isn't reachable **from the MeetKit server**: in Docker, `localhost` is the container. Or a login middleware answers with a redirect. The MeetKit log says what happened. |
| "The webhook body does not match its signature" | Something parsed the body first. Use the raw text. |
| Recording again replaced the first video | A fixed `path`. Add `{id}` or `{time}`. |
| 404 for `startRecording` | The room doesn't exist: nobody has joined and the backend hasn't created it. |
| The video shows an empty room | It was started before anyone had joined. |
| The waiting room is skipped | The room existed without the setting. Call `createRoom` on each token request, and use a `ttl` of 60 seconds. |

## React

| What you see | Usual reason |
|---|---|
| "Maximum update depth exceeded" | `useRoomValue` returns a new array or object each time. |
| A tile doesn't update | `React.memo` with a `participant` prop. |
| "Use this inside <MeetKitRoom>" | The component is outside. |
| It leaves and joins again and again | The component is recreated, for example by a changing `key`, or because it's defined inside another component. |

## Before going online

HTTPS for the app and for MeetKit's port 7880, real keys (`openssl rand -hex 32` for the secret), ports 7881/tcp and
7882/udp open, `MEETKIT_PUBLIC_IP` set, and a volume or S3 for recordings:
<https://github.com/chocovish/meetkit/blob/main/docs/deployment.md>
