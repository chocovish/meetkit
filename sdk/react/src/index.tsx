"use client";

import {
  Room,
  type CaptureOptions,
  type DisconnectReason,
  type LocalParticipant,
  type Participant,
  type RoomEvents,
  type RoomOptions,
  type TokenSource,
  type Track,
  type TrackSource,
} from "@meetkit/client";
import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
  useSyncExternalStore,
  type ButtonHTMLAttributes,
  type ReactNode,
  type VideoHTMLAttributes,
} from "react";

const RoomContext = createContext<Room | null>(null);

export interface MeetKitRoomProps {
  /** Address of the MeetKit server, such as `https://meet.example.com`. */
  server: string;
  /** Nothing happens until this is set, so you can fetch it first. */
  token: TokenSource | undefined;
  /** Read once, when the component appears. */
  options?: RoomOptions;
  /** Turn on right after joining. An object chooses the device. */
  camera?: boolean | CaptureOptions;
  microphone?: boolean | CaptureOptions;
  onDisconnected?: (reason: DisconnectReason, message: string) => void;
  /** Joining failed, or the camera or microphone could not be opened. */
  onError?: (error: Error) => void;
  children?: ReactNode;
}

/** Joins a room while it is on the page, and leaves when it goes. */
export function MeetKitRoom(props: MeetKitRoomProps) {
  const { server, token, children } = props;
  const [room] = useState(() => new Room(props.options));
  const latest = useRef(props);
  latest.current = props;
  // A function is usually a new one on every render; that must not rejoin.
  const ready = token !== undefined;
  const fixedToken = typeof token === "string" ? token : undefined;

  useEffect(() => {
    if (!ready) return;
    let active = true;
    const fail = (e: Error) => active && latest.current.onError?.(e);
    const off = room.on("disconnected", (...a) => latest.current.onDisconnected?.(...a));
    // Wait a moment, because React's strict mode mounts everything twice.
    const timer = setTimeout(() => {
      const source: TokenSource =
        fixedToken ??
        (() => {
          const t = latest.current.token!;
          return typeof t === "string" ? t : t();
        });
      room.connect(server, source).then(() => {
        const { camera, microphone } = latest.current;
        const me = room.localParticipant;
        if (!active || !me) return;
        const capture = (o: boolean | CaptureOptions) => (o === true ? undefined : o || undefined);
        if (microphone) me.setMicrophoneEnabled(true, capture(microphone)).catch(fail);
        if (camera) me.setCameraEnabled(true, capture(camera)).catch(fail);
      }, fail);
    });
    return () => {
      active = false;
      clearTimeout(timer);
      off();
      room.disconnect();
    };
  }, [room, server, ready, fixedToken]);

  return <RoomContext.Provider value={room}>{children}</RoomContext.Provider>;
}

/** Use a `Room` that you connect yourself. */
export function RoomProvider({ room, children }: { room: Room; children?: ReactNode }) {
  return <RoomContext.Provider value={room}>{children}</RoomContext.Provider>;
}

/** The room itself. Never re-renders by itself. Good for calling methods. */
export function useRoomContext(): Room {
  const room = useContext(RoomContext);
  if (!room) throw new Error("Use this inside <MeetKitRoom> or <RoomProvider>.");
  return room;
}

/** The room, re-rendering whenever anything about it changes. */
export function useRoom(): Room {
  const room = useRoomContext();
  const subscribe = useCallback((f: () => void) => room.on("changed", f), [room]);
  const version = () => room.version;
  useSyncExternalStore(subscribe, version, version);
  return room;
}

/** Part of the room. Re-renders only when the selected value changes. */
export function useRoomValue<T extends string | number | boolean | object | null | undefined>(
  select: (room: Room) => T,
): T {
  const room = useRoomContext();
  const subscribe = useCallback((f: () => void) => room.on("changed", f), [room]);
  const get = () => select(room);
  return useSyncExternalStore(subscribe, get, get);
}

/** Everyone, you first. */
export function useParticipants(): Participant[] {
  return useRoom().allParticipants;
}

/** You. `undefined` until joined. */
export function useLocalParticipant(): LocalParticipant | undefined {
  return useRoom().localParticipant;
}

export interface TrackReference {
  participant: Participant;
  source: TrackSource;
  /** Unset when this person hasn't published it. */
  track?: Track;
}

/**
 * Tiles to draw. For cameras there is an entry for everyone who may publish, even with the camera
 * off, so you can show an avatar. Other sources only appear while shared.
 */
export function useTiles(sources: TrackSource[] = ["screenShare", "camera"]): TrackReference[] {
  const participants = useParticipants();
  return sources.flatMap((source) =>
    participants
      .map((participant) => ({ participant, source, track: participant.track(source) as Track | undefined }))
      .filter((t) => t.track || (source === "camera" && t.participant.permissions.canPublish)),
  );
}

/** Listen to a room event for as long as the component is on the page. */
export function useRoomEvent<K extends keyof RoomEvents>(
  event: K,
  handler: (...args: RoomEvents[K]) => void,
): void {
  const room = useRoomContext();
  const latest = useRef(handler);
  latest.current = handler;
  useEffect(() => room.on(event, (...args) => latest.current(...args)), [room, event]);
}

export interface VideoTrackProps extends VideoHTMLAttributes<HTMLVideoElement> {
  track: Track | undefined;
}

/** A plain `<video>` that shows a track. Style it like any other element. */
export function VideoTrack({ track, ...rest }: VideoTrackProps) {
  const ref = useRef<HTMLVideoElement>(null);
  useEffect(() => {
    const el = ref.current;
    if (!el || !track) return;
    track.attach(el);
    return () => track.detach(el);
  }, [track]);
  return <video ref={ref} autoPlay playsInline muted {...rest} />;
}

/** A plain `<video>` with the room's HLS stream. Show it while `room.delivery` is `hls`. */
export function LiveStream(props: VideoHTMLAttributes<HTMLVideoElement>) {
  const room = useRoomContext();
  const ref = useRef<HTMLVideoElement>(null);
  useEffect(() => room.attachStream(ref.current!), [room]);
  return <video ref={ref} playsInline {...props} />;
}

/** Appears only while the browser blocks sound, and starts it when clicked. */
export function StartAudioButton({
  children = "Turn on sound",
  ...rest
}: ButtonHTMLAttributes<HTMLButtonElement>) {
  const room = useRoomContext();
  const blocked = useRoomValue((r) => r.audioBlocked);
  if (!blocked) return null;
  return (
    <button type="button" {...rest} onClick={() => void room.startAudio()}>
      {children}
    </button>
  );
}

/** Chat history and a function to add to it. */
export function useChat() {
  const room = useRoomContext();
  const messages = useRoomValue((r) => r.chat);
  return useMemo(
    () => ({ messages, send: (text: string, to?: string) => room.sendChat(text, to) }),
    [room, messages],
  );
}
