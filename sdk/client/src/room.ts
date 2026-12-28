import { AudioOutput } from "./audio.js";
import { Emitter } from "./emitter.js";
import { describe, DisconnectedError, MeetKitError, type DeviceError } from "./errors.js";
import { LocalParticipant } from "./local.js";
import { RemoteParticipant, type Participant } from "./participant.js";
import type {
  ChatMessage,
  ConnectionQuality,
  Delivery,
  DisconnectReason,
  JoinedState,
  ModerationAction,
  ParticipantInfo,
  Poll,
  Question,
  RecordingInfo,
  RoomInfo,
  ServerMessage,
  TrackInfo,
  TrackSource,
  WaitingParticipant,
} from "./protocol.gen.js";
import { Publisher } from "./publisher.js";
import type { Transport } from "./sdp.js";
import { SignalClient } from "./signal.js";
import { attachHls } from "./stream.js";
import { Subscriber } from "./subscriber.js";
import { RemoteTrack } from "./tracks.js";

export type RoomState = "disconnected" | "connecting" | "waiting" | "connected" | "reconnecting";

export interface RoomOptions {
  /**
   * Receive each video only while an element shows it, at the size of that element. On by
   * default. Turn it off if you use `mediaStreamTrack` without attaching elements.
   */
  adaptiveStream?: boolean;
  /** Play everyone's voice automatically. On by default. */
  playAudio?: boolean;
  transport?: Transport;
  /**
   * How viewers who can't publish get sound and pictures. `auto` connects directly, and changes to
   * the HLS stream when the network doesn't let that through. `hls` starts with the stream. The
   * server can also choose `hls`, when a webinar has more viewers than its `hlsAfter`.
   */
  delivery?: "auto" | Delivery;
}

export interface DataMessage {
  payload: Uint8Array;
  topic?: string;
  /** Unset when your backend sent it. */
  from?: RemoteParticipant;
}

export type RoomEvents = {
  /** Anything below happened. Fires once per batch of changes; made for re-rendering. */
  changed: [];
  stateChanged: [state: RoomState];
  /** The session ended for good. Not fired for drops that are being repaired. */
  disconnected: [reason: DisconnectReason, message: string];
  reconnected: [];
  participantJoined: [participant: RemoteParticipant];
  participantLeft: [participant: RemoteParticipant];
  participantUpdated: [participant: Participant];
  trackAdded: [track: RemoteTrack, participant: RemoteParticipant];
  trackRemoved: [track: RemoteTrack, participant: RemoteParticipant];
  /** Loudest first. */
  activeSpeakersChanged: [speakers: Participant[]];
  connectionQualityChanged: [participant: Participant, quality: ConnectionQuality];
  data: [message: DataMessage];
  chat: [message: ChatMessage];
  reaction: [emoji: string, from: Participant | undefined];
  question: [question: Question];
  poll: [poll: Poll];
  recording: [recording: RecordingInfo];
  roomUpdated: [room: RoomInfo];
  /** For moderators: who is waiting to be let in. */
  waitingRoomChanged: [waiting: WaitingParticipant[]];
  /** A moderator muted you. */
  forceMuted: [source: TrackSource | undefined, by: string | undefined];
  /** A moderator asks you to unmute. Show a prompt; nothing happens by itself. */
  unmuteRequested: [source: TrackSource, by: string | undefined];
  /** You now get sound and pictures in another way. See `room.delivery`. */
  deliveryChanged: [delivery: Delivery];
  /** `room.audioBlocked` changed. If true, call `room.startAudio()` from a click. */
  audioBlockedChanged: [blocked: boolean];
  /** A device stopped working and no other could take over. */
  deviceFailed: [error: DeviceError, source: TrackSource];
};

/** A token, or a function that fetches one. Use a function so long calls can rejoin. */
export type TokenSource = string | (() => string | Promise<string>);

