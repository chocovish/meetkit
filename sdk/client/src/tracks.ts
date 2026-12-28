import { Emitter } from "./emitter.js";
import { deviceError } from "./errors.js";
import type { Layer, TrackInfo, TrackKind, TrackSource } from "./protocol.gen.js";

export type TrackEvents = {
  /** Something about the track changed: muted, paused, or its media arrived or left. */
  changed: [];
};

/** What local and remote tracks have in common. */
export abstract class Track extends Emitter<TrackEvents> {
  readonly elements = new Set<HTMLMediaElement>();
  protected media?: MediaStreamTrack;
  private streams = new Map<HTMLMediaElement, MediaStream>();

  constructor(
    readonly kind: TrackKind,
    readonly source: TrackSource,
  ) {
    super();
  }

  abstract readonly muted: boolean;

  /** The browser's own track, for canvas, recording or analysis. Can change over time. */
  get mediaStreamTrack(): MediaStreamTrack | undefined {
    return this.media;
  }

  /** Show or play this track in an element. Creates one if you don't pass any. */
  attach<E extends HTMLMediaElement = HTMLMediaElement>(element?: E): E {
    const el = (element ?? document.createElement(this.kind)) as E;
    if (el instanceof HTMLVideoElement) {
      el.playsInline = true;
      // Sound is played separately, and browsers only autoplay silent video.
      el.muted = true;
    }
    el.autoplay = true;
    this.elements.add(el);
    this.connect(el);
    return el;
  }

  /** Stop showing the track, in one element or everywhere. */
  detach(element?: HTMLMediaElement): void {
    for (const el of element ? [element] : [...this.elements]) {
      if (!this.elements.delete(el)) continue;
      // Leave the element alone if someone has given it other content since.
      if (el.srcObject === this.streams.get(el)) el.srcObject = null;
      this.streams.delete(el);
    }
  }

  protected setMedia(media: MediaStreamTrack | undefined): void {
    if (this.media === media) return;
    this.media = media;
    for (const el of this.elements) this.connect(el);
    this.emit("changed");
  }

  private connect(el: HTMLMediaElement): void {
    if (!this.media) {
      if (el.srcObject === this.streams.get(el)) el.srcObject = null;
      this.streams.delete(el);
      return;
    }
    const stream = new MediaStream([this.media]);
    this.streams.set(el, stream);
    el.srcObject = stream;
    // Autoplay may be refused until the user interacts. For video that never matters.
    el.play().catch(() => {});
  }
}

export interface CaptureOptions {
  deviceId?: string;
  /** Video only. */
  width?: number;
  height?: number;
  frameRate?: number;
  /** `user` is the front camera of a phone, `environment` the back one. */
  facingMode?: "user" | "environment";
  /** Audio only. All three default to on. Turn them off for music. */
  echoCancellation?: boolean;
  noiseSuppression?: boolean;
  autoGainControl?: boolean;
}

function constraints(kind: TrackKind, o: CaptureOptions): MediaStreamConstraints {
  const deviceId = o.deviceId ? { exact: o.deviceId } : undefined;
  if (kind === "audio") {
    const { echoCancellation = true, noiseSuppression = true, autoGainControl = true } = o;
    return { audio: { deviceId, echoCancellation, noiseSuppression, autoGainControl } };
  }
  return {
    video: {
      deviceId,
      facingMode: deviceId ? undefined : o.facingMode,
      width: { ideal: o.width ?? 1280 },
      height: { ideal: o.height ?? 720 },
      frameRate: { ideal: o.frameRate ?? 30 },
    },
  };
}

async function capture(kind: TrackKind, options: CaptureOptions): Promise<MediaStreamTrack> {
  const what = kind === "audio" ? "microphone" : "camera";
  try {
    const stream = await navigator.mediaDevices.getUserMedia(constraints(kind, options));
    return stream.getTracks()[0]!;
  } catch (e) {
    throw deviceError(e, what);
  }
}

/** Your own camera, microphone or screen. */
export class LocalTrack extends Track {
  /** Set while published. */
  sid?: string;
  /** Called by the publisher when the browser's track changes. @internal */
  onreplaced?: (media: MediaStreamTrack | null) => Promise<void>;
  /** Called when the device was unplugged or the user ended screen sharing. @internal */
  onended?: () => void;

  private _muted = false;
  private busy: Promise<void> = Promise.resolve();

