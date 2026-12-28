import type { ConnectionQuality, ParticipantInfo, Permissions, Role, TrackSource } from "./protocol.gen.js";
import type { RemoteTrack, Track } from "./tracks.js";

/** Someone in the room. Fields change over time; listen on the room to know when. */
export abstract class Participant<T extends Track = Track> {
  /** By `sid` for others, by source for yourself. */
  readonly tracks = new Map<string, T>();
  isSpeaking = false;
  /** 0 to 1. */
  audioLevel = 0;
  connectionQuality: ConnectionQuality = "excellent";
  protected info: ParticipantInfo;

  constructor(info: ParticipantInfo) {
    this.info = info;
  }

  abstract readonly isLocal: boolean;

  get sid(): string { return this.info.sid; }
  /** Your own id for this person, from their token. */
  get identity(): string { return this.info.identity; }
  get name(): string { return this.info.name; }
  get metadata(): string | undefined { return this.info.metadata; }
  get attributes(): Readonly<Record<string, string | undefined>> { return this.info.attributes; }
  get role(): Role { return this.info.role; }
  get permissions(): Permissions { return this.info.permissions; }
  get joinedAt(): Date { return new Date(this.info.joinedAt); }
  get hidden(): boolean { return this.info.hidden; }
  /** When the hand went up, or `undefined` while it is down. */
  get handRaisedAt(): Date | undefined {
    return this.info.handRaisedAt === undefined ? undefined : new Date(this.info.handRaisedAt);
  }

  track(source: TrackSource): T | undefined {
    for (const t of this.tracks.values()) if (t.source === source) return t;
    return undefined;
  }

  get camera(): T | undefined { return this.track("camera"); }
  get microphone(): T | undefined { return this.track("microphone"); }
  get screenShare(): T | undefined { return this.track("screenShare"); }

  get isCameraOn(): boolean { return this.isOn("camera"); }
  get isMicrophoneOn(): boolean { return this.isOn("microphone"); }
  get isScreenShareOn(): boolean { return this.isOn("screenShare"); }

  private isOn(source: TrackSource): boolean {
    const t = this.track(source);
    return t !== undefined && !t.muted;
  }

  /** @internal */
  setInfo(info: ParticipantInfo): void {
    this.info = info;
  }
}

export class RemoteParticipant extends Participant<RemoteTrack> {
  readonly isLocal = false;
  private _volume = 1;
  /** @internal */
  onvolume?: () => void;

  /** Playback volume from 0 to 1, for you alone. */
  get volume(): number { return this._volume; }
  set volume(v: number) {
    this._volume = Math.min(1, Math.max(0, v));
    this.onvolume?.();
  }
}
