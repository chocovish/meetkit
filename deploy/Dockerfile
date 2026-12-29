# Build from the meetkit folder:  docker build -f deploy/Dockerfile -t meetkit .
FROM rust:1-slim-trixie AS build
RUN apt-get update && apt-get install -y --no-install-recommends g++ make cmake && rm -rf /var/lib/apt/lists/*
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
# Whoever passes the image on has to include these. The AAC encoder's licence insists on it.
RUN cp LICENSE-* /usr/local/cargo/registry/src/ && cd /usr/local/cargo/registry/src \
    && find . -maxdepth 5 -type f \( -iname 'LICEN*' -o -iname 'NOTICE*' -o -iname 'COPYING*' \) -print0 \
    | tar czf /out/licenses.tar.gz --null -T -

# Load generator, for benchmarks only:  --target load
FROM debian:trixie-slim AS load
RUN apt-get update && apt-get install -y --no-install-recommends libopenh264-8 && rm -rf /var/lib/apt/lists/*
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

# With Debian's OpenH264, the server doesn't have to download it from Cisco at every start.
FROM debian:trixie-slim AS server
ARG FEATURES=""
RUN if [ "$FEATURES" = x264 ]; then x264=libx264-164; fi \
    && apt-get update && apt-get install -y --no-install-recommends libopenh264-8 $x264 \
    && rm -rf /var/lib/apt/lists/* \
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
COPY --from=build /out/licenses.tar.gz /usr/share/doc/meetkit/
COPY --from=build /out/meetkit-server /usr/local/bin/
ENV MEETKIT_RECORDING_DIR=/recordings
EXPOSE 7880 7881 7882/udp
ENTRYPOINT ["start"]
