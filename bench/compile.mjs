// Compares how long you wait for the compiler with the Rust server (crates/) and its port to Blood (blood/).
//   node bench/compile.mjs [--rounds 5] [--clean-rounds 2] [--only NAME[,NAME]] [--fast-rust] [--json FILE]
// Needs Docker and two images with the toolchains (or RUST_IMAGE and BLOOD_IMAGE). Run nothing else meanwhile.
//   docker build -f deploy/Dockerfile --target build -t meetkit-rust-build:dev .
//   docker build -f deploy/blood.Dockerfile --target build -t meetkit-blood-build:dev .
// It copies the sources into containers of its own and edits them there, never your files.
//
// What to know before comparing the numbers:
// - The servers are not the same size. The Rust one contains the recorder (AAC, Opus, fonts, pictures, S3) and
//   the queue in Redis: 285 packages, where meetkit-core alone needs 117. No Cargo feature turns that off.
// - Clean builds: Rust compiles AWS-LC, Opus and AAC from C and C++. Blood downloads AWS-LC ready-made and
//   compiles two small C files. No download is ever timed.
// - Development builds: Cargo.toml optimises them (opt-level 1, dependencies 3), as media code is too slow
//   otherwise. `blood build --dev` doesn't optimise at all. Without `--dev`, Blood makes a release build.
// - Release builds are the ones that are shipped: Rust with thin LTO and one codegen unit, Blood with --opt 3.
// - Rust 1.101 already links with LLD on x86-64 Linux, and Cargo.toml already asks for line tables only, so
//   those two well-known speedups are in the normal numbers. `--fast-rust` adds a variant with what is left:
//   workspace crates not optimised in development, as in Blood, and release builds that are incremental, without
//   LTO and with 16 codegen units. That release build is not the one that is shipped.
// - The files are inside Linux. Builds in a folder shared from Windows, or on Windows itself, take other times.
import { execFileSync } from "node:child_process";
import { writeFileSync } from "node:fs";
import { cpus } from "node:os";

const flags = {};
for (let i = 2; i < process.argv.length; i++) {
  const name = process.argv[i].replace(/^--/, "");
  flags[name] = name === "fast-rust" ? true : process.argv[++i];
}
const rounds = Number(flags.rounds ?? 5);
const cleanRounds = Number(flags["clean-rounds"] ?? Math.min(2, rounds));
const root = `${import.meta.dirname}/..`;
const DIR = "/work";
const CACHE = "/root/.cache/blood";

const rust = {
  image: process.env.RUST_IMAGE ?? "meetkit-rust-build:dev",
  sources: ["crates", "examples", "Cargo.toml", "Cargo.lock"],
  env: {},
  download: "cargo fetch --locked",
  clean: `rm -rf ${DIR}/target`,
  run: {
    dev: "cargo build --locked -p meetkit-server",
    release: "cargo build --locked --release -p meetkit-server",
    check: "cargo check --locked -p meetkit-server",
    // Media has no unit tests in Rust, so this one doesn't reach the edit. Any test of the crate takes as long
    // to build. It only calculates.
    test: "cargo test --locked -p meetkit-core --lib everyone_gets_something_before_anyone_gets_more",
  },
  binary: { dev: `${DIR}/target/debug/meetkit-server`, release: `${DIR}/target/release/meetkit-server` },
  tested: (out) => /test result: ok\. 1 passed/.test(out) && out.includes("Compiling meetkit-core"),
  size: `du -sm ${DIR}/target/debug`,
};
const VARIANTS = {
  rust,
  blood: {
    image: process.env.BLOOD_IMAGE ?? "meetkit-blood-build:dev",
    sources: ["blood"],
    env: {},
    // There is no lock file for `blood pkg fetch`, so a build has to fetch AWS-LC.
    download: "cd blood && blood build mk.main -o /out/dev --dev",
    // All of Blood's cache is here: checked code, objects, C objects, LTO. Only downloads stay, in v1/pkgs, as
    // Cargo's do. See docs/compiler-workflow.md in Blood's repository. The setup below checks that this is all.
    clean: `find ${CACHE} -mindepth 1 -maxdepth 1 ! -name v1 -exec rm -rf {} + ; find ${CACHE}/v1 -mindepth 1 -maxdepth 1 ! -name pkgs -exec rm -rf {} +`,
    run: {
      dev: "cd blood && blood build mk.main -o /out/dev --dev --offline",
      release: "cd blood && blood build mk.main -o /out/release --opt 3 --offline",
      check: "cd blood && blood check --offline",
      // Tests the very function that is edited. Blood remembers results, but not across a change to that.
      test: "cd blood && blood --format=compact test src/core/media_tests.blood -k 'a bad estimate alone' --offline",
    },
    binary: { dev: "/out/dev", release: "/out/release" },
    tested: (out) => /executed=1 passed=1 failed=0/.test(out) && !/cached=/.test(out),
    size: `du -sm --exclude=pkgs ${CACHE}`,
  },
};
if (flags["fast-rust"]) {
  VARIANTS["rust, fast"] = {
    ...rust,
    env: {
      CARGO_PROFILE_DEV_OPT_LEVEL: "0",
      CARGO_PROFILE_RELEASE_LTO: "off",
      CARGO_PROFILE_RELEASE_CODEGEN_UNITS: "16",
      CARGO_PROFILE_RELEASE_INCREMENTAL: "true",
    },
  };
}

