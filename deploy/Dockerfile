# Build from the meetkit folder:  docker build -f deploy/Dockerfile -t meetkit .
FROM rust:1-slim-trixie AS build
# nasm gives the H.264 encoder its fast paths. Without it recording costs several times the CPU.
RUN apt-get update && apt-get install -y --no-install-recommends nasm g++ make && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p meetkit-server -p meetkit-bot \
    && mkdir /out && cp target/release/meetkit-server target/release/meetkit-load /out/

# Load generator, for benchmarks only:  --target load
FROM debian:trixie-slim AS load
COPY --from=build /out/meetkit-load /usr/local/bin/
ENTRYPOINT ["meetkit-load"]

FROM debian:trixie-slim AS server
# Fonts for names in recordings. Noto covers Latin, Greek, Cyrillic, Arabic, Hebrew and the
# scripts of South and South-East Asia. For Chinese, Japanese and Korean see docs/recording.md.
RUN apt-get update \
    && apt-get install -y --no-install-recommends fonts-noto-core \
    && rm -rf /var/lib/apt/lists/* /usr/share/doc/* \
    && useradd --uid 10001 --create-home meetkit \
    && mkdir /recordings && chown meetkit /recordings
COPY --from=build /out/meetkit-server /usr/local/bin/
USER meetkit
ENV MEETKIT_RECORDING_DIR=/recordings
EXPOSE 7880 7881 7882/udp
ENTRYPOINT ["meetkit-server"]