const CHAT_KEPT = 500;
/** Give up reconnecting after this long. */
const RECONNECT_LIMIT = 90_000;
/** How long an ICE restart may take before we build a new connection. */
const REPAIR_TIMEOUT = 8_000;
const DEFAULT_PING = 15;
/** Viewers change to HLS if they can't connect directly in this time. */
const DIRECT_LIMIT = 8_000;

/** One person's presence in a meeting or webinar. */
export class Room extends Emitter<RoomEvents> {
  readonly participants = new Map<string, RemoteParticipant>();
  activeSpeakers: Participant[] = [];
  chat: ChatMessage[] = [];
  questions: Question[] = [];
  polls: Poll[] = [];
  recordings: RecordingInfo[] = [];
  waiting: WaitingParticipant[] = [];
  /** Increases with every change. Lets UI libraries notice changes cheaply. */
  version = 0;

  private _state: RoomState = "disconnected";
  private _info?: RoomInfo;
  private _me?: LocalParticipant;
  private signal = new SignalClient();
  private publisher: Publisher;
  private subscriber: Subscriber;
  private audio = new AudioOutput();
  private server = "";
  private token: TokenSource = "";
  private joined?: JoinedState;
  private demands = new Map<string, string>();
  private demandTimer?: ReturnType<typeof setTimeout>;
  private notifyQueued = false;
  /** Increases on every connect and disconnect, so work left from before can tell. */
  private session = 0;
  private wake?: () => void;
  private connecting?: { resolve: () => void; reject: (e: Error) => void };
  private _delivery: Delivery = "webrtc";
  private directTimer?: ReturnType<typeof setTimeout>;
  /** The network doesn't let direct connections through. */
  private stuck = false;
  private repairs = new Map<Publisher | Subscriber, ReturnType<typeof setTimeout>>();
  private readonly options: Required<RoomOptions>;

  constructor(options: RoomOptions = {}) {
    super();
    this.options = { adaptiveStream: true, playAudio: true, transport: "auto", delivery: "auto", ...options };
    this.resetDelivery();
    const { transport } = this.options;
    const signal = () => this.signal;
    const config = (): RTCConfiguration => ({
      iceServers: this.joined?.iceServers ?? [],
      bundlePolicy: "max-bundle",
      iceTransportPolicy: transport === "relay" ? "relay" : "all",
    });
    this.publisher = new Publisher(signal, config, () => this.joined?.codecs ?? [], transport);
    this.subscriber = new Subscriber(signal, config, transport);
    this.publisher.onfailed = () => this.repairPublisher();
    this.subscriber.onfailed = () => {
      this.expectConnection();
      this.repairSubscriber();
    };
    this.subscriber.onconnected = () => {
      clearTimeout(this.directTimer);
      this.directTimer = undefined;
      this.stuck = false;
    };
    this.subscriber.onslots = () => this.assignMedia();
    this.audio.onblocked = () => {
      this.emit("audioBlockedChanged", this.audio.blocked);
      this.changed();
    };
  }

  get state(): RoomState { return this._state; }
  /** Set once joined. */
  get info(): RoomInfo | undefined { return this._info; }
  get name(): string { return this._info?.name ?? ""; }
  get localParticipant(): LocalParticipant | undefined { return this._me; }
  get audioBlocked(): boolean { return this.audio.blocked; }
  /** With `hls`, show `attachStream` instead of everyone's tracks. Chat and the rest stay live. */
  get delivery(): Delivery { return this._delivery; }
  /** Address of the room's HLS stream while there is one. */
  get streamUrl(): string | undefined {
    const url = this._info?.hlsUrl;
    if (!url) return undefined;
    const base = new URL(this.server);
    base.protocol = base.protocol.replace("ws", "http");
    // A path in the server's address belongs in front of ours.
    const own = url.startsWith("/") ? base.pathname.replace(/\/$/, "") + url : url;
    return new URL(own, base).toString();
  }
  /** Round trip to the server in milliseconds. */
  get rtt(): number { return this.signal.rtt; }