  constructor(
    source: TrackSource,
    media: MediaStreamTrack,
    /** Kept to open the device again. Unset for tracks you supply yourself. */
    private options?: CaptureOptions,
  ) {
    super(media.kind as TrackKind, source);
    this.adopt(media);
  }

  get muted(): boolean {
    return this._muted;
  }

  get deviceId(): string | undefined {
    return this.media?.getSettings().deviceId ?? this.options?.deviceId;
  }

  /** Muting a camera also turns it off, so its light goes out. */
  setMuted(muted: boolean): Promise<void> {
    return this.serialised(async () => {
      if (muted === this._muted) return;
      if (this.source === "camera" && this.options) {
        if (muted) {
          this.media?.stop();
          await this.onreplaced?.(null);
          this._muted = true;
          this.setMedia(undefined);
        } else {
          this.adopt(await capture(this.kind, this.options));
          this._muted = false;
          await this.onreplaced?.(this.media!);
        }
      } else {
        this._muted = muted;
        if (this.media) this.media.enabled = !muted;
      }
      this.emit("changed");
    });
  }

  /** Change camera or microphone, or its settings, without interrupting the call. */
  restart(options: CaptureOptions): Promise<void> {
    return this.serialised(async () => {
      this.options = { ...this.options, ...options };
      if (this._muted && this.source === "camera") return;
      // Many phones can't open two cameras at once, so close the old one first.
      this.media?.stop();
      const media = await capture(this.kind, this.options);
      media.enabled = !this._muted;
      this.adopt(media);
      await this.onreplaced?.(media);
    });
  }

  /** Send a track of your own instead, for example one with a virtual background. */
  replaceMedia(media: MediaStreamTrack): Promise<void> {
    return this.serialised(async () => {
      media.enabled = !this._muted;
      this.adopt(media);
      await this.onreplaced?.(media);
    });
  }

  /** Release the device. */
  stop(): void {
    this.media?.removeEventListener("ended", this.ended);
    this.media?.stop();
    this.detach();
  }

  private adopt(media: MediaStreamTrack): void {
    this.media?.removeEventListener("ended", this.ended);
    media.addEventListener("ended", this.ended);
    this.setMedia(media);
  }

  private ended = () => this.onended?.();

  /** One change at a time, so quick clicks can't overlap. */
  private serialised(work: () => Promise<void>): Promise<void> {
    const run = this.busy.then(work);
    this.busy = run.catch(() => {});
    return run;
  }
}

/** Open the camera, for a preview or to publish later. */
export async function createCameraTrack(options: CaptureOptions = {}): Promise<LocalTrack> {
  return new LocalTrack("camera", await capture("video", options), options);
}

/** Open the microphone. */
export async function createMicrophoneTrack(options: CaptureOptions = {}): Promise<LocalTrack> {
  return new LocalTrack("microphone", await capture("audio", options), options);
}

export interface ScreenShareOptions {
  /** Also share the sound of the tab or system, where the browser can. */
  audio?: boolean;
  /** `text` keeps slides and code sharp. `motion` keeps video smooth. */
  content?: "text" | "motion";
}

/** Let the user pick a screen, window or tab. Must be called from a click. */
export async function createScreenTracks(options: ScreenShareOptions = {}): Promise<LocalTrack[]> {
  const motion = options.content === "motion";
  let stream: MediaStream;
  try {
    stream = await navigator.mediaDevices.getDisplayMedia({
      video: { frameRate: { max: motion ? 30 : 15 }, width: { max: 1920 }, height: { max: 1080 } },
      // The room's own voices would come back as an echo if the browser captured them.
      audio: options.audio ? { echoCancellation: false, noiseSuppression: false } : false,
      ...(options.audio ? { systemAudio: "include", suppressLocalAudioPlayback: false } : {}),
    } as DisplayMediaStreamOptions);
  } catch (e) {
    throw deviceError(e, "screen");
  }
  return stream.getTracks().map((t) => {
    if (t.kind === "video") t.contentHint = motion ? "motion" : "detail";
    return new LocalTrack(t.kind === "video" ? "screenShare" : "screenShareAudio", t);
  });
}

export interface VideoSize {
  width: number;
  height: number;
}

/** Someone else's camera, microphone or screen. Attach it whenever you like. */
export class RemoteTrack extends Track {
  readonly sid: string;
  /** Simulcast sizes on offer, smallest first. */
  readonly layers: Layer[];
  /** The server stopped this video because your connection is too slow for it. */
  paused = false;
  /** Called when what should be received changed. @internal */
  ondemand?: () => void;
  /** @internal */
  adaptive = true;

