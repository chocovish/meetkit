import type { DisconnectReason } from "./protocol.gen.js";

export class MeetKitError extends Error {
  override name = "MeetKitError";
}

/** The server turned us away, or ended the session. */
export class DisconnectedError extends MeetKitError {
  override name = "DisconnectedError";
  constructor(
    readonly reason: DisconnectReason,
    message?: string,
  ) {
    super(message ?? describe(reason));
  }
}

/** A camera, microphone or screen could not be opened. */
export class DeviceError extends MeetKitError {
  override name = "DeviceError";
  constructor(
    readonly kind: "denied" | "notFound" | "inUse" | "unsupported" | "cancelled" | "other",
    message: string,
    options?: ErrorOptions,
  ) {
    super(message, options);
  }
}

/** A sentence for people, in English. */
export function describe(reason: DisconnectReason): string {
  switch (reason) {
    case "clientLeft": return "You left.";
    case "duplicateIdentity": return "You joined from another window or device.";
    case "removed": return "A moderator removed you.";
    case "banned": return "You can't join this room.";
    case "denied": return "A moderator didn't let you in.";
    case "roomEnded": return "The room has ended.";
    case "roomFull": return "The room is full.";
    case "roomLocked": return "The room is locked.";
    case "serverShutdown": return "The server is restarting.";
    case "invalidToken": return "The access token is invalid or has expired.";
    case "unsupportedProtocol": return "This version of the app is not supported by the server.";
    case "connectionLost": return "The connection was lost.";
  }
}

/** Turn the browser's many error names into a few useful ones. */
export function deviceError(e: unknown, what: string): DeviceError {
  const name = e instanceof DOMException || e instanceof Error ? e.name : "";
  const options = { cause: e };
  switch (name) {
    case "NotAllowedError":
    case "SecurityError":
      return what === "screen"
        ? new DeviceError("cancelled", "Screen sharing was cancelled or not allowed.", options)
        : new DeviceError("denied", `Permission to use the ${what} was denied.`, options);
    case "NotFoundError":
    case "OverconstrainedError":
      return new DeviceError("notFound", `No ${what} was found.`, options);
    case "NotReadableError":
    case "AbortError":
      return new DeviceError("inUse", `The ${what} is in use by another app.`, options);
    case "TypeError":
      return new DeviceError("unsupported", `This browser can't use a ${what} here.`, options);
    default:
      return new DeviceError("other", `The ${what} could not be started.`, options);
  }
}
