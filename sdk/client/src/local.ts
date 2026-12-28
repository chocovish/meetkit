import { DeviceError } from "./errors.js";
import { Participant } from "./participant.js";
import type { ParticipantInfo, TrackSource } from "./protocol.gen.js";
import type { PublishOptions, Publisher } from "./publisher.js";
import type { SignalClient } from "./signal.js";
import {
  createCameraTrack,
  createMicrophoneTrack,
  createScreenTracks,
  type CaptureOptions,
  type LocalTrack,
  type ScreenShareOptions,
} from "./tracks.js";

/** What the participant needs from its room. */
interface Host {
  signal(): SignalClient;
  publisher: Publisher;
  changed(): void;
  deviceFailed(e: DeviceError, source: TrackSource): void;
}

/** You. */
export class LocalParticipant extends Participant<LocalTrack> {
  readonly isLocal = true;
  private busy: Promise<unknown> = Promise.resolve();

  /** @internal */
  constructor(
    info: ParticipantInfo,
    private host: Host,
  ) {
    super(info);
  }

  /**
   * Turn the camera on or off. The first time asks for permission and publishes it.
   * Throws a `DeviceError` if it can't be opened.
   */
  setCameraEnabled(on: boolean, capture?: CaptureOptions, publish?: PublishOptions): Promise<void> {
    return this.toggle("camera", on, capture, publish, createCameraTrack);
  }

  setMicrophoneEnabled(on: boolean, capture?: CaptureOptions, publish?: PublishOptions): Promise<void> {
    return this.toggle("microphone", on, capture, publish, createMicrophoneTrack);
  }

  /** Starting must happen in a click handler, or the browser refuses. */
  setScreenShareEnabled(on: boolean, options?: ScreenShareOptions, publish?: PublishOptions): Promise<void> {
    return this.serialised(async () => {
      if (!on) return this.stopScreenShare();
      if (this.screenShare) return;
      for (const t of await createScreenTracks(options)) await this.publish(t, publish);
    });
  }

  /** Publish a track you made yourself. */
  publishTrack(track: LocalTrack, options?: PublishOptions): Promise<void> {
    return this.serialised(() => this.publish(track, options));
  }

  /** Stop publishing and release the device. */
  unpublishTrack(track: LocalTrack): Promise<void> {
    return this.serialised(() => this.drop(track));
  }

  setHandRaised(raised: boolean): Promise<void> {
    return this.ask({ type: "raiseHand", raised });
  }

  /** Needs the `canUpdateMetadata` permission. */
  update(change: { name?: string; metadata?: string; attributes?: Record<string, string> }): Promise<void> {
    return this.ask({ type: "updateSelf", ...change });
  }

  /** Release every device. @internal */
  stopAll(): void {
    for (const t of this.tracks.values()) {
      t.onended = undefined;
      t.stop();
    }
    this.tracks.clear();
  }

  /** The server took a track away, for example after a role change. @internal */
  async removed(sid: string): Promise<void> {
    const track = [...this.tracks.values()].find((t) => t.sid === sid);
    if (track) await this.drop(track, false);
  }

  /** A moderator muted a track. @internal */
  async forceMuted(sid: string): Promise<void> {
    const track = [...this.tracks.values()].find((t) => t.sid === sid);
    await track?.setMuted(true);
    this.host.changed();
  }

  private async ask(m: Parameters<SignalClient["request"]>[0]): Promise<void> {
    await this.host.signal().request(m);
  }

  private toggle(
    source: "camera" | "microphone",
    on: boolean,
    capture: CaptureOptions | undefined,
    publish: PublishOptions | undefined,
    create: (o?: CaptureOptions) => Promise<LocalTrack>,
  ): Promise<void> {
    return this.serialised(async () => {
      const track = this.track(source);
      if (track) {
        if (on && capture) await track.restart(capture);
        await track.setMuted(!on);
        this.tellMuted(track);
      } else if (on) {
        await this.publish(await create(capture), publish);
      }
    });
  }

  private async publish(track: LocalTrack, options?: PublishOptions): Promise<void> {
    this.tracks.set(track.source, track);
    track.onended = () => void this.serialised(() => this.recover(track));
    this.host.changed();
    try {
      await this.host.publisher.publish(track, options);
      this.tellMuted(track);
    } catch (e) {
      this.tracks.delete(track.source);
      track.stop();
      throw e;
    } finally {
      this.host.changed();
    }
  }

  private async drop(track: LocalTrack, notify = true): Promise<void> {
    if (this.tracks.get(track.source) === track) this.tracks.delete(track.source);
    track.onended = undefined;
    await this.host.publisher.unpublish(track, notify);
    track.stop();
    this.host.changed();
  }

  private async stopScreenShare(): Promise<void> {
    for (const source of ["screenShare", "screenShareAudio"]) {
      const track = this.tracks.get(source);
      if (track) await this.drop(track);
    }
  }

  /** The device was unplugged, or the user pressed the browser's own "stop sharing". */
  private async recover(track: LocalTrack): Promise<void> {
    if (track.source === "screenShare" || track.source === "screenShareAudio") {
      return this.stopScreenShare();
    }
    try {
      await track.restart({ deviceId: undefined }).catch(async () => {
        // Webcams and Bluetooth headsets often drop out for a moment and come back.
        await new Promise((r) => setTimeout(r, 1_000));
        await track.restart({});
      });
    } catch (e) {
      await track.setMuted(true);
      this.tellMuted(track);
      if (e instanceof DeviceError) this.host.deviceFailed(e, track.source);
    }
  }

  private tellMuted(track: LocalTrack): void {
    if (track.sid) this.host.signal().send({ type: "setMuted", sid: track.sid, muted: track.muted });
    this.host.changed();
  }

  /** One change at a time, so quick clicks can't publish the same camera twice. */
  private serialised<T>(work: () => Promise<T>): Promise<T> {
    const run = this.busy.then(work);
    this.busy = run.catch(() => {});
    return run;
  }
}
