import { signToken, verifyToken } from "./jwt.js";
import type {
  Grants,
  ModerationAction,
  ParticipantInfo,
  RecordingInfo,
  RecordingOptions,
  RoomConfig,
  RoomInfo,
  ServerStatus,
  WebhookEvent,
} from "./protocol.gen.js";

export type * from "./protocol.gen.js";

export interface Credentials {
  apiKey: string;
  apiSecret: string;
}

export interface TokenOptions {
  /** Your id for this person. Joining twice with the same one replaces the first. */
  identity: string;
  room: string;
  name?: string;
  metadata?: string;
  attributes?: Record<string, string>;
  /** Seconds until the token stops working for joining. Defaults to 6 hours. */
  ttl?: number;
  /** `role` is usually all you need. Without it people join meetings as speakers. */
  grants?: Omit<Grants, "room" | "roomJoin">;
}

/** Make a token for one participant. Do this on your server; never ship the secret. */
export function createToken(credentials: Credentials, o: TokenOptions): Promise<string> {
  if (!o.identity || !o.room) throw new TypeError("identity and room are required");
  return signToken(credentials, {
    sub: o.identity,
    exp: Math.floor(Date.now() / 1000) + (o.ttl ?? 6 * 3600),
    name: o.name,
    metadata: o.metadata,
    attributes: o.attributes,
    grants: { ...o.grants, room: o.room, roomJoin: true },
  });
}

export class MeetKitApiError extends Error {
  override name = "MeetKitApiError";
  constructor(
    readonly status: number,
    message: string,
  ) {
    super(message);
  }
}

/** Controls a MeetKit server from your backend. */
export class MeetKitServer {
  private readonly base: string;

  constructor(
    url: string,
    private readonly credentials: Credentials,
  ) {
    this.base = url.replace(/^ws/, "http").replace(/\/$/, "");
  }

  createToken(options: TokenOptions): Promise<string> {
    return createToken(this.credentials, options);
  }

  /** Rooms also appear by themselves when someone joins. Create one to change its settings. */
  createRoom(name: string, config: RoomConfig = {}): Promise<RoomInfo> {
    return this.call("POST", "/v1/rooms", { name, config });
  }

  listRooms(): Promise<RoomInfo[]> {
    return this.call("GET", "/v1/rooms");
  }

  /** `undefined` when there is no such room. */
  getRoom(room: string): Promise<RoomInfo | undefined> {
    return this.find(`/v1/rooms/${encodeURIComponent(room)}`);
  }

  /** Disconnects everyone and finishes recordings. Does nothing if the room is gone already. */
  async endRoom(room: string): Promise<void> {
    await this.call("DELETE", `/v1/rooms/${encodeURIComponent(room)}`).catch(ignoreMissing);
  }

  listParticipants(room: string): Promise<ParticipantInfo[]> {
    return this.call("GET", `/v1/rooms/${encodeURIComponent(room)}/participants`);
  }

  getParticipant(room: string, identity: string): Promise<ParticipantInfo | undefined> {
    const path = `${encodeURIComponent(room)}/participants/${encodeURIComponent(identity)}`;
    return this.find(`/v1/rooms/${path}`);
  }

  /** Anything a moderator can do. Returns the id of what was created, if anything. */
  async moderate(room: string, action: ModerationAction): Promise<string | undefined> {
    const path = `/v1/rooms/${encodeURIComponent(room)}/actions`;
    const { created } = await this.call<{ created: string | null }>("POST", path, action);
    return created ?? undefined;
  }

  async sendData(
    room: string,
    payload: Uint8Array | string,
    options: { topic?: string; to?: string[] } = {},
  ): Promise<void> {
    const bytes = typeof payload === "string" ? new TextEncoder().encode(payload) : payload;
    let binary = "";
    for (const b of bytes) binary += String.fromCharCode(b);
    const path = `/v1/rooms/${encodeURIComponent(room)}/data`;
    await this.call("POST", path, { payload: btoa(binary), ...options });
  }

  /**
   * Returns the recording's id. The video is made after the recording has ended, and the
   * `recording_ended` webhook tells you when it is ready.
   */
  async startRecording(room: string, options: RecordingOptions = {}): Promise<string> {
    return (await this.moderate(room, { type: "startRecording", options }))!;
  }

  async stopRecording(room: string, recordingId: string): Promise<void> {
    await this.moderate(room, { type: "stopRecording", recordingId });
  }

  /** Running, or finished since the server started. The webhook is the lasting record. */
  getRecording(id: string): Promise<RecordingInfo | undefined> {
    return this.find(`/v1/recordings/${encodeURIComponent(id)}`);
  }

  /**
   * Makes a video from a raw recording: one made with `mode: "raw"` or `keepRaw`, or one that was
   * cut off because a server crashed. `source` is the path of the raw file, or the id that
   * `startRecording` returned. If the recording had its own `storage`, pass that again.
   * `recording_ended` tells you when it is ready.
   */
  renderRecording(
    source: string,
    options: RecordingOptions = {},
    room?: string,
  ): Promise<RecordingInfo> {
    return this.call("POST", "/v1/render", { source, options, room });
  }

  listRecordings(room: string): Promise<RecordingInfo[]> {
    return this.call("GET", `/v1/rooms/${encodeURIComponent(room)}/recordings`);
  }

  /**
   * What the server is doing right now: calls, recordings, and videos that wait or are being made.
   * The lengths of the lists are the numbers.
   */
  getStatus(): Promise<ServerStatus> {
    return this.call("GET", "/v1/status");
  }

  /** Check that a webhook is genuine. Pass the body exactly as received, before parsing. */
  receiveWebhook(body: string, authorization: string | null | undefined): Promise<WebhookEvent> {
    return receiveWebhook(this.credentials, body, authorization);
  }

  private async find<T>(path: string): Promise<T | undefined> {
    return this.call<T>("GET", path).catch(ignoreMissing);
  }

  private async call<T>(method: string, path: string, body?: unknown): Promise<T> {
    const token = await signToken(this.credentials, {
      sub: "",
      exp: Math.floor(Date.now() / 1000) + 60,
      grants: { roomCreate: true, roomList: true, roomAdmin: true, roomRecord: true },
    });
    const response = await fetch(this.base + path, {
      method,
      headers: {
        authorization: `Bearer ${token}`,
        ...(body === undefined ? {} : { "content-type": "application/json" }),
      },
      body: body === undefined ? undefined : JSON.stringify(body),
      signal: AbortSignal.timeout(15_000),
    });
    const text = await response.text();
    if (!response.ok) {
      let message = `MeetKit answered ${response.status}`;
      try {
        message = (JSON.parse(text) as { error?: string }).error ?? message;
      } catch {
        // Not from MeetKit itself, for example a proxy's error page.
      }
      throw new MeetKitApiError(response.status, message);
    }
    return (text ? JSON.parse(text) : undefined) as T;
  }
}

function ignoreMissing(e: unknown): undefined {
  if (e instanceof MeetKitApiError && e.status === 404) return undefined;
  throw e;
}

/** Check that a webhook is genuine and read it. Throws if it isn't. */
export async function receiveWebhook(
  credentials: Credentials,
  body: string,
  authorization: string | null | undefined,
): Promise<WebhookEvent> {
  const claims = await verifyToken(credentials, authorization ?? "");
  const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(body));
  const hash = btoa(String.fromCharCode(...new Uint8Array(digest)));
  if (claims.sha256 !== hash) throw new Error("The webhook body does not match its signature");
  return JSON.parse(body) as WebhookEvent;
}
