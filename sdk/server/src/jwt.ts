import type { Claims } from "./protocol.gen.js";

interface Credentials {
  apiKey: string;
  apiSecret: string;
}

const text = new TextEncoder();

function toBase64Url(bytes: Uint8Array): string {
  let binary = "";
  for (const b of bytes) binary += String.fromCharCode(b);
  return btoa(binary).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

function fromBase64Url(s: string): Uint8Array<ArrayBuffer> {
  return Uint8Array.from(atob(s.replace(/-/g, "+").replace(/_/g, "/")), (c) => c.charCodeAt(0));
}

function key(secret: string, use: "sign" | "verify"): Promise<CryptoKey> {
  const algorithm = { name: "HMAC", hash: "SHA-256" };
  return crypto.subtle.importKey("raw", text.encode(secret), algorithm, false, [use]);
}

const HEADER = toBase64Url(text.encode(JSON.stringify({ alg: "HS256", typ: "JWT" })));

export async function signToken(c: Credentials, claims: Omit<Claims, "iss">): Promise<string> {
  const payload = toBase64Url(text.encode(JSON.stringify({ iss: c.apiKey, ...claims })));
  const signed = `${HEADER}.${payload}`;
  const signature = await crypto.subtle.sign("HMAC", await key(c.apiSecret, "sign"), text.encode(signed));
  return `${signed}.${toBase64Url(new Uint8Array(signature))}`;
}

export async function verifyToken(c: Credentials, token: string): Promise<Claims> {
  const [header, payload, signature, extra] = token.replace(/^Bearer /, "").split(".");
  if (!header || !payload || !signature || extra !== undefined) throw new Error("Not a token");
  const valid = await crypto.subtle.verify(
    "HMAC",
    await key(c.apiSecret, "verify"),
    fromBase64Url(signature),
    text.encode(`${header}.${payload}`),
  );
  // HMAC is the only algorithm used here, whatever the header claims.
  if (!valid) throw new Error("The token's signature is wrong");
  const claims = JSON.parse(new TextDecoder().decode(fromBase64Url(payload))) as Claims;
  if (claims.iss !== c.apiKey) throw new Error("The token was signed with another API key");
  if (claims.exp * 1000 < Date.now()) throw new Error("The token has expired");
  return claims;
}
