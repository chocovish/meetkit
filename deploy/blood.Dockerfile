# The server written in Blood. Build from the meetkit folder:
#   docker build -f deploy/blood.Dockerfile -t meetkit-blood:dev .
FROM debian:trixie-slim AS build
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl clang lld llvm libc6-dev \
    cmake make golang-go perl git xz-utils && rm -rf /var/lib/apt/lists/*
RUN curl -fsSL https://blood-lang.org/install.sh -o /tmp/install.sh \
    && sh /tmp/install.sh --version 0.0.28
ENV PATH="/root/.blood/bin:${PATH}"
WORKDIR /src
COPY blood/ .
RUN blood build mk.main -o /meetkit-server --opt 3 && strip /meetkit-server

FROM debian:trixie-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/* \
    && useradd --uid 10001 --create-home meetkit
COPY --from=build /meetkit-server /usr/local/bin/
# Without this, Blood 0.0.28 keeps a little memory for everyone who comes and goes. It costs no measurable CPU.
ENV BLOOD_RT_NOCACHE=1
USER meetkit
EXPOSE 7880 7881 7882/udp
ENTRYPOINT ["meetkit-server"]
