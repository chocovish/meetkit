// Checks the documentation and the skill: every TypeScript example must compile against the built SDKs, every link must
// lead somewhere, and every action and event must be listed. Needs `npm run build` first.

import assert from "node:assert/strict";
import { existsSync, readdirSync, readFileSync } from "node:fs";
import { dirname, join, relative, resolve } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import ts from "typescript";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const markdownIn = (folder) =>
  readdirSync(join(root, folder), { recursive: true })
    .filter((f) => f.endsWith(".md") && !f.includes("node_modules"))
    .map((f) => join(root, folder, f));
const pages = [
  join(root, "README.md"),
  ...markdownIn("docs"),
  ...markdownIn("skills"),
  ...["client", "react", "server"].map((sdk) => join(root, "sdk", sdk, "README.md")),
];
const name = (file) => relative(root, file).replaceAll("\\", "/");
const read = (file) => readFileSync(file, "utf8").replaceAll("\r\n", "\n");

/** Names that examples use without explaining them, because the reader has their own. */
const SURROUNDINGS = `
import type { LocalTrack, Room, Track } from "@meetkit/client";
import type { MeetKitServer, StorageOptions } from "@meetkit/server";
import type { FC } from "react";
declare global {
  const meetkit: MeetKitServer, room: Room, storage: StorageOptions;
  const user: { id: string; name: string }, meeting: { id: string; hostId: string };
  const fetchToken: () => Promise<string>, testToken: string;
  const recordingId: string, webhookUrl: string, deviceId: string;
  const videoElement: HTMLVideoElement, shareButton: HTMLButtonElement;
  const router: { push(path: string): void }, toast: (text: string) => void;
  const showFloatingEmoji: (emoji: string, from?: string) => void;
  const drawEffects: (camera: MediaStreamTrack, canvas: HTMLCanvasElement) => void;
  const Meeting: FC, Stage: FC, Avatar: FC<{ name: string }>;
  const requireLogin: import("express").Handler;
  const findMeeting: (id: string) => Promise<{ id: string; ownerId: string; memberIds: string[] } | undefined>;
  interface SavedRecording { id: string; status: string; progress?: number | null }
}
`;
const SHIMS = `
declare module "*.css";
declare module "@/lib/app";
declare module "@/lib/meetkit" { export const meetkit: import("@meetkit/server").MeetKitServer; }
declare module "@/lib/servers" {
  export const meetkitAt: (url: string) => import("@meetkit/server").MeetKitServer;
  export const serverOf: (meetingId: string) => Promise<string>;
}
declare module "express" {
  export interface Request { body: any; params: { id: string }; user: { id: string; name: string }; headers: { authorization?: string } }
  export interface Response { json(body: unknown): void; status(code: number): Response; sendStatus(code: number): void }
  export type Handler = (req: Request, res: Response) => unknown;
  interface App { use(...h: unknown[]): void; get(path: string, ...h: Handler[]): void; post(path: string, ...h: Handler[]): void; listen(port: number): void }
  const express: { (): App; text(o?: object): Handler; json(): Handler; static(folder: string): Handler };
  export default express;
}
`;

