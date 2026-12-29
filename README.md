# MeetKit

Meetings, webinars and recording for your own app. The server is written in Rust and is one small container:
no database, no Redis, and no browser for recording. You build the frontend on top with the SDKs.

- **Meetings:** camera, microphone and screen sharing, active speaker, video sizes that follow each tile and
  connection, chat with history and private messages, reactions, raised hands, waiting room, locked rooms, hosts
  and co-hosts, muting, removing and banning.
- **Webinars:** backstage, going live, promoting attendees without reconnecting them, questions with votes, polls,
  slow mode, and HLS for audiences too big for direct connections.
- **Recording** to MP4, ready seconds after the end: everyone in a grid, whoever is talking, one person
  throughout, slides with the presenter, and more. Change the layout while it runs. Upload straight to S3.
- **Networks:** UDP, TCP where UDP is blocked, and your TURN relay for the strictest ones. Connections recover by
  themselves.

## Quick start

### 1. Start the server

With [Docker](https://docs.docker.com/get-started/get-docker/), the
[prebuilt image](https://hub.docker.com/r/vishalghosh28/meetkit) has everything in it:

```sh
docker run --rm --name meetkit -p 7880:7880 -p 7881:7881 -p 7882:7882/udp -e MEETKIT_PUBLIC_IP=127.0.0.1 vishalghosh28/meetkit --dev
```

The server is ready when <http://localhost:7880/healthz> says `ok`. Ctrl+C stops it. Recordings are deleted with the
container, unless you add `-v meetkit-recordings:/recordings`.

`--dev` uses a key that everyone knows: `devkey` with the secret `secret`. For anything others can reach, see
[deployment](docs/deployment.md).

### 2. Try the example pages

You need Node 20 or newer. In a second terminal:

```sh
git clone https://github.com/chocovish/meetkit.git
cd meetkit
npm install
npm run build
npm run dev -w meetkit-example-web
```

Open <http://localhost:5173> in two windows and join the same room, once as host. `/webinar.html` is the webinar.

### Without Docker

To build the server yourself, you need [Rust](https://rustup.rs) 1.91 or newer, a C++ compiler and
[CMake](https://cmake.org/download/). On Windows, the C++ build tools for Visual Studio have both, but CMake is only
found from their "Developer PowerShell". Then run this in the cloned folder instead of step 1:

```sh
cargo run --release -p meetkit-server -- --dev
```

Recording needs the OpenH264 library. If your system doesn't have it (`libopenh264-8` on Debian), the first start
downloads Cisco's build, about 1 MB, to `.cache/meetkit` in your home folder.

## Using it in your project

1. **Run the server** from the [prebuilt image](https://hub.docker.com/r/vishalghosh28/meetkit) or
   `deploy/Dockerfile`: [on bunny.net](deploy/bunny/README.md), [on Railway](deploy/railway/README.md) or
   [anywhere else](docs/deployment.md).
2. **Your backend signs a token** for each person and says what they may do, with
   [`@meetkit/server`](https://www.npmjs.com/package/@meetkit/server) or
   [any language](docs/api.md#tokens).
3. **Your frontend joins** with [`@meetkit/react`](https://www.npmjs.com/package/@meetkit/react) or
   [`@meetkit/client`](https://www.npmjs.com/package/@meetkit/client).
4. **Webhooks** tell your backend who came, who left and when a recording is ready.

The packages are [on npm](https://www.npmjs.com/org/meetkit). To release a new version, raise the version of
all three together (`@meetkit/react` names the exact `@meetkit/client` it needs), run `npm install && npm run build`, then
`npm publish -w @meetkit/client -w @meetkit/react -w @meetkit/server`.

In a Rust program you can also skip the separate server: [examples/embed.rs](examples/embed.rs) runs MeetKit inside
an existing Axum app.

## Documentation

| | |
|---|---|
| [Frontend](docs/frontend.md) | Browser and React SDK |
| [Backend API](docs/api.md) | Tokens, HTTP API, webhooks |
| [Recording](docs/recording.md) | Layouts, modes, storage, licences |
| [Webinars](docs/webinars.md) | Roles, going live, big audiences |
| [Deployment](docs/deployment.md) | Hosts, ports, networks |
| [Configuration](docs/configuration.md) | All settings |
| [Moving from LiveKit](docs/moving-from-livekit.md) | What replaces what |

## What it costs to run

Measured in Docker on an AMD Ryzen 5 9600X, with four people whose 720p cameras show a lot of movement. One core is
100 % of one CPU thread. Everything is one process, so the call is included in each row.

| | CPU cores | Memory |
|---|---|---|
| The call, not recorded | 0.17 | 9 MB |
| Grid, 1080p at 30 fps | 0.65 | 110 MB |
| Current speaker, 1080p at 30 fps | 0.50 | 76 MB |
| `source`: one person's video as it was sent | 0.18 | 13 MB |
| `raw`: everything, to render later | 0.14 to 0.19 | 10 MB |

The same four Chrome cameras, recorded as a 1080p grid at 30 fps by LiveKit and by MeetKit:

| | CPU cores | Memory | File |
|---|---|---|---|
| LiveKit server, Redis and egress | 1.3 | 1,020 MB | 2.7 Mbit/s |
| MeetKit | 0.28 | 103 MB | 2.9 Mbit/s |

The container image is about 128 MB unpacked. LiveKit's egress image is 4.8 GB. A webinar's HLS stream was 2.6
seconds behind on a local network, and direct connections 40 to 60 ms.

To measure on your own machine, use `bench/run.sh` and `bench/egress.mjs`.

## Folders

| | |
|---|---|
| `crates/protocol` | Messages, tokens and roles. The TypeScript types are generated from it. |
| `crates/core` | Rooms and media. Use this to build MeetKit into a Rust program. |
| `crates/recorder` | Decoding, layouts, encoding, MP4, HLS, storage |
| `crates/openh264` | Finds the OpenH264 library, or downloads it from Cisco |
| `crates/server` | The `meetkit-server` program |
| `crates/bot` | Test participants and the load generator |
| `sdk/client`, `sdk/react`, `sdk/server` | The npm packages |
| `examples/` | A meeting page, a webinar page and the Rust example |
| `bench/`, `e2e/` | Measurements and browser tests |

## Tests

```sh
cargo test --workspace
npm test
npm run test:browser
```

The browser tests need Chrome, Edge, FFmpeg, `cargo build` and, for `docker.test.mjs`, the image `meetkit:dev`.
Run `recording.test.mjs` by itself: it checks timing to a few hundredths of a second. The S3 tests only run when
`MEETKIT_TEST_S3` has the address of a MinIO server with its default login.

Not tested so far: Safari, iPhones, real mobile networks, and live deployments on bunny.net and Railway.

## Not included

One room spread over several servers, mobile SDKs, phone dial-in, streaming to YouTube, end-to-end encryption, and
VP9 or AV1.

## Licence

MeetKit is available under [MIT](LICENSE-MIT) or [Apache 2.0](LICENSE-APACHE), whichever you prefer. Some libraries
it uses have their own terms, and H.264 is covered by patents. See
[encoders and licences](docs/recording.md#encoders-and-licences).