  /** You first, then everyone else in order of joining. */
  get allParticipants(): Participant[] {
    return this._me ? [this._me, ...this.participants.values()] : [...this.participants.values()];
  }

  /**
   * Join. Resolves once you are in, which can take a while if there is a waiting room: watch for
   * the `waiting` state. Rejects with a `DisconnectedError` if you are turned away.
   */
  async connect(server: string, token: TokenSource): Promise<void> {
    if (this._state !== "disconnected") throw new MeetKitError("Already connected.");
    this.server = server;
    this.token = token;
    const session = ++this.session;
    this.setState("connecting");
    addEventListener("pagehide", this.onPageHide);
    addEventListener("online", this.onWake);
    document.addEventListener("visibilitychange", this.onWake);
    const done = new Promise<void>((resolve, reject) => (this.connecting = { resolve, reject }));
    // The caller gets the error from `done`.
    this.open(session).catch((e: Error) => {
      if (session === this.session) this.end("connectionLost", undefined, e);
    });
    return done;
  }

  /** Leave, release all devices and close everything. */
  disconnect(): void {
    if (this._state === "disconnected") return;
    this.signal.send({ type: "leave" });
    this.end("clientLeft");
  }

  /** Call from a click if `audioBlocked` is true. */
  startAudio(): Promise<void> {
    return this.audio.start();
  }

  /** Choose the speaker. An empty string means the system default. */
  setAudioOutput(deviceId: string): Promise<void> {
    return this.audio.setDevice(deviceId);
  }

  /**
   * Play the room's HLS stream in a `<video>`, as soon as there is one. Its sound follows
   * `audioBlocked` and `setAudioOutput`. Returns a function that stops it.
   */
  attachStream(el: HTMLVideoElement): () => void {
    let url: string | undefined;
    let stop = () => {};
    const update = () => {
      const now = this.streamUrl;
      // When it ends, viewers still have the last seconds to watch.
      if (!now || now === url) return;
      url = now;
      stop();
      stop = attachHls(el, now);
    };
    this.audio.add(el);
    const off = this.on("changed", update);
    update();
    return () => {
      off();
      stop();
      this.audio.remove(el);
    };
  }

  /** Change how you watch. Throws if you can publish, or if there is no more room for `webrtc`. */
  async setDelivery(delivery: Delivery): Promise<void> {
    const { session } = this;
    await this.signal.request({ type: "setDelivery", delivery });
    // The server's offer brings the direct connection.
    if (session === this.session && delivery === "hls") this.watchStream();
  }

  /** `to` is an identity, for a private message. */
  async sendChat(text: string, to?: string): Promise<void> {
    await this.signal.request({ type: "chat", text, to });
  }

  sendReaction(emoji: string): void {
    this.signal.send({ type: "react", emoji });
  }

  /** Send your own data to everyone, or to some identities. Arrives reliably and in order. */
  async sendData(
    payload: Uint8Array | string,
    options: { topic?: string; to?: string[] } = {},
  ): Promise<void> {
    const bytes = typeof payload === "string" ? new TextEncoder().encode(payload) : payload;
    let binary = "";
    for (const b of bytes) binary += String.fromCharCode(b);
    await this.signal.request({ type: "sendData", payload: btoa(binary), ...options });
  }

  async askQuestion(text: string, options: { anonymous?: boolean } = {}): Promise<void> {
    await this.signal.request({ type: "askQuestion", text, ...options });
  }

  async upvoteQuestion(questionId: string, upvoted = true): Promise<void> {
    await this.signal.request({ type: "upvoteQuestion", questionId, upvoted });
  }

  async votePoll(pollId: string, choices: number[]): Promise<void> {
    await this.signal.request({ type: "votePoll", pollId, choices });
  }