  private _muted: boolean;
  private _subscribed?: boolean;
  private fixedSize?: VideoSize;
  private views = new Map<HTMLMediaElement, View>();

  constructor(info: TrackInfo) {
    super(info.kind, info.source);
    this.sid = info.sid;
    this.layers = info.layers;
    this._muted = info.muted;
  }

  get muted(): boolean {
    return this._muted;
  }

  /** Start or stop receiving, regardless of what is on screen. */
  setSubscribed(subscribed: boolean): void {
    this._subscribed = subscribed;
    this.ondemand?.();
  }

  /** Ask for a size yourself instead of measuring the elements. `undefined` measures again. */
  setPreferredSize(size: VideoSize | undefined): void {
    this.fixedSize = size;
    this.ondemand?.();
  }

  override attach<E extends HTMLMediaElement = HTMLMediaElement>(element?: E): E {
    const el = super.attach(element);
    if (this.kind === "video" && this.adaptive && !this.views.has(el)) {
      this.views.set(el, new View(el, () => this.ondemand?.()));
    }
    this.ondemand?.();
    return el;
  }

  override detach(element?: HTMLMediaElement): void {
    super.detach(element);
    for (const [el, view] of this.views) {
      if (this.elements.has(el)) continue;
      view.stop();
      this.views.delete(el);
    }
    this.ondemand?.();
  }

  /** What to ask the server for, or `undefined` for its default. @internal */
  demand(): (VideoSize & { subscribed: boolean }) | undefined {
    const subscribed = this._subscribed;
    if (this.kind === "audio") {
      return subscribed === undefined ? undefined : { subscribed, width: 0, height: 0 };
    }
    if (this.fixedSize) return { subscribed: subscribed ?? true, ...this.fixedSize };
    if (!this.adaptive) {
      return subscribed === undefined ? undefined : { subscribed, width: 1920, height: 1080 };
    }
    let size = { width: 0, height: 0 };
    for (const v of this.views.values()) {
      if (v.width * v.height > size.width * size.height) size = { width: v.width, height: v.height };
    }
    return { subscribed: subscribed ?? this.views.size > 0, ...size };
  }

  /** @internal */
  update(change: { muted?: boolean; paused?: boolean }): void {
    if (change.muted !== undefined) this._muted = change.muted;
    if (change.paused !== undefined) this.paused = change.paused;
    this.emit("changed");
  }

  /** @internal */
  receive(media: MediaStreamTrack | undefined): void {
    this.setMedia(media);
  }

  /** @internal */
  dispose(): void {
    this.ondemand = undefined;
    this.setMedia(undefined);
    this.detach();
  }
}

/** Tracks how large an element is on screen, in physical pixels. Zero while it can't be seen. */
class View {
  width = 0;
  height = 0;
  private visible = true;
  private timer?: ReturnType<typeof setTimeout>;
  private resize = new ResizeObserver(() => this.measure());
  private scroll = new IntersectionObserver(
    (entries) => {
      this.visible = entries.at(-1)!.isIntersecting;
      this.measure();
    },
    // Start a little early, so video is there when it scrolls into view.
    { rootMargin: "100px" },
  );

  constructor(
    private el: HTMLMediaElement,
    private changed: () => void,
  ) {
    this.resize.observe(el);
    this.scroll.observe(el);
    document.addEventListener("visibilitychange", this.measure);
    this.apply();
  }

  stop(): void {
    clearTimeout(this.timer);
    this.resize.disconnect();
    this.scroll.disconnect();
    document.removeEventListener("visibilitychange", this.measure);
  }

  private get shown(): boolean {
    const pip = document.pictureInPictureElement === this.el;
    return pip || (this.visible && document.visibilityState === "visible");
  }

  private measure = () => {
    clearTimeout(this.timer);
    // Growing is urgent. Hiding is not: people switch tabs and scroll back all the time.
    this.timer = setTimeout(this.apply, this.shown ? 100 : 2_000);
  };

  private apply = () => {
    // Beyond 2x nobody can see the difference.
    const scale = this.shown ? Math.min(devicePixelRatio || 1, 2) : 0;
    const width = Math.round(this.el.clientWidth * scale);
    const height = Math.round(this.el.clientHeight * scale);
    if (width === this.width && height === this.height) return;
    this.width = width;
    this.height = height;
    this.changed();
  };
}
