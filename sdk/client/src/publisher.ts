import { watchConnection } from "./connection.js";
import type { Layer, PublishTrack, ServerMessage, VideoCodec } from "./protocol.gen.js";
import { enableAudioRepair, enableSilenceSuppression, limitTransport, preferCodecs, type Transport } from "./sdp.js";
import type { SignalClient } from "./signal.js";
import type { LocalTrack } from "./tracks.js";

type Answer = Extract<ServerMessage, { type: "publisherAnswer" }>;

export interface PublishOptions {
  name?: string;
  /** Send several sizes so each viewer gets a fitting one. On by default for cameras. */
  simulcast?: boolean;
  /** Bits per second for the largest size. */
  maxBitrate?: number;
}

interface Published {
  track: LocalTrack;
  options: PublishOptions;
  transceiver: RTCRtpTransceiver;
  layers: Layer[];
}

/** A transceiver left over from an unpublished track. */
interface Spare {
  transceiver: RTCRtpTransceiver;
  source: string;
}

function bitrateFor(width: number, height: number, screen: boolean): number {
  const pixels = width * height;
  if (screen) return pixels > 1280 * 720 ? 2_500_000 : 1_500_000;
  if (pixels > 1280 * 720) return 3_000_000;
  if (pixels > 960 * 540) return 1_700_000;
  if (pixels > 640 * 360) return 900_000;
  if (pixels > 320 * 180) return 500_000;
  return 160_000;
}

/** Simulcast sizes for a camera: full, half and quarter, as far as they make sense. */
export function encodingsFor(
  width: number,
  height: number,
  screen: boolean,
  options: PublishOptions,
): { encodings: RTCRtpEncodingParameters[]; layers: Layer[] } {
  const longSide = Math.max(width, height);
  const count = (options.simulcast ?? !screen) ? (longSide >= 960 ? 3 : longSide >= 480 ? 2 : 1) : 1;
  const rids = ["q", "h", "f"].slice(3 - count);
  const layers = rids.map((rid, i): Layer => {
    const scale = 2 ** (count - 1 - i);
    const w = Math.floor(width / scale);
    const h = Math.floor(height / scale);
    const top = i === count - 1 && options.maxBitrate;
    return {
      rid: count > 1 ? rid : "",
      width: w,
      height: h,
      maxBitrate: top || bitrateFor(w, h, screen),
    };
  });
  const encodings = layers.map((l, i): RTCRtpEncodingParameters => ({
    ...(l.rid ? { rid: l.rid } : {}),
    active: true,
    maxBitrate: l.maxBitrate,
    scaleResolutionDownBy: 2 ** (count - 1 - i),
  }));
  return { encodings, layers };
}

/** The connection that carries your media to the server. */
export class Publisher {
  /** The connection needs repair. */
  onfailed: () => void = () => {};

  private pc?: RTCPeerConnection;
  private published = new Map<LocalTrack, Published>();
  private spares: Spare[] = [];
  private busy: Promise<unknown> = Promise.resolve();
  private answer?: (a: Answer) => void;
  /** Tell the server that this offer replaces everything before it. */
  private fresh = false;

  constructor(
    private signal: () => SignalClient,
    private config: () => RTCConfiguration,
    private codecs: () => VideoCodec[],
    private transport: Transport,
  ) {}

  get connection(): RTCPeerConnection | undefined {
    return this.pc;
  }

  get tracks(): LocalTrack[] {
    return [...this.published.keys()];
  }

  onAnswer(a: Answer): void {
    this.answer?.(a);
  }

  publish(track: LocalTrack, options: PublishOptions = {}): Promise<void> {
    return this.serialised(async () => {
      const added = await this.add(track, options);
      await this.negotiate([added]);
    });
  }

  /** `notify` is false when the server took the track down itself. */
  unpublish(track: LocalTrack, notify = true): Promise<void> {
    return this.serialised(async () => {
      const p = this.published.get(track);
      if (!p) return;
      this.published.delete(track);
      track.onreplaced = undefined;
      await p.transceiver.sender.replaceTrack(null).catch(() => {});
      this.spares.push({ transceiver: p.transceiver, source: track.source });
      if (track.sid && notify) this.signal().send({ type: "unpublish", sid: track.sid });
      track.sid = undefined;
    });
  }

  /** Only send the sizes someone is watching. */
  async setWantedLayers(sid: string, rids: string[]): Promise<void> {
    const p = [...this.published.values()].find((p) => p.track.sid === sid);
    if (!p) return;
    const params = p.transceiver.sender.getParameters();
    let changed = false;
    params.encodings.forEach((e, i) => {
      const active = rids.includes(p.layers[i]?.rid ?? "");
      changed ||= (e.active ?? true) !== active;
      e.active = active;
    });
    if (changed) await p.transceiver.sender.setParameters(params).catch(() => {});
  }

