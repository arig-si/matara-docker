# syntax=docker/dockerfile:1
FROM rust:1.100.0-slim-trixie AS build
ARG TARGETARCH
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src src
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=matara-docker-target-${TARGETARCH},target=/src/target,sharing=locked \
    cargo build --locked --release \
 && cp target/release/matara-docker /matara-docker

FROM debian:trixie-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --from=build /matara-docker /usr/local/bin/matara-docker
# Root, for the Docker socket: whoever holds the socket holds the machine anyway.
ENTRYPOINT ["/usr/local/bin/matara-docker"]
