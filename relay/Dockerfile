FROM rust:1-slim AS build
# rquickjs-sys compiles QuickJS C code.
RUN apt-get update \
 && apt-get install -y --no-install-recommends gcc libc6-dev \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release

FROM debian:bookworm-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates \
 && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/shizuku-relay /usr/local/bin/relay
# Writable CWD for the runtime user: chat/state/activity files are written relative to it.
RUN mkdir -p /data && chown 10001:10001 /data
USER 10001:10001
WORKDIR /data
ENV PORT=10000
EXPOSE 10000
CMD ["relay"]