  /** Find a new network path, keeping the connection. */
  restartIce(): Promise<void> {
    return this.serialised(async () => {
      if (this.pc) await this.negotiate([], true);
    });
  }

  /** Start over with a new connection and the same tracks. */
  rebuild(): Promise<void> {
    return this.serialised(async () => {
      this.close();
      if (this.published.size === 0) return;
      this.fresh = true;
      const again = [...this.published.values()];
      this.published.clear();
      const added = [];
      for (const { track, options } of again) {
        // The server is about to report the old tracks as gone. Don't mistake them for these.
        track.sid = undefined;
        added.push(await this.add(track, options));
      }
      await this.negotiate(added);
    });
  }

  close(): void {
    this.pc?.close();
    this.pc = undefined;
    this.spares = [];
  }

  /** Close and forget all tracks. */
  reset(): void {
    this.close();
    for (const t of this.published.keys()) {
      t.onreplaced = undefined;
      t.sid = undefined;
    }
    this.published.clear();
    this.fresh = false;
  }

  private open(): RTCPeerConnection {
    const pc = new RTCPeerConnection(this.config());
    watchConnection(pc, () => this.pc === pc, { lost: () => this.onfailed() });
    pc.onicecandidate = (e) => {
      if (e.candidate?.candidate) {
        const { candidate } = e.candidate;
        this.signal().send({ type: "candidate", target: "publisher", candidate });
      }
    };
    return pc;
  }

  private async add(track: LocalTrack, options: PublishOptions): Promise<Published> {
    const pc = (this.pc ??= this.open());
    const media = track.mediaStreamTrack;
    const video = track.kind === "video";
    const { width = 1280, height = 720 } = media?.getSettings() ?? {};
    const screen = track.source === "screenShare";
    const { encodings, layers } = encodingsFor(width, height, screen, options);

    const spare = this.spares.findIndex(
      (s) => s.source === track.source && s.transceiver.sender.getParameters().encodings.length ===
        (video ? encodings.length : 1),
    );
    let transceiver: RTCRtpTransceiver;
    if (spare >= 0) {
      transceiver = this.spares.splice(spare, 1)[0]!.transceiver;
      await transceiver.sender.replaceTrack(media ?? null);
      const params = transceiver.sender.getParameters();
      params.encodings.forEach((e, i) => {
        e.active = true;
        if (video) Object.assign(e, { ...encodings[i], rid: e.rid });
      });
      await transceiver.sender.setParameters(params).catch(() => {});
    } else {
      transceiver = pc.addTransceiver(media ?? track.kind, {
        direction: "sendonly",
        sendEncodings: video ? encodings : [{ maxBitrate: options.maxBitrate ?? 32_000 }],
      });
      if (video) preferCodecs(transceiver, this.codecs());
    }
    const p = { track, options, transceiver, layers: video ? layers : [] };
    this.published.set(track, p);
    track.onreplaced = (m) => transceiver.sender.replaceTrack(m);
    return p;
  }

  private async negotiate(added: Published[], iceRestart = false): Promise<void> {
    const pc = this.pc!;
    const { sdp } = await pc.createOffer({ iceRestart });
    const offer = { type: "offer", sdp: enableAudioRepair(sdp!) } as const;
    await pc.setLocalDescription(offer);
    const tracks = added.map((p): PublishTrack => ({
      mid: p.transceiver.mid!,
      source: p.track.source,
      name: p.options.name,
      muted: p.track.muted,
      layers: p.layers,
    }));
    const answered = new Promise<Answer>((resolve) => (this.answer = resolve));
    try {
      const fresh = this.fresh;
      await this.signal().request({ type: "publish", sdp: offer.sdp, tracks, fresh });
      const answer = await answered;
      if (this.pc !== pc) return;
      const reply = limitTransport(enableSilenceSuppression(answer.sdp), this.transport);
      await pc.setRemoteDescription({ type: "answer", sdp: reply });
      this.fresh = false;
      for (const t of answer.tracks) {
        const p = added.find((p) => p.transceiver.mid === t.mid);
        if (p) p.track.sid = t.sid;
      }
    } catch (e) {
      if (this.pc === pc && pc.signalingState === "have-local-offer") {
        await pc.setLocalDescription({ type: "rollback" }).catch(() => {});
      }
      for (const p of added) {
        this.published.delete(p.track);
        p.track.onreplaced = undefined;
        await p.transceiver.sender.replaceTrack(null).catch(() => {});
      }
      throw e;
    }
  }

  private serialised<T>(work: () => Promise<T>): Promise<T> {
    const run = this.busy.then(work);
    this.busy = run.catch(() => {});
    return run;
  }
}