  /**
   * Anything hosts and co-hosts can do: mute, remove, admit, change roles, run polls, go live,
   * record. Returns the id of what was created, if anything. Throws if you aren't allowed.
   */
  moderate(action: ModerationAction): Promise<string | undefined> {
    return this.signal.request({ type: "moderate", action });
  }

  /** How media travels right now, for a diagnostics screen. */
  async connectionInfo(): Promise<{ sending?: PathInfo; receiving?: PathInfo }> {
    const [sending, receiving] = await Promise.all([
      pathOf(this.publisher.connection),
      pathOf(this.subscriber.connection),
    ]);
    return { sending, receiving };
  }

  // --- joining and reconnecting ---

  private async open(session: number, resume?: string): Promise<void> {
    const token = typeof this.token === "string" ? this.token : await this.token();
    if (session !== this.session) return;
    const signal = new SignalClient();
    signal.onmessage = (m) => {
      if (this.signal === signal) this.receive(m);
    };
    signal.onclose = (reason, message) => {
      if (this.signal === signal && session === this.session) this.lost(reason, message);
    };
    this.signal = signal;
    await signal.open(this.server, token, {
      autoSubscribe: this.options.adaptiveStream ? "audio" : "all",
      delivery: this._delivery,
      resume,
    });
    signal.startPings(DEFAULT_PING);
  }

  private lost(reason?: DisconnectReason, message?: string): void {
    const temporary = reason === undefined || reason === "serverShutdown";
    // Failing to connect at all is reported by `connect`.
    if (!temporary || this._state === "connecting") {
      return this.end(reason ?? "connectionLost", message);
    }
    if (this._state === "reconnecting") this.settle?.(false);
    else void this.reconnect(reason === "serverShutdown");
  }

  private async reconnect(restarting: boolean): Promise<void> {
    const session = this.session;
    const started = performance.now();
    this.setState("reconnecting");
    // After a restart everyone comes back at once, so spread out.
    let delay = restarting ? 500 + Math.random() * 2_500 : 0;
    while (performance.now() - started < RECONNECT_LIMIT) {
      await new Promise<void>((resolve) => {
        const timer = setTimeout(resolve, delay);
        this.wake = () => (clearTimeout(timer), resolve());
      });
      this.wake = undefined;
      if (session !== this.session) return;
      try {
        const outcome = this.waitForOutcome();
        await this.open(session, this.joined?.resumeToken);
        // `receive` and `lost` take over from here.
        if (await outcome) return;
      } catch {
        // Try again.
      }
      if (session !== this.session) return;
      delay = Math.min(5_000, Math.max(500, delay * 1.7)) * (0.8 + Math.random() * 0.4);
    }
    this.end("connectionLost");
  }

  private settle?: (ok: boolean) => void;

  /** Resolves when the attempt led somewhere: `true` for joined or waiting, `false` for lost. */
  private waitForOutcome(): Promise<boolean> {
    return new Promise((resolve) => {
      const timer = setTimeout(() => settle(false), 15_000);
      const settle = (this.settle = (ok: boolean) => {
        clearTimeout(timer);
        if (this.settle === settle) this.settle = undefined;
        resolve(ok);
      });
    });
  }

