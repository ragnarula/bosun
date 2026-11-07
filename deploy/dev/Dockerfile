# One image for both the control plane and the node, built from the working
# tree so a test run uses the code being changed.
FROM rust:1.98-bookworm AS build
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release -p bosun && cp target/release/bosun /usr/local/bin/bosun

FROM debian:bookworm-slim
# The node's executor runs git, sh and pgrep; sessions clone over HTTPS.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates git procps \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /usr/local/bin/bosun /usr/local/bin/bosun
ENTRYPOINT ["bosun"]
