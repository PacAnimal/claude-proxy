# syntax=docker/dockerfile:1
FROM rust:1-slim-bookworm AS build
RUN apt-get update && apt-get install -y --no-install-recommends pkg-config libssl-dev && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src src
COPY prompts prompts
RUN cargo build --release --locked

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates libssl3 && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 claude-proxy
COPY --from=build /src/target/release/claude-proxy /usr/local/bin/claude-proxy
USER claude-proxy
ENV CLAUDE_PROXY_CONFIG=/etc/claude-proxy/claude-proxy.toml
EXPOSE 8082
ENTRYPOINT ["claude-proxy"]
CMD ["serve"]