  private onJoined(state: JoinedState): void {
    const first = this._me === undefined;
    const rebuilt = !first && !state.resumed;
    this.joined = state;
    this._info = state.room;
    this.signal.startPings(state.pingInterval);
    if (this._me) this._me.setInfo(state.me);
    else {
      this._me = new LocalParticipant(state.me, {
        signal: () => this.signal,
        publisher: this.publisher,
        changed: () => this.changed(),
        deviceFailed: (e, source) => this.emit("deviceFailed", e, source),
      });
    }
    this.chat = state.chat;
    this.questions = state.questions;
    this.polls = state.polls;
    this.recordings = state.recordings;
    this.waiting = state.waiting;
    if (rebuilt) {
      this.subscriber.close();
      this.demands.clear();
      this.assignMedia();
      // The new session starts with nothing published.
      this.publisher.rebuild().then(() => this.repeatMuted(), () => this.repairPublisher());
    }
    this.syncParticipants(state.participants);
    if (state.delivery === "hls") this.watchStream();
    else this.expectConnection();

    const again = this._state === "reconnecting";
    this.setState("connected");
    this.settle?.(true);
    this.connecting?.resolve();
    this.connecting = undefined;
    if (state.resumed) {
      this.repeatMuted();
      // The path the media took may have gone away together with the WebSocket.
      const broken = ["failed", "disconnected"];
      if (broken.includes(this.publisher.connection?.connectionState ?? "")) this.repairPublisher();
      if (broken.includes(this.subscriber.connection?.connectionState ?? "")) this.repairSubscriber();
    }
    this.sendDemands();
    if (again) this.emit("reconnected");
  }

  /** Mutes made while offline never reached the server. */
  private repeatMuted(): void {
    for (const t of this.publisher.tracks) {
      if (t.sid) this.signal.send({ type: "setMuted", sid: t.sid, muted: t.muted });
    }
    this.changed();
  }

  private end(reason: DisconnectReason, message?: string, cause?: Error): void {
    this.session++;
    const { connecting, signal } = this;
    this.connecting = undefined;
    this.signal = new SignalClient();
    signal.close();
    this.wake?.();
    this.settle?.(false);
    clearTimeout(this.demandTimer);
    this.demandTimer = undefined;
    clearTimeout(this.directTimer);
    this.directTimer = undefined;
    this.stuck = false;
    this.resetDelivery();
    for (const t of this.repairs.values()) clearTimeout(t);
    this.repairs.clear();
    removeEventListener("pagehide", this.onPageHide);
    removeEventListener("online", this.onWake);
    document.removeEventListener("visibilitychange", this.onWake);
    this._me?.stopAll();
    this.publisher.reset();
    this.subscriber.close();
    this.audio.stop();
    for (const p of [...this.participants.values()]) this.removeParticipant(p);
    this._me = undefined;
    this.joined = undefined;
    this.activeSpeakers = [];
    this.waiting = [];
    this.demands.clear();
    this.setState("disconnected");
    if (connecting) connecting.reject(cause ?? new DisconnectedError(reason, message));
    else this.emit("disconnected", reason, message ?? describe(reason));
  }

  private onPageHide = (e: PageTransitionEvent) => {
    // A page kept in the back/forward cache may return, and then reconnects.
    if (!e.persisted) this.signal.send({ type: "leave" });
  };

  /** The network or the tab came back: don't sit out the current wait. */
  private onWake = () => {
    if (document.visibilityState === "visible") this.wake?.();
  };

  // --- watching the HLS stream ---

  private resetDelivery(): void {
    this._delivery = this.options.delivery === "hls" ? "hls" : "webrtc";
  }

  private setDelivered(delivery: Delivery): void {
    if (this._delivery === delivery) return;
    this._delivery = delivery;
    this.emit("deliveryChanged", delivery);
    this.changed();
  }

  private watchStream(): void {
    this.subscriber.close();
    this.demands.clear();
    this.assignMedia();
    this.setDelivered("hls");
  }

  /** Notice when the direct connection isn't there after a while. */
  private expectConnection(): void {
    if (this.subscriber.connection?.connectionState === "connected") return;
    this.directTimer ??= setTimeout(() => {
      this.directTimer = undefined;
      this.stuck = this.subscriber.connection?.connectionState !== "connected";
      this.considerStream();
    }, DIRECT_LIMIT);
  }

  private considerStream(): void {
    const possible = this.options.delivery === "auto" && this.streamUrl !== undefined;
    if (!this.stuck || !possible || this._delivery === "hls" || this._state !== "connected") return;
    if (this._me?.permissions.canPublish) return;
    this.setDelivery("hls").catch(() => {});
  }

  // --- repairing media ---