/** The same small changes to both servers: file, text to replace (once in the file), and its replacement in round n. */
const EDITS = {
  // The answer of /healthz while the server stops.
  api: {
    rust: ["crates/server/src/api.rs", '"stopping")', (n) => `"stopping ${n}")`],
    blood: ["blood/src/server/api.blood", '"stopping")', (n) => `"stopping ${n}")`],
  },
  // How long congestion is remembered, some microseconds less, in the function that shares out bandwidth.
  media: {
    rust: ["crates/core/src/room/media.rs", "CONGESTED.2)", (n) => `CONGESTED.2 - Duration::from_micros(${n}))`],
    blood: ["blood/src/core/media.blood", "CONGESTED.memory)", (n) => `CONGESTED.memory - ${n})`],
  },
  // A new field in a message that clients send, which changes a type and its JSON.
  protocol: {
    rust: ["crates/protocol/src/messages.rs", "pub struct TrackDemand {", (n) => `pub struct TrackDemand {\n    #[serde(default)]\n    pub edit_${n}: u32,`],
    blood: ["blood/src/proto/messages.blood", "pub height: u32 = 0 }", (n) => `pub height: u32 = 0, pub edit_${n}: u32 = 0 }`],
  },
  // Text where a number or duration belongs.
  error: {
    rust: ["crates/core/src/room/media.rs", "CONGESTED.2)", (n) => `CONGESTED.2 - "${n}")`],
    blood: ["blood/src/core/media.blood", "CONGESTED.memory)", (n) => `CONGESTED.memory - "${n}")`],
  },
};

// In an order that keeps release files out of the size of the development cache.
const CASES = [
  { name: "clean release", kind: "release", clean: true },
  { name: "media release", kind: "release", edit: "media" },
  { name: "clean dev", kind: "dev", clean: true },
  { name: "unchanged dev", kind: "dev" },
  { name: "api dev", kind: "dev", edit: "api" },
  { name: "media dev", kind: "dev", edit: "media" },
  { name: "protocol dev", kind: "dev", edit: "protocol" },
  // The edit of "media dev", then until /healthz answers.
  { name: "media running", kind: "dev", edit: "media", start: true },
  { name: "media check", kind: "check", edit: "media" },
  { name: "media test", kind: "test", edit: "media" },
  // Until `cargo check` and `blood check` have reported it.
  { name: "error check", kind: "check", edit: "error", fails: true },
].filter((c) => !flags.only || flags.only.split(",").some((o) => c.name.includes(o)));
if (!CASES.length) throw new Error("--only matches no case");

const env = { ...process.env, MSYS_NO_PATHCONV: "1" };
const docker = (args, input) =>
  execFileSync("docker", args, { env, input, stdio: [input === undefined ? "ignore" : "pipe", "pipe", "pipe"], maxBuffer: 1 << 30 });
const containers = [];
process.on("exit", () => {
  for (const c of containers) {
    try {
      docker(["rm", "-f", "-v", c]);
    } catch (e) {
      console.error(`could not remove ${c}: ${e.message}`);
    }
  }
});
for (const s of ["SIGINT", "SIGTERM", "SIGHUP"]) process.on(s, () => process.exit(130));

const sh = (v, script, input) => docker(["exec", ...(input === undefined ? [] : ["-i"]), "-w", DIR, v.id, "bash", "-c", script], input).toString();
const clean = (v) => {
  sh(v, `${v.clean}; rm -rf /tmp/* /out/*`);
  v.hash = {};
  v.ready = new Set();
};
const hash = (v, kind) => sh(v, `sha256sum ${v.binary[kind]}`).split(" ")[0];

