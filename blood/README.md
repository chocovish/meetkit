# MeetKit server in Blood

An experiment: `meetkit-server` rewritten in [Blood](https://github.com/anomalyco/blood) 0.0.28, to see what it
costs next to the Rust server. The npm packages work with it unchanged. Blood is an early pre-release, so use the Rust
server in production.

```
docker build -f deploy/blood.Dockerfile -t meetkit-blood:dev .
docker run --rm -p 7880:7880 -p 7881:7881 -p 7882:7882/udp -e MEETKIT_PUBLIC_IP=127.0.0.1 meetkit-blood:dev --dev
```

**Not included:** recording, HLS, the recording queue in Redis and the `render` command. The server answers as the Rust
server does with `MEETKIT_RECORDING=off`.

## What it costs

Medians of 3 rounds of 14 seconds, in turn on one machine (Docker on Windows, 12 CPU threads, 4 of them for the
server), recording off. All servers delivered the same video without gaps, except where marked. "Rust before" is
version 0.2.0 up to `5c9fc87`, "Rust" is `c21ee50`, which no longer wakes a thread for every UDP packet it sends. This
comparison is what brought that to light.

| CPU cores | Rust before | Rust | Blood |
|---|---|---|---|
| 1 to 1 | 0.050 | 0.040 | 0.035 |
| Meeting of 4 | 0.167 | 0.100 | 0.082 |
| 10 meetings of 4 | 1.12 | 0.80 | 0.65 |
| 1 speaker, 100 viewers | 0.96 | 0.36 | 0.28 |
| 4 speakers, 100 viewers | 1.16 (overloaded, small video) | 0.94 | 0.72 |

| Memory, MB | Rust before | Rust | Blood |
|---|---|---|---|
| Nobody there | 3.0 | 2.9 | 2.4 |
| 1 to 1 | 5.2 | 5.1 | 3.6 |
| Meeting of 4 | 8.7 | 8.4 | 4.9 |
| 10 meetings of 4 | 52 | 52 | 24 |
| 1 speaker, 100 viewers | 61 | 60 | 18 |
| 4 speakers, 100 viewers | 240 (overloaded) | 128 | 34 |

| Time in the server, meeting of 4 | Rust before | Rust | Blood |
|---|---|---|---|
| Sound, median / slowest 1 % | 0.21 / 0.73 ms | 0.18 / 0.52 ms | 0.17 / 0.62 ms |
| Video, median | 0.49 ms | 0.28 ms | 0.21 ms |

Blood builds for CPUs with AVX2 by default, Rust for any x86-64. How much that matters was not measured.

One speaker, more and more viewers, one round each with a trial version of the Rust change: video stayed in full quality
for all with 100 viewers on Rust before, 200 on Rust and 400 on Blood. The next step was twice as many, or 600 for Blood.

600 people without media, about 600 a second replaced by others: Rust before 3.0 cores and 640 MB, Blood 0.9 cores and
213 MB.

## How long you wait for the compiler

Seconds, medians of 5 (clean builds 2), by `bench/compile.mjs`. The first two columns are on Linux in Docker. The last
is the same Rust code on Windows itself, one clean build and 5 of the others.

| | Rust | Blood | Rust on Windows |
|---|---|---|---|
| Edit the HTTP API, build | 2.3 | 0.5 | 4.6 |
| Edit the media code, build | 1.7 | 0.4 | 4.0 |
| The same, until the server answers | 1.8 | 0.4 | |
| Edit a message type that everything uses, build | 5.8 | 1.2 | 10.6 |
| Edit the media code, only check it | 0.7 | 0.03 | 1.4 |
| Edit the media code, run one test | 0.4 | 0.3 | |
| Wait for a type error | 0.3 | 0.1 | |
| Edit the media code, release build | 33 | 1.3 | |
| Everything from nothing, development | 81 | 3.1 | 146 |
| Everything from nothing, release | 88 | 6.3 | |

| MB | Rust | Blood |
|---|---|---|
| Build folder after a development build | 1,137 | 61 |
| Release program | 19 | 5 |

The Rust server does more: it contains the recorder and the queue, 285 packages, and compiles Opus, AAC and AWS-LC from
C, where Blood downloads AWS-LC ready-made. That explains much of the clean builds, but little of the small edits.

Most of the 33 seconds come from settings for the smallest and fastest program. With incremental builds, 16 codegen units
and no LTO (`--fast-rust`), the Rust release build after an edit takes 1.4 seconds.

What Blood 0.0.28 lacks meanwhile: a formatter, a watch mode, and completion, rename and find references in the editor.
Its debugger works on Linux only. Blood runs on Windows, marked experimental, but this server doesn't build there yet:
use Docker or WSL 2.

## Tests

`blood test` runs 290. These also pass against the image:

```
MEETKIT_TEST_IMAGE=meetkit-blood:dev node --test --test-concurrency=1 e2e/meeting.test.mjs e2e/networks.test.mjs
node bench/compare.mjs rust=meetkit:dev blood=meetkit-blood:dev
node bench/compile.mjs
```

`networks.test.mjs` depends on timing and sometimes fails one of its 8 tests with either server: in 7 runs each, one
after the other, twice with Rust and once with Blood.

## Known limits

- Blood 0.0.28 keeps about 400 bytes for everyone who comes and goes, unless `BLOOD_RT_NOCACHE=1` is set. The image
  sets it. Blood's documentation calls it a switch for debugging. It costs no measurable CPU.
- A client with a valid token that joins and hangs up thousands of times a second fills the queue of a room's thread,
  which has no limit. The Rust server's queue has none either.
- Webhooks use HTTP/1.1 and no proxy. `RUST_LOG` takes one level for everything.