  /** Try a new network path first. If that doesn't connect in time, start over. */
  private repair(target: Publisher | Subscriber, gently: () => void, fully: () => void): void {
    if (this._state !== "connected" || this.repairs.has(target)) return;
    const timer = setTimeout(() => {
      this.repairs.delete(target);
      if (this._state !== "connected") return;
      const state = target.connection?.connectionState;
      if (state !== undefined && state !== "connected") {
        fully();
        // Check on the new connection too.
        const again = setTimeout(() => {
          this.repairs.delete(target);
          if (target.connection?.connectionState !== "connected") this.repair(target, fully, fully);
        }, REPAIR_TIMEOUT * 2);
        this.repairs.set(target, again);
      }
    }, REPAIR_TIMEOUT);
    this.repairs.set(target, timer);
    gently();
  }

  private repairPublisher(): void {
    const ignore = () => {};
    this.repair(
      this.publisher,
      () => void this.publisher.restartIce().catch(ignore),
      () => void this.publisher.rebuild().then(() => this.repeatMuted(), ignore),
    );
  }

  private repairSubscriber(): void {
    this.repair(
      this.subscriber,
      () => this.signal.send({ type: "restartIce", fresh: false }),
      () => this.signal.send({ type: "restartIce", fresh: true }),
    );
  }

  // --- messages ---

  private receive(m: ServerMessage): void {
    switch (m.type) {
      case "joined":
        this.onJoined(m);
        break;
      case "waiting":
        this.setState("waiting");
        this.settle?.(true);
        break;
      case "disconnected":
      case "ack":
      case "pong":
        break; // handled by the signal client
      case "publisherAnswer":
        this.publisher.onAnswer(m);
        break;
      case "subscriberOffer":
        if (this._delivery === "hls") {
          this.setDelivered("webrtc");
          this.queueDemands();
          this.expectConnection();
        }
        void this.subscriber.onOffer(m);
        break;
      case "slots":
        this.subscriber.onSlots(m.slots);
        break;
      case "wantedLayers":
        void this.publisher.setWantedLayers(m.sid, m.rids);
        break;
      case "trackPaused":
        this.findTrack(m.sid)?.update({ paused: m.paused });
        break;
      case "participantJoined":
        this.upsertParticipant(m.participant);
        break;
      case "participantUpdated":
        this.updateParticipant(m.participant);
        break;
      case "participantLeft": {
        const p = this.participants.get(m.identity);
        if (p) this.removeParticipant(p);
        break;
      }
      case "participantCount":
        if (this._info) {
          this._info = {
            ...this._info,
            participantCount: m.participants,
            attendeeCount: m.attendees,
          };
        }
        break;
      case "trackPublished": {
        const p = this.participants.get(m.identity);
        if (p) this.addTrack(p, m.track);
        break;
      }
      case "trackUnpublished": {
        const p = this.participants.get(m.identity);
        if (p) this.removeTrack(p, m.sid);
        else if (m.identity === this._me?.identity) void this._me.removed(m.sid);
        break;
      }
      case "trackMuted":
        this.participants.get(m.identity)?.tracks.get(m.sid)?.update({ muted: m.muted });
        break;
      case "activeSpeakers": {
        const levels = new Map(m.speakers.map((s) => [s.identity, s.level]));
        for (const p of this.allParticipants) {
          p.audioLevel = levels.get(p.identity) ?? 0;
          p.isSpeaking = levels.has(p.identity);
        }
        this.activeSpeakers = m.speakers.flatMap((s) => this.find(s.identity) ?? []);
        this.emit("activeSpeakersChanged", this.activeSpeakers);
        break;
      }
      case "connectionQuality": {
        const p = this.find(m.identity);
        if (!p) break;
        p.connectionQuality = m.quality;
        this.emit("connectionQualityChanged", p, m.quality);
        break;
      }
      case "data": {
        const payload = Uint8Array.from(atob(m.payload), (c) => c.charCodeAt(0));
        const from = m.from === undefined ? undefined : this.participants.get(m.from);
        this.emit("data", { payload, topic: m.topic, from });
        return;
      }
      case "chat":
        this.chat = [...this.chat, m.message].slice(-CHAT_KEPT);
        this.emit("chat", m.message);
        break;
      case "chatDeleted":
        this.chat = this.chat.filter((c) => c.id !== m.messageId);
        break;
      case "reaction":
        this.emit("reaction", m.emoji, this.find(m.from));
        return;
      case "question":
        this.questions = upsert(this.questions, m.question);
        this.emit("question", m.question);
        break;
      case "questionRemoved":
        this.questions = this.questions.filter((q) => q.id !== m.questionId);
        break;
      case "poll":
        this.polls = upsert(this.polls, m.poll);
        this.emit("poll", m.poll);
        break;
      case "roomUpdated":
        this._info = m.room;
        this.emit("roomUpdated", m.room);
        this.considerStream();
        break;
      case "waitingRoom":
        this.waiting = m.waiting;
        this.emit("waitingRoomChanged", m.waiting);
        break;
      case "recording":
        this.recordings = upsert(this.recordings, m.recording);
        this.emit("recording", m.recording);
        break;
      case "forceMuted": {
        const track = [...(this._me?.tracks.values() ?? [])].find((t) => t.sid === m.sid);
        void this._me?.forceMuted(m.sid);
        this.emit("forceMuted", track?.source, m.by ?? undefined);
        break;
      }
      case "unmuteRequested":
        this.emit("unmuteRequested", m.source, m.by ?? undefined);
        return;
    }
    this.changed();
  }

