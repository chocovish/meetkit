# Build from the meetkit folder:  docker build -f deploy/Dockerfile -t meetkit .
FROM rust:1-slim-trixie AS build
# nasm gives the H.264 encoder its fast paths. Without it recording costs several times the CPU.
RUN apt-get update && apt-get install -y --no-install-recommends nasm g++ make cmake && rm -rf /var/lib/apt/lists/*
# `--build-arg FEATURES=x264` makes better pictures at the same size, but you may not give the image
# to others. See docs/recording.md.
ARG FEATURES=""
RUN if [ "$FEATURES" = x264 ]; then apt-get update \
    && apt-get install -y --no-install-recommends libx264-dev libclang-dev clang pkg-config; fi
WORKDIR /src
COPY . .
# No cache mounts here: Railway only takes ones that name your service's id.
RUN cargo build --release --locked -p meetkit-server -p meetkit-bot ${FEATURES:+--features meetkit-server/$FEATURES} \
    && mkdir /out && cp target/release/meetkit-server target/release/meetkit-load /out/

# Load generator, for benchmarks only:  --target load
FROM debian:trixie-slim AS load
COPY --from=build /out/meetkit-load /usr/local/bin/
ENTRYPOINT ["meetkit-load"]

# Fonts for names in recordings: Latin, Greek, Cyrillic, Arabic, Hebrew and the scripts of South and
# South-East Asia. For Chinese, Japanese and Korean see docs/recording.md. Recordings only use upright
# sans fonts, so leave out the rest and save 30 MB.
FROM debian:trixie-slim AS fonts
RUN apt-get update && apt-get install -y --no-install-recommends fonts-noto-core \
    && mkdir /fonts && cp /usr/share/doc/fonts-noto-core/copyright /fonts/ \
    && cd /usr/share/fonts/truetype/noto && cp NotoSans*.ttf /fonts/ \
    && cd /fonts && rm -f ./*Italic.ttf NotoSansDisplay* NotoSansMono* NotoSansSignWriting* \
       NotoSansCuneiform* NotoSansEgyptian*

FROM debian:trixie-slim AS server
ARG FEATURES=""
RUN if [ "$FEATURES" = x264 ]; then apt-get update \
      && apt-get install -y --no-install-recommends libx264-164 && rm -rf /var/lib/apt/lists/*; fi \
    && useradd --uid 10001 --create-home meetkit \
    && mkdir /recordings && chown meetkit /recordings
COPY --from=fonts /fonts /usr/share/fonts/noto
# Hosts hand over volumes that belong to root. Take over the folder, then give up root.
COPY --chmod=755 <<'EOF' /usr/local/bin/start
#!/bin/sh
if [ "$(id -u)" = 0 ]; then
  chown meetkit "$MEETKIT_RECORDING_DIR" || true
  exec setpriv --reuid=meetkit --regid=meetkit --init-groups meetkit-server "$@"
fi
exec meetkit-server "$@"
EOF
COPY --from=build /out/meetkit-server /usr/local/bin/
ENV MEETKIT_RECORDING_DIR=/recordings
EXPOSE 7880 7881 7882/udp
ENTRYPOINT ["start"]
