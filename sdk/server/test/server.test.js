import assert from "node:assert/strict";
import { createHash, createHmac } from "node:crypto";
import { test } from "node:test";
import { createToken, receiveWebhook } from "../dist/index.js";

const credentials = { apiKey: "key", apiSecret: "secret" };
const b64 = (s) => Buffer.from(s).toString("base64url");

/** Independent of the SDK's own signing code. */
function jwt(claims, secret = "secret") {
  const signed = `${b64(JSON.stringify({ alg: "HS256", typ: "JWT" }))}.${b64(JSON.stringify(claims))}`;
  return `${signed}.${createHmac("sha256", secret).update(signed).digest("base64url")}`;
}

test("tokens carry the identity, room and role", async () => {
  const token = await createToken(credentials, {
    identity: "ann",
    room: "a",
    name: "Añn 你好",
    grants: { role: "host" },
  });
  const [header, payload, signature] = token.split(".");
  const expected = createHmac("sha256", "secret").update(`${header}.${payload}`).digest("base64url");
  assert.equal(signature, expected);
  const claims = JSON.parse(Buffer.from(payload, "base64url"));
  assert.equal(claims.iss, "key");
  assert.equal(claims.name, "Añn 你好");
  assert.deepEqual(claims.grants, { role: "host", room: "a", roomJoin: true });
});

test("webhooks are only accepted when genuine", async () => {
  const body = JSON.stringify({ id: "1", event: "room_started" });
  const sha256 = createHash("sha256").update(body).digest("base64");
  const exp = Math.floor(Date.now() / 1000) + 60;
  const good = jwt({ iss: "key", exp, sha256 });
  assert.equal((await receiveWebhook(credentials, body, good)).event, "room_started");

  const refused = (b, auth) => assert.rejects(receiveWebhook(credentials, b, auth));
  await refused(body + " ", good);
  await refused(body, jwt({ iss: "key", exp, sha256 }, "other"));
  await refused(body, jwt({ iss: "key", exp: exp - 120, sha256 }));
  await refused(body, jwt({ iss: "key", exp }));
  await refused(body, undefined);
});
