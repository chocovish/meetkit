# Moving from LiveKit

MeetKit has its own protocol, so both the frontend and the backend change to MeetKit's SDKs. Most calls have
a close match.

## Backend

| LiveKit | MeetKit |
|---|---|
| `new AccessToken(…)`, `addGrant({ roomJoin, room })` | `meetkit.createToken({ identity, room, grants })` |
| `roomAdmin` for moderators | `grants: { role: "host" }` or `"cohost"` |
| `roomRecord`, `hidden`, `canPublish`, … | the same names |
| `RoomServiceClient.createRoom`, `listRooms`, `deleteRoom` | `createRoom`, `listRooms`, `endRoom` |
| `listParticipants`, `getParticipant` | the same names |
| `removeParticipant` | `moderate(room, { type: "remove", identity })` |
| `mutePublishedTrack` | `moderate(room, { type: "mute", identity, source })` |
| `updateParticipant` with permissions | `moderate(room, { type: "setRole", … })` or `setPermissions` |
| `sendData(room, data, kind, { destinationIdentities })` | `sendData(room, data, { to })` |
| `EgressClient.startRoomCompositeEgress(room, output, { layout })` | `startRecording(room, { layout: { type }, path })` |
| `startTrackCompositeEgress`, `startParticipantEgress` | `startRecording(room, { mode: "source", identity })` |
| `stopEgress(egressId)` | `stopRecording(room, recordingId)` |
| `listEgress({ roomName })` | `listRecordings(room)` |
| `WebhookReceiver.receive(body, header)` | `receiveWebhook(body, header)` |
| `egress_ended`, `fileResults` | `recording_ended`, `event.recording.files` |
| `participant_joined`, `participant_left`, `room_finished`, … | the same names |

Differences to plan for:

- **One container** replaces the server, Redis and egress. No headless Chrome, `SYS_ADMIN` or shared memory. For many
  recordings you can still have [separate recorders](separate-recorders.md), and those do need Redis.
- **Videos are made after the recording,** not during it, so `recording_ended` comes later than `egress_ended` does.
- S3 settings can live on the server instead of in every recording request.
- Webhook times are in milliseconds, and so are recording lengths.
- `listRecordings` only knows about recordings since the server started. Keep what the webhook tells you.

## Frontend

| `@livekit/components-react`, `livekit-client` | `@meetkit/react`, `@meetkit/client` |
|---|---|
| `<LiveKitRoom serverUrl token video audio>` | `<MeetKitRoom server token camera microphone>` |
| `<RoomAudioRenderer>` | Not needed. Sound plays by itself, and `<StartAudioButton>` appears if the browser blocks it. |
| `<VideoTrack trackRef>` | `<VideoTrack track>` |
| `<VideoConference>`, `<ControlBar>`, `<Chat>` | No finished screens. Build yours from the hooks; [examples/web](../examples/web) is a start. |
| `useTracks([Track.Source.Camera, …])` | `useTiles(["camera", "screenShare"])` |
| `useParticipants`, `useLocalParticipant`, `useRoomContext`, `useChat` | the same names |
| `useConnectionState()` | `useRoomValue((room) => room.state)` |
| `useIsRecording()` | `useRoomValue((room) => room.info?.recording)` |
| `useMediaDeviceSelect` | `listDevices`, `localTrack.restart({ deviceId })`, `room.setAudioOutput` |
| `useDataChannel` | `useRoomEvent("data", …)` |
| `RoomEvent.Disconnected` with a `DisconnectReason` | `disconnected`, with a reason and a sentence to show |
| `RoomEvent.MediaDevicesError` | `onError` and `deviceFailed`, both with a readable message |

What you may have built on top of data messages, MeetKit has already: raised hands, reactions, chat history,
private messages, a waiting room, asking someone to unmute, bans, co-hosts, questions and polls.

## What MeetKit doesn't have

End-to-end encryption, rooms spread over several servers, SDKs for iOS, Android and Flutter, phone dial-in,
RTMP in or out, VP9 and AV1. If you need one of these, stay with LiveKit.

LiveKit also has years of use on networks and devices of every kind behind it. Run both side by side before
you move everyone.