/** Runs a command and measures it inside the container, so that `docker exec` doesn't count. */
function timed(v, command, start) {
  const wait = `
    MEETKIT_RECORDING=off MEETKIT_PUBLIC_IP=127.0.0.1 ${start} --dev & pid=$!
    end=$((SECONDS + 60))
    until (exec 3<>/dev/tcp/127.0.0.1/7880 && printf 'GET /healthz HTTP/1.1\\r\\nHost: localhost\\r\\nConnection: close\\r\\n\\r\\n' >&3 \\
      && read -r -t 5 line <&3 && [[ $line == *" 200"* ]]) 2>/dev/null; do
      kill -0 $pid && [ $SECONDS -lt $end ] || return 1; sleep 0.01
    done`;
  const out = sh(v, `
    work() { (${command}) || return; ${start ? wait : ""}
    }
    sync
    read -r _ c0 < /sys/fs/cgroup/cpu.stat; t0=$EPOCHREALTIME
    work > /tmp/output 2>&1; code=$?
    t1=$EPOCHREALTIME; read -r _ c1 < /sys/fs/cgroup/cpu.stat
    [ -z "$pid" ] || { kill -9 $pid; wait $pid; } 2>/dev/null
    echo $t0 $t1 $c0 $c1 $code; cat /tmp/output`);
  const [first, ...rest] = out.split("\n");
  const [t0, t1, c0, c1, code] = first.split(" ").map(Number);
  return { secs: t1 - t0, cpu: (c1 - c0) / 1e6, code, out: rest.join("\n") };
}

function failed(v, what, out) {
  throw new Error(`${v.name}: ${what}\n${out.slice(-6_000)}`);
}

/** Builds what the next case starts from. Not measured. */
function prepare(v, kind) {
  if (kind !== "release" && v.ready.has("release")) clean(v);
  const r = timed(v, v.run[kind]);
  if (r.code) failed(v, `the ${kind} command fails without an edit`, r.out);
  v.ready.add(kind);
  if (v.binary[kind]) v.hash[kind] = hash(v, kind);
}

/** Changes a file in the container, starting from the original each time. Without `n`, puts it back. */
function edit(v, name, n) {
  const [file, from, to] = EDITS[name][v.language];
  const original = (v.files[file] ??= sh(v, `cat ${file}`));
  if (original.split(from).length !== 2) throw new Error(`${file} must contain this exactly once: ${from}`);
  sh(v, `cat > ${file}`, n === undefined ? original : original.replace(from, () => to(n)));
}

function setup(name, v) {
  Object.assign(v, { name, language: name.split(",")[0], id: `mkcompile-${process.pid}-${containers.length}`, files: {} });
  const vars = Object.entries(v.env).flatMap(([k, x]) => ["-e", `${k}=${x}`]);
  docker(["run", "-d", "--init", "--pull", "never", "--name", v.id, "--entrypoint", "sleep", ...vars, v.image, "infinity"]);
  containers.push(v.id);
  const skip = ["node_modules", "target", "recordings"].flatMap((x) => ["--exclude", x]);
  const tar = execFileSync("tar", ["-cf", "-", ...skip, ...v.sources], { cwd: root, maxBuffer: 1 << 30, stdio: ["ignore", "pipe", "inherit"] });
  docker(["exec", "-i", v.id, "sh", "-c", `mkdir -p ${DIR} /out && tar xf - --no-same-owner -C ${DIR} && touch /start`], tar);
  const r = timed(v, v.download);
  if (r.code) failed(v, "the setup fails", r.out);
  clean(v);
  if (v.language === "blood") {
    // Whatever the build wrote must be gone now, or clean builds would not be clean.
    const left = sh(v, `find / -xdev -newer /start -type f -size +0 ! -path '${CACHE}/v1/pkgs/*' ! -path '/etc/*' ! -name package.lock`).trim();
    if (left) failed(v, "cleaning leaves these files of a build", left);
  }
  docker(["network", "disconnect", "bridge", v.id]); // so nothing can be downloaded while the clock runs
  v.version = sh(v, v.language === "blood" ? "blood --version" : "rustc --version").trim();
}