  // --- participants and tracks ---

  private find(identity: string): Participant | undefined {
    return identity === this._me?.identity ? this._me : this.participants.get(identity);
  }

  private findTrack(sid: string): RemoteTrack | undefined {
    for (const p of this.participants.values()) {
      const t = p.tracks.get(sid);
      if (t) return t;
    }
    return undefined;
  }

  private syncParticipants(list: ParticipantInfo[]): void {
    const present = new Set(list.map((p) => p.identity));
    for (const p of [...this.participants.values()]) {
      if (!present.has(p.identity)) this.removeParticipant(p);
    }
    for (const info of list) this.upsertParticipant(info);
  }

  private upsertParticipant(info: ParticipantInfo): void {
    if (info.identity === this._me?.identity) return;
    const known = this.participants.get(info.identity);
    if (known && known.sid !== info.sid) this.removeParticipant(known);
    let p = this.participants.get(info.identity);
    if (!p) {
      p = new RemoteParticipant(info);
      p.onvolume = () => this.assignMedia();
      this.participants.set(info.identity, p);
      this.emit("participantJoined", p);
    }
    this.updateParticipant(info);
  }

  private updateParticipant(info: ParticipantInfo): void {
    const p = this.find(info.identity);
    if (!p) return;
    p.setInfo(info);
    if (p instanceof RemoteParticipant) {
      const current = new Set(info.tracks.map((t) => t.sid));
      for (const sid of [...p.tracks.keys()]) if (!current.has(sid)) this.removeTrack(p, sid);
      for (const t of info.tracks) this.addTrack(p, t);
    }
    this.emit("participantUpdated", p);
  }

  private removeParticipant(p: RemoteParticipant): void {
    for (const sid of [...p.tracks.keys()]) this.removeTrack(p, sid);
    this.participants.delete(p.identity);
    this.activeSpeakers = this.activeSpeakers.filter((s) => s !== p);
    this.emit("participantLeft", p);
  }

  private addTrack(p: RemoteParticipant, info: TrackInfo): void {
    const known = p.tracks.get(info.sid);
    if (known) {
      if (known.muted !== info.muted) known.update({ muted: info.muted });
      return;
    }
    const track = new RemoteTrack(info);
    track.adaptive = this.options.adaptiveStream;
    track.ondemand = () => this.queueDemands();
    track.on("changed", () => this.changed());
    p.tracks.set(info.sid, track);
    this.assignMedia();
    this.emit("trackAdded", track, p);
  }

