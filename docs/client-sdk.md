# Client SDK

`@meetkit/client` is what runs in the browser. It works with any framework, or none. If you use React, start with
the [React SDK](react-sdk.md) and come back here for what a room can do: it's the same `Room` underneath.

```sh
npm install @meetkit/client
```

**On this page:** [A meeting in 40 lines](#a-meeting-in-40-lines) · [The room](#the-room) ·
[Your camera and microphone](#your-camera-microphone-and-screen) · [Showing people](#showing-people) ·
[Devices](#devices-and-previews) · [Chat and more](#chat-reactions-and-raised-hands) ·
[Your own messages](#your-own-messages) · [Hosting](#hosting) · [Recording](#recording) ·
[Webinars](#webinars) · [Bad networks](#bad-networks) · [Errors](#errors) · [Reference](#reference)

## A meeting in 40 lines

No framework, no build magic. `token` comes from [your backend](server-sdk.md#let-people-join).

```ts
import { Room } from "@meetkit/client";

const room = new Room();
const stage = document.querySelector("#stage")!;

// 1. Show others. Listen before you connect, so that you don't miss those who are there already.
room.on("trackAdded", (track, participant) => {
  if (track.kind !== "video") return; // sound plays by itself
  const video = track.attach();
  video.title = participant.name;
  stage.append(video);
});
room.on("trackRemoved", (track) => {
  for (const element of track.elements) element.remove();
});

// 2. Join.
await room.connect("https://meet.example.com", async () => {
  const response = await fetch("/api/meetkit-token", {
    method: "POST",
    body: JSON.stringify({ room: "standup" }),
  });
  return (await response.json()).token;
});

// 3. Turn on your own camera and microphone.
const me = room.localParticipant!;
await me.setMicrophoneEnabled(true);
await me.setCameraEnabled(true);
stage.prepend(me.camera!.attach());

// 4. Browsers sometimes want a click before they play sound.
const soundButton = document.querySelector<HTMLButtonElement>("#sound")!;
soundButton.hidden = !room.audioBlocked;
room.on("audioBlockedChanged", (blocked) => (soundButton.hidden = !blocked));
soundButton.onclick = () => room.startAudio();

document.querySelector<HTMLButtonElement>("#leave")!.onclick = () => room.disconnect();
```

```css
#stage video { width: 320px; height: 180px; object-fit: cover; }
```

## The room

```ts
import { Room } from "@meetkit/client";

const room = new Room({ adaptiveStream: true });
```

| Option | Default | |
|---|---|---|
| `adaptiveStream` | `true` | Receive each video only while it's visible, in the size of its element. |
| `playAudio` | `true` | Play everyone's voice. Turn it off to do your own audio processing. |
| `delivery` | `"auto"` | For webinar viewers: `"hls"` starts with the stream. |
| `transport` | `"auto"` | `"udp"`, `"tcp"` or `"relay"` force one way, to test networks. |

**Pass a function as the token, not a string.** When the room has to join again after a long interruption, it then
fetches a new one. A string may have expired by that time, which ends the call.
Make sure that it always returns a token with the same `identity`, or the person comes back as somebody else.

`room.state` says where you are:

```
disconnected ──► connecting ──► connected ◄──► reconnecting
                     │              ▲
                     └──► waiting ──┘      (in the waiting room)
```

`connect` finishes once you are in. With a waiting room that can take minutes, so show something while the state is
`waiting`.

### One event to redraw everything

There are events for all kinds of things, but for drawing you need only one. `changed` fires once after any batch of
changes:

```ts
room.on("changed", () => {
  document.title = `${room.name} (${room.allParticipants.length})`;
  // Read whatever you need from `room` and draw it.
});
```

`on` returns a function that stops listening. `once` listens a single time.

## Your camera, microphone and screen

```ts
const me = room.localParticipant!; // set once you've joined

await me.setMicrophoneEnabled(!me.isMicrophoneOn);
await me.setCameraEnabled(true, { facingMode: "environment" }); // a phone's back camera
await me.setCameraEnabled(false); // the camera's light goes out

shareButton.onclick = () => me.setScreenShareEnabled(true, { audio: true, content: "motion" });
```

- **Screen sharing must start in a click handler,** or the browser refuses. If the person closes the picker, you get a
  `DeviceError` with the kind `cancelled`, which is nothing to complain about.
- `content: "text"`, the default, keeps slides and code sharp. `"motion"` keeps video smooth.
- For music, switch off what was made for voices:
  `setMicrophoneEnabled(true, { echoCancellation: false, noiseSuppression: false, autoGainControl: false })`.
- What someone may turn on is in `me.permissions.canPublishSources`. Hide the other buttons.

**A blurred background or other effects:** process the camera yourself, for example on a canvas, then swap the result
in.

```ts
const camera = room.localParticipant!.camera!;
const canvas = document.querySelector("canvas")!;
drawEffects(camera.mediaStreamTrack!.clone(), canvas); // yours
await camera.replaceMedia(canvas.captureStream(30).getVideoTracks()[0]!);
```

## Showing people

`room.allParticipants` has you first, then everyone in the order they came.

```ts
for (const p of room.allParticipants) {
  console.log(
    p.name,
    p.role, // attendee, speaker, cohost or host
    p.isLocal ? "(you)" : "",
    p.isMicrophoneOn ? "" : "muted",
    p.isSpeaking ? "is talking" : "",
    p.handRaisedAt ? "✋" : "",
    p.connectionQuality, // excellent, good, poor or lost
  );
  p.camera; // a track, or undefined
  p.screenShare;
}
```

A track shows itself in a `<video>` you give it, or makes one:

```ts
const track = room.participants.get("user_ann")?.camera;
track?.attach(videoElement);
track?.detach(videoElement);
```

- **Check `track.muted`** before you show a video. While a camera is off, the track is still there but has no picture. An
  avatar looks better.
- **Give the element a size with CSS.** MeetKit measures it and asks for video that fits. An element with a height of
  0 gets nothing.
- **Hidden videos cost nothing.** Scrolled away, in a tab in the background or with `display: none`, a video stops
  arriving within seconds. When it's visible again, it comes back.
- **Turn someone down** just for yourself: `participant.volume = 0.3`.
- Drawing video on a canvas without an element? Then nothing can be measured. Say what you need with
  `track.setPreferredSize({ width: 1280, height: 720 })`.

## Devices and previews

A lobby in which people see themselves before they join:

```ts
import { createCameraTrack, listDevices, onDevicesChanged } from "@meetkit/client";

const preview = await createCameraTrack(); // asks for permission
preview.attach(videoElement);

// Names are only known after permission was given.
const cameras = await listDevices("camera");
console.log(cameras.map((c) => c.label));
await preview.restart({ deviceId: cameras[0]!.deviceId });

// Later, join with exactly this camera. Without joining, call preview.stop() to release it.
await room.connect("https://meet.example.com", fetchToken);
await room.localParticipant!.publishTrack(preview);

const stopListening = onDevicesChanged(async () => {
  console.log("Now plugged in:", await listDevices("microphone"));
});
```

During a call:

```ts
await room.localParticipant!.camera?.restart({ deviceId });
await room.localParticipant!.microphone?.restart({ deviceId });
await room.setAudioOutput(deviceId); // the speaker. An empty string is the default.
```

If a device is unplugged, MeetKit changes to another one. Only if there is none, `deviceFailed` fires.

## Chat, reactions and raised hands

```ts
await room.sendChat("Hello everyone");
await room.sendChat("Only for you", "user_ann");
room.chat; // the history, also for those who come later

room.sendReaction("🎉");
room.on("reaction", (emoji, from) => showFloatingEmoji(emoji, from?.name)); // yours

await room.localParticipant!.setHandRaised(true);
```

The server keeps the last 200 messages while the room exists. A message can have 4,000 characters.

**A status for each person,** such as "away": people with the `canUpdateMetadata` grant can change their own attributes.

```ts
await room.localParticipant!.update({ attributes: { status: "away" } });
room.participants.get("user_ann")?.attributes.status;
```

## Your own messages

Build a shared whiteboard, a quiz or a "next slide" button. Messages arrive reliably and in order:

```ts
await room.sendData(JSON.stringify({ slide: 7 }), { topic: "slides" });

room.on("data", ({ topic, payload, from }) => {
  if (topic !== "slides") return;
  const { slide } = JSON.parse(new TextDecoder().decode(payload));
  console.log(`${from?.name ?? "Your backend"} went to slide ${slide}`);
});
```

- Up to 48 KB each. For larger things, upload them and send the link.
- `to: ["user_ann"]` sends to some people only.
- Attendees can receive but not send, unless their token has `canPublishData`.
- Nothing is stored: someone who joins later doesn't see earlier messages. For state that must survive, use your own
  backend or [room metadata](api.md#actions).

## Hosting

Hosts and co-hosts use the same `moderate` as [your backend](server-sdk.md#people-in-a-room):

```ts
if (room.localParticipant!.permissions.canModerate) {
  await room.moderate({ type: "mute", identity: "user_bob", source: "microphone" });
  await room.moderate({ type: "muteAll" });
  await room.moderate({ type: "spotlight", identity: "user_ann" });
  await room.moderate({ type: "end" }); // hosts only
}
```

Without a `source`, `mute` turns off the camera and shared screen too.

**Nobody can be unmuted from outside.** A moderator can only ask, and your page shows the question:

```ts
await room.moderate({ type: "requestUnmute", identity: "user_bob", source: "microphone" });

// In Bob's browser:
room.on("unmuteRequested", async (source, by) => {
  if (source === "microphone" && confirm(`${by ?? "The host"} asks you to unmute.`)) {
    await room.localParticipant!.setMicrophoneEnabled(true);
  }
});
```

**The waiting room,** as the host sees it:

```ts
room.on("waitingRoomChanged", (waiting) => {
  for (const person of waiting) console.log(`${person.name} is waiting`);
});
await room.moderate({ type: "admit", identity: "user_eve" }); // or deny, or admitAll
```

[All actions](api.md#actions)

## Recording

With the `roomRecord` grant:

```ts
const recordingId = await room.moderate({ type: "startRecording", options: { layout: { type: "speaker" } } });
await room.moderate({ type: "stopRecording", recordingId: recordingId! });
```

`room.info?.recording` is true for everyone while it runs. **Show it:** in many countries people must know.

The browser hears about a recording until it has ended. The video is made after that, often when everyone has left, so
its progress and the finished file come [to your backend](recording.md#a-complete-example). For the same reason only
your backend can choose where the file goes.

## Webinars

In a webinar, the room does the switching and your page shows what is there:

```ts
const stage = room.info?.stage; // backstage, live or ended

let stopStream: (() => void) | undefined;
function show() {
  stopStream?.();
  stopStream = room.delivery === "hls" ? room.attachStream(videoElement) : undefined;
}
show();
room.on("deliveryChanged", show);
```

With `delivery` `"webrtc"`, show the tracks as in a meeting. With `"hls"` there is one video for everything. Questions
and polls work the same either way:

```ts
await room.askQuestion("Will there be a recording?", { anonymous: true });
await room.upvoteQuestion(room.questions[0]!.id);
await room.votePoll(room.polls[0]!.id, [0]); // the first option
```

More in [Webinars](webinars.md).

## Bad networks

MeetKit repairs dropped connections by itself and tries for 90 seconds. Until then nobody is thrown out: show a small
"Reconnecting…" while `room.state` is `reconnecting`, and leave the meeting on the screen.

**Before a meeting,** find out what will work:

```ts
import { browserSupport, checkNetwork } from "@meetkit/client";

const { supported, problem } = browserSupport();
if (!supported) alert(problem);

// Takes about five seconds. Use a token for a throwaway room, not for the real meeting.
const network = await checkNetwork("https://meet.example.com", testToken);
if (!network.ok) alert("This network blocks video calls.");
else if (!network.udp) console.log("Only TCP works here. Expect some stutter.");
```

**During one:**

```ts
room.on("connectionQualityChanged", (participant, quality) => {
  if (participant.isLocal && quality === "poor") console.log("Your connection is weak.");
});
const { sending, receiving } = await room.connectionInfo();
console.log(sending?.transport, receiving?.rtt, "ms"); // udp 24 ms
```

If a connection is too slow for all videos, the server pauses some of them and `track.paused` is true. Sound keeps going
as long as anything does.

## Errors

Every message is a sentence you can show to people, in English. For other languages, use the `reason` or `kind`.

```ts
import { DeviceError, DisconnectedError } from "@meetkit/client";

try {
  await room.connect("https://meet.example.com", fetchToken);
  await room.localParticipant!.setCameraEnabled(true);
} catch (e) {
  if (e instanceof DisconnectedError) console.log(e.reason); // roomFull, roomLocked, banned, …
  else if (e instanceof DeviceError) console.log(e.kind); // denied, notFound, inUse, …
  else throw e; // your own token function, for example
}

room.on("disconnected", (reason, message) => {
  if (reason !== "clientLeft") alert(message);
});
```

| `DisconnectReason` | |
|---|---|
| `clientLeft` | You called `disconnect`. |
| `duplicateIdentity` | The same person joined from another window. |
| `removed`, `banned`, `denied` | By a moderator, or not admitted. |
| `roomEnded`, `roomFull`, `roomLocked` | |
| `invalidToken` | Wrong key or secret, or expired. |
| `connectionLost` | It couldn't be repaired within 90 seconds. |
| `serverShutdown`, `unsupportedProtocol` | The server is stopping, or is too old or new for this SDK. |

| `DeviceError.kind` | |
|---|---|
| `denied` | No permission. Explain how to allow it in the address bar. |
| `notFound` | There is no such device. |
| `inUse` | Another app has it. |
| `cancelled` | The person closed the screen picker. |
| `unsupported`, `other` | |

## Reference

### `Room`

| | |
|---|---|
| `connect(server, token)`, `disconnect()` | Join and leave. |
| `state`, `name`, `info` | Where you are, the room's name, and [its details](server-sdk.md#rooms): `metadata`, `recording`, `locked`, `spotlight`, `stage`, … |
| `localParticipant`, `participants`, `allParticipants` | You, others by identity, and everyone. |
| `activeSpeakers` | Loudest first. |
| `chat`, `questions`, `polls`, `recordings`, `waiting` | Lists that keep themselves up to date. |
| `sendChat`, `sendReaction`, `sendData`, `askQuestion`, `upvoteQuestion`, `votePoll` | |
| `moderate(action)` | [Everything a host can do.](api.md#actions) |
| `audioBlocked`, `startAudio()`, `setAudioOutput(deviceId)` | Sound. |
| `delivery`, `setDelivery`, `streamUrl`, `attachStream(video)` | [Watching a stream.](#webinars) |
| `rtt`, `connectionInfo()` | The connection. |
| `version` | A number that grows with every change, for UI libraries. |

### Events

| Event | Gets |
|---|---|
| `changed` | nothing. Something below happened. |
| `stateChanged` | `state` |
| `disconnected` | `reason, message`. It's over, not just interrupted. |
| `reconnected` | |
| `participantJoined`, `participantLeft`, `participantUpdated` | `participant` |
| `trackAdded`, `trackRemoved` | `track, participant` |
| `activeSpeakersChanged` | `participants` |
| `connectionQualityChanged` | `participant, quality` |
| `chat`, `question`, `poll`, `recording`, `roomUpdated` | the new or changed one |
| `reaction` | `emoji, participant` |
| `data` | `{ payload, topic, from }` |
| `waitingRoomChanged` | `waiting` |
| `forceMuted`, `unmuteRequested` | `source, by` |
| `deliveryChanged` | `"webrtc"` or `"hls"` |
| `audioBlockedChanged` | `blocked` |
| `deviceFailed` | `error, source` |

`participantJoined` and `trackAdded` also fire for those who were there before you.

### Participants

| | |
|---|---|
| `identity`, `name`, `metadata`, `attributes`, `role`, `permissions`, `joinedAt`, `hidden`, `isLocal` | Who it is. |
| `isSpeaking`, `audioLevel`, `connectionQuality`, `handRaisedAt` | How it's going. |
| `camera`, `microphone`, `screenShare`, `tracks`, `track(source)` | Tracks. |
| `isCameraOn`, `isMicrophoneOn`, `isScreenShareOn` | |
| `volume` | Others only: 0 to 1, for you alone. |
| `setCameraEnabled`, `setMicrophoneEnabled`, `setScreenShareEnabled` | You only. |
| `publishTrack`, `unpublishTrack`, `setHandRaised`, `update` | You only. |

### Tracks

| | |
|---|---|
| `kind`, `source`, `muted`, `mediaStreamTrack`, `elements` | |
| `attach(element?)`, `detach(element?)` | |
| `paused`, `layers`, `setSubscribed(on)`, `setPreferredSize(size)` | Others' tracks. |
| `restart(options)`, `replaceMedia(track)`, `setMuted(on)`, `stop()`, `deviceId` | Your own. For your camera and microphone, prefer `setCameraEnabled` and `setMicrophoneEnabled` to `setMuted`, because they also tell the others. |