let edits = 10; // every edit of a run is another one, so that no cache has seen it
function measure(v, c) {
  if (c.clean) clean(v);
  if (c.fails) prepare(v, c.kind); // from working code to an error, each time
  if (c.edit) edit(v, c.edit, ++edits);
  const r = timed(v, v.run[c.kind], c.start && v.binary[c.kind]);
  if (c.fails) {
    const file = EDITS[c.edit][v.language][0].split("/").pop();
    if (!r.code) failed(v, "the compiler accepts a type error", r.out);
    if (!r.out.includes(file)) failed(v, `fails, but not because of ${file}`, r.out);
    edit(v, c.edit);
  } else if (r.code) failed(v, `"${c.name}" fails`, r.out);
  if (c.kind === "test" && !v.tested(r.out)) failed(v, "the test did not run", r.out);
  if (v.binary[c.kind]) {
    const now = hash(v, c.kind);
    if (c.edit && now === v.hash[c.kind]) failed(v, `the edit for "${c.name}" didn't change the binary`, r.out);
    // Then a new hash after an edit proves nothing.
    if (!c.edit && !c.clean && now !== v.hash[c.kind]) v.note = "building the same code twice gives another binary, so the check that edits arrive proves nothing";
    v.hash[c.kind] = now;
    v.ready.add(c.kind);
  }
  return { secs: r.secs, cpu: r.cpu };
}

const mid = (l) => {
  const s = l.toSorted((a, b) => a - b);
  return (s[(s.length - 1) >> 1] + s[s.length >> 1]) / 2;
};
const short = (x) => x.toFixed(x < 10 ? 2 : 1);

const variants = Object.entries(VARIANTS);
for (const [name, v] of variants) {
  console.log(`preparing ${name}`);
  setup(name, v);
}
const all = [];
const sizes = {};
for (const c of CASES) {
  const results = Object.fromEntries(variants.map(([n]) => [n, []]));
  if (!c.clean) for (const [, v] of variants) prepare(v, c.kind);
  for (let r = 0; r < (c.clean ? cleanRounds : rounds); r++) {
    // The other way round every second time, so that a machine that warms up favours nobody.
    for (const [name, v] of r % 2 ? variants.toReversed() : variants) results[name].push(measure(v, c));
  }
  for (const [name, v] of variants) {
    if (c.edit) edit(v, c.edit);
    const size = (sizes[name] ??= {});
    if (v.binary[c.kind]) {
      // As built, and without symbols.
      size[`${c.kind} binary`] = sh(v, `cp ${v.binary[c.kind]} /tmp/b && strip /tmp/b && stat -c %s ${v.binary[c.kind]} /tmp/b`).trim().split("\n").map((b) => b / 2 ** 20);
    }
    if (c.kind === "dev") size[c.clean ? "cache after a clean dev build" : "cache after dev edits"] = [Number(sh(v, v.size).split("\t")[0])];
  }
  all.push({ case: c.name, results });
  console.log(`measured ${c.name}`);
  if (flags.json) {
    const versions = Object.fromEntries(variants.map(([n, v]) => [n, v.version]));
    writeFileSync(flags.json, JSON.stringify({ cpus: cpus().length, versions, rounds, cleanRounds, all, sizes }, null, 1));
  }
}

const print = (rows) => {
  const widths = rows[0].map((_, i) => Math.max(...rows.map((r) => r[i].length)));
  for (const r of rows) console.log(`  ${r.map((x, i) => x.padEnd(widths[i])).join("   ").trimEnd()}`);
};
const names = variants.map(([n]) => n);
console.log(`\n${variants.map(([n, v]) => `${n}: ${v.version}`).join("\n")}\n\nSeconds: median (fastest-slowest), CPU seconds`);
print([
  ["", ...names],
  ...all.map(({ case: name, results }) => [
    name,
    ...names.map((n) => {
      const secs = results[n].map((r) => r.secs);
      return `${short(mid(secs))} (${short(Math.min(...secs))}-${short(Math.max(...secs))}), ${short(mid(results[n].map((r) => r.cpu)))} CPU`;
    }),
  ]),
]);
const kinds = [...new Set(names.flatMap((n) => Object.keys(sizes[n] ?? {})))];
if (kinds.length) {
  console.log("\nMB (binaries: as built / stripped)");
  print([["", ...names], ...kinds.map((k) => [k, ...names.map((n) => (sizes[n][k] ?? []).map((x) => x.toFixed(1)).join(" / "))])]);
}
for (const [name, v] of variants) if (v.note) console.log(`\nNote on ${name}: ${v.note}`);