  private removeTrack(p: RemoteParticipant, sid: string): void {
    const track = p.tracks.get(sid);
    if (!track) return;
    p.tracks.delete(sid);
    this.demands.delete(sid);
    track.dispose();
    this.emit("trackRemoved", track, p);
  }

  /** Give every track the media of the slot it currently has. */
  private assignMedia(): void {
    const media = new Map<string, MediaStreamTrack>();
    for (const { slot, receiver } of this.subscriber.assigned()) {
      if (slot.sid) media.set(slot.sid, receiver.track);
    }
    for (const p of this.participants.values()) {
      for (const t of p.tracks.values()) t.receive(media.get(t.sid));
    }
    if (this.options.playAudio) {
      this.audio.update(this.subscriber.assigned(), (id) => this.participants.get(id));
    }
  }

  /** Layout changes come in bursts, so collect them. */
  private queueDemands(): void {
    this.demandTimer ??= setTimeout(() => this.sendDemands(), 50);
  }

  private sendDemands(): void {
    clearTimeout(this.demandTimer);
    this.demandTimer = undefined;
    if (this._state !== "connected") return;
    const tracks = [];
    for (const p of this.participants.values()) {
      for (const t of p.tracks.values()) {
        const demand = t.demand();
        if (!demand) continue;
        const key = JSON.stringify(demand);
        const last = this.demands.get(t.sid);
        // Not receiving video is what we start with.
        if (last === key || (last === undefined && t.kind === "video" && !demand.subscribed)) continue;
        this.demands.set(t.sid, key);
        tracks.push({ sid: t.sid, ...demand });
      }
    }
    if (tracks.length > 0) this.signal.send({ type: "subscriptions", tracks });
  }

  // --- notifications ---

  private setState(state: RoomState): void {
    if (this._state === state) return;
    this._state = state;
    this.emit("stateChanged", state);
    this.changed();
  }

  private changed(): void {
    this.version++;
    if (this.notifyQueued) return;
    this.notifyQueued = true;
    queueMicrotask(() => {
      this.notifyQueued = false;
      this.emit("changed");
    });
  }
}

export interface PathInfo {
  /** `relay` means through a TURN server. */
  transport: "udp" | "tcp" | "relay";
  /** Milliseconds. */
  rtt: number;
  /** Bits per second the browser thinks it can send. Only known when sending video. */
  availableBitrate?: number;
}

async function pathOf(pc: RTCPeerConnection | undefined): Promise<PathInfo | undefined> {
  if (!pc) return undefined;
  const stats = await pc.getStats();
  let path: PathInfo | undefined;
  let selected: unknown;
  stats.forEach((s: Record<string, unknown> & { type: string }) => {
    if (s.type === "transport") selected ??= s.selectedCandidatePairId;
  });
  stats.forEach((s: Record<string, unknown> & { type: string; id: string }) => {
    // Several pairs can be nominated at once. Firefox marks the one in use differently.
    if (s.type !== "candidate-pair" || !(selected ? s.id === selected : s.selected)) return;
    const local = stats.get(s.localCandidateId as string) as
      | { candidateType: string; protocol: "udp" | "tcp" }
      | undefined;
    path = {
      transport: local?.candidateType === "relay" ? "relay" : (local?.protocol ?? "udp"),
      rtt: Math.round(((s.currentRoundTripTime as number | undefined) ?? 0) * 1_000),
      availableBitrate: s.availableOutgoingBitrate as number | undefined,
    };
  });
  return path;
}

function upsert<T extends { id: string }>(list: T[], item: T): T[] {
  const i = list.findIndex((x) => x.id === item.id);
  return i < 0 ? [...list, item] : list.with(i, item);
}