/** The code blocks of a page, with the line each begins on. */
function examples(file) {
  const blocks = [];
  let open;
  read(file).split("\n").forEach((line, i) => {
    const fence = /^( *)```(\w*)/.exec(line);
    if (!fence) open?.lines.push(line.slice(open.indent));
    else if (open) {
      blocks.push({ ...open, code: open.lines.join("\n") });
      open = undefined;
    } else open = { language: fence[2], indent: fence[1].length, line: i + 2, lines: [] };
  });
  assert.equal(open, undefined, `${name(file)}: a code block isn't closed`);
  return blocks;
}

test("every TypeScript example compiles", () => {
  const virtual = new Map();
  const origin = new Map();
  const add = (path, text) => virtual.set(join(root, path).replaceAll("\\", "/"), text);
  add("docs-check/surroundings.d.ts", SURROUNDINGS);
  add("docs-check/shims.d.ts", SHIMS);
  let count = 0;
  for (const page of pages) {
    for (const { language, code, line } of examples(page)) {
      if (language !== "ts" && language !== "tsx") continue;
      // Examples of one page may import each other, so those that name their file get it.
      const named = /^\/\/ (\S+)\.tsx?\n/.exec(code)?.[1].replaceAll(/[[\]]/g, "_");
      const path = `docs-check/${name(page).replaceAll(/\W/g, "_")}/${named ?? `line${line}`}.${language}`;
      add(path, `${code}\nexport {};\n`);
      origin.set(join(root, path).replaceAll("\\", "/"), { page, line });
      count++;
    }
  }
  const options = {
    target: ts.ScriptTarget.ES2023,
    module: ts.ModuleKind.ESNext,
    moduleResolution: ts.ModuleResolutionKind.Bundler,
    lib: ["lib.es2023.d.ts", "lib.dom.d.ts", "lib.dom.iterable.d.ts"],
    jsx: ts.JsxEmit.ReactJSX,
    types: ["node", "react"],
    strict: true,
    noUncheckedIndexedAccess: true,
    skipLibCheck: true,
    noEmit: true,
  };
  const host = ts.createCompilerHost(options);
  const { fileExists, readFile, getSourceFile, directoryExists } = host;
  const slashed = (f) => f.replaceAll("\\", "/");
  host.fileExists = (f) => virtual.has(slashed(f)) || fileExists(f);
  host.readFile = (f) => virtual.get(slashed(f)) ?? readFile(f);
  host.directoryExists = (d) => slashed(d).includes("/docs-check") || directoryExists(d);
  host.getSourceFile = (f, version, ...rest) =>
    virtual.has(slashed(f)) ? ts.createSourceFile(f, virtual.get(slashed(f)), version) : getSourceFile(f, version, ...rest);

  const program = ts.createProgram([...virtual.keys()], options, host);
  const problems = ts.getPreEmitDiagnostics(program).map((d) => {
    const from = d.file && origin.get(slashed(d.file.fileName));
    const line = d.file ? d.file.getLineAndCharacterOfPosition(d.start).line : 0;
    const where = from ? `${name(from.page)}:${from.line + line}` : (d.file?.fileName ?? "");
    return `${where} ${ts.flattenDiagnosticMessageText(d.messageText, "\n")}`;
  });
  assert.ok(count > 80, `only ${count} examples were found`);
  assert.deepEqual(problems, []);
});

/** The anchors GitHub gives the headings of a page. */
function anchors(file) {
  const text = read(file).replaceAll(/^ *```[\s\S]*?^ *```/gm, "");
  return new Set(
    [...text.matchAll(/^#+ (.+)$/gm)].map(([, h]) =>
      h.replaceAll(/\[([^\]]*)\]\([^)]*\)/g, "$1").trim().toLowerCase().replaceAll(/[^\p{L}\p{N}\s_-]/gu, "").replaceAll(" ", "-"),
    ),
  );
}

test("every link leads somewhere", () => {
  const problems = [];
  for (const page of pages) {
    const text = read(page).replaceAll(/^ *```[\s\S]*?^ *```/gm, "");
    const links = [...text.matchAll(/\]\(([^)\s]+)\)/g), ...text.matchAll(/<(https:[^>\s]+)>/g)].map((m) => m[1]);
    for (const link of links) {
      const own = /^https:\/\/github\.com\/chocovish\/meetkit\/(?:blob|tree)\/main\/(.*)$/.exec(link);
      if (/^\w+:/.test(link) && !own) continue; // other websites
      const [path, anchor] = (own ? own[1] : link).split("#");
      const target = path ? resolve(own ? root : dirname(page), path) : page;
      if (!existsSync(target)) problems.push(`${name(page)}: ${link} doesn't exist`);
      else if (anchor && !anchors(target).has(anchor)) problems.push(`${name(page)}: ${link} has no such heading`);
    }
  }
  assert.deepEqual(problems, []);
});

test("every action, event and setting is documented", () => {
  const types = read(join(root, "sdk/client/src/protocol.gen.ts"));
  const type = (wanted) => {
    const start = types.search(new RegExp(`export (type|interface) ${wanted}\\b`));
    assert.ok(start >= 0, `${wanted} isn't in protocol.gen.ts any more`);
    const next = types.indexOf("\nexport ", start + 1);
    return types.slice(start, next < 0 ? undefined : next).replaceAll(/\/\*[\s\S]*?\*\//g, "");
  };
  const documented = (page, words) => {
    const text = read(join(root, page));
    return words.filter((w) => !text.includes(w)).map((w) => `${page} doesn't mention ${w}`);
  };
  const actions = [...type("ModerationAction").matchAll(/"?type"?: "(\w+)"/g)].map((m) => `\`${m[1]}\``);
  const events = [...type("WebhookKind").matchAll(/"(\w+)"/g)].map((m) => `\`${m[1]}\``);
  const settings = [...type("RoomConfig").matchAll(/(\w+)\??: /g)].map((m) => `\`${m[1]}\``);
  const roomEvents = [...read(join(root, "sdk/client/src/room.ts")).matchAll(/^ {2}(\w+): \[/gm)].map((m) => `\`${m[1]}\``);
  for (const list of [actions, events, settings, roomEvents]) assert.ok(list.length > 5, `found only ${list}`);
  assert.deepEqual(
    [
      ...documented("docs/api.md", actions),
      ...documented("docs/api.md", settings),
      ...documented("docs/server-sdk.md", events),
      ...documented("docs/client-sdk.md", roomEvents),
    ],
    [],
  );
});
