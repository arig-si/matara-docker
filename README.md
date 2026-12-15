# matara-docker

> Looking to install and use Matara? Start at the [quickstart](https://arig-si.github.io/getting-started/quickstart/). This repository is one of Matara's components; the `matara` command downloads and runs it for you.

> Found a bug or have an idea for this component? Open an issue in [arig-si/matara-ce](https://github.com/arig-si/matara-ce/issues). This repository does not take issues; report security problems privately through its Security tab.

Connecting matara-docker to an existing Matara? See [Install and run](#install-and-run). Changing matara-docker? See [Development](#development).

matara-docker runs Matara Work Items in Docker containers on one machine. It
reads Matara's requested state, starts and stops runner containers, and
reports their observed state. Each runner reports its own session and heartbeat
to Matara. The Matara concepts guide explains Floors, Stations, and Work
Items. [Matara concepts](https://github.com/arig-si/matara#concepts)

## Install and run

For a new local stack, install the Matara CLI and run `matara docker up`. This
starts Matara and matara-docker and configures their network and credentials.
[Matara CLI](https://github.com/arig-si/matara-cli)

If you already run Matara, start matara-docker with access to the local
Docker daemon and join it to the Docker network that can reach Matara. For a
standalone installation, pull the release image.

```sh
docker pull ghcr.io/arig-si/matara-docker:0.3.0
```

To build it locally, clone this repository and run
`docker build -t ghcr.io/arig-si/matara-docker:0.3.0 .` from the checkout.

Issue a runtime token with `bin/runtime-token OWNER_EMAIL FILE` in Matara's
release environment with database access. Keep a private copy of the token file
on the Docker host.
[Matara startup and token setup](https://github.com/arig-si/matara#run-matara-with-docker-compose)

Set `MATARA_URL` to the address that containers use to reach Matara,
`MATARA_DOCKER_NETWORK` to the existing network name, and
`MATARA_DOCKER_RUNNER_IMAGE` to the matarunner image for the installed Matara release. Set
`RUNTIME_TOKEN_PATH` to the absolute path of the token file on the Docker host.
Use a different `MATARA_DOCKER_INSTANCE` value for each install on the same host.

```sh
docker run -d --name matara-docker --network "${MATARA_DOCKER_NETWORK:?}" \
  --mount type=bind,src=/var/run/docker.sock,dst=/var/run/docker.sock \
  --mount "type=bind,src=${RUNTIME_TOKEN_PATH:?},dst=/run/secrets/runtime-token,readonly" \
  -e MATARA_URL="${MATARA_URL:?}" \
  -e MATARA_TOKEN_FILE=/run/secrets/runtime-token \
  -e MATARA_DOCKER_INSTANCE=local \
  -e MATARA_DOCKER_NETWORK="${MATARA_DOCKER_NETWORK:?}" \
  -e MATARA_DOCKER_RUNNER_IMAGE="${MATARA_DOCKER_RUNNER_IMAGE:?}" \
  ghcr.io/arig-si/matara-docker:0.3.0
```

Stopping matara-docker leaves its runners running.

## Station images

Start from a compatible base, install the tools and dependencies your Station needs,
and set the image in the Floor Revision's `runtime.docker.image`. For example, this
image can run a Station with the tools available in Debian plus Git.

```dockerfile
FROM debian:stable-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends git ca-certificates \
 && rm -rf /var/lib/apt/lists/*
```

matara-docker supplies the Runner, both harness adapters and their private Node
from the installed release's matarunner image. The matarunner image also supplies
the default Station tools when the Revision omits an image. Updating Matara
selects the new payload for newly created containers. Already running Runners
keep their payload, and you can keep using the same Station image. The Runtime
preserves the Station's PATH.
[matarunner](https://github.com/arig-si/matarunner)

Matara starts the Runner itself. The image's `ENTRYPOINT` and `CMD` do not run.
Move any preparation they perform, such as starting services, to the Station
setup script. Matara mounts volumes at `/home/matarunner` and `/work`, hiding
files the image places there.

A Station image needs:

- Linux on the donor's architecture, either amd64 or arm64.
- A Debian-stable-compatible glibc loader, libstdc++ and libgcc. Alpine's stock
  musl userland is outside this release's supported image contract.
- Executable `/bin/sh`, Git on the Station's PATH, and a writable `/tmp`.
- Trusted CA certificates for HTTPS connections that use the Station trust store.
  The connection itself checks HTTPS trust and reachability.

The Runtime starts the Runner with numeric UID and GID `1000:1000` even when the
image has no matching user account. Its working directory is `/work` and
`HOME=/home/matarunner`. Both paths are writable Work Item volumes. The Runtime
uses `/bin/sh` if the image does not specify an absolute `SHELL`. It
reserves `/opt/matara` for the release payload and `/run/matara/token` for the
launch credential. A Station image that declares a volume inside the payload tree
fails preflight and Matara holds the Work Item with that reason.

## Configuration

| Variable | Value |
|---|---|
| `MATARA_URL` | Matara's base URL as the supervisor and runners reach it, e.g. `https://matara.example.com` (required) |
| `MATARA_TOKEN_FILE` | File containing a Matara runtime token (required) |
| `MATARA_DOCKER_NETWORK` | Docker network the runners join (required) |
| `MATARA_DOCKER_RUNNER_IMAGE` | Release-matched matarunner payload donor and default Station image (required) |
| `MATARA_DOCKER_INSTANCE` | Unique name for this install on the machine, used for the `matara.instance` label (required) |
| `MATARA_DOCKER_COMPOSE_PROJECT` | Optional Compose project for labels and name prefixes |
| `MATARA_DOCKER_POLL_SECONDS` | Pass interval in seconds, default 5 |
| `MODEL_PROXY_URL`, `MODEL_PROXY_KEY_FILE` | Optional pair. The runner receives the URL and key as environment variables |
| `MATARA_DOCKER_LOG` | Log filter, default `info` |
| `DOCKER_HOST` | Local Docker socket URL, default `unix:///var/run/docker.sock` |

After image preflight, matara-docker reports the launch generation as running and
sends that same positive integer as the JSON `run` field when minting the Runner
token. Once Docker has created the container and pinned its volumes, one pre-start
archive upload sets the work and home root ownership and installs the token at
`/run/matara/token`. The file is owned by UID 1000 with mode 0400. The private `MATARUNNER_RUNNER_TOKEN_FILE` setting gives the runner the
file path. The runner receives Matara's base URL, the launch generation, the supplying Station ID,
and the Work Item ID through `MATARA_URL`, `MATARA_RUN`, `MATARA_STATION_ID`, and
`MATARA_WORK_ITEM_ID`, respectively.

## Docker resources

Containers carry the `matara.instance`, `matara.role`, `matara.floor`, `matara.work-item`, `matara.spec`,
`matara.image` and `matara.image-id` labels. Work Item volumes carry the instance, Floor and item labels.
Launch helpers and payload caches carry separate role labels. Item cleanup leaves payload caches
available for other Runners.

Runner names use `<prefix>-run-<station name>-<last 8 of the item id>`. The prefix is the Compose project
when set, otherwise the instance. The Station part uses lowercase letters, digits and hyphens, with a
32-character limit. The named volumes end in `-work` and `-home` and mount at `/work` and `/home/matarunner`.
A restart adopts a running container under its existing name and reuses its item's volumes by label and suffix.
Docker merges the archive directory entries into the two mount roots in place and retains existing files.

The daemon keeps one payload volume per install, layout version, and donor image ID. A trusted
donor helper verifies and publishes `v1/` by renaming a completed staging directory under a volume
lock. The first use after a Runtime restart revalidates the publication and reuses it when intact.
Each Station mounts the cache at `/opt/matara` read-only with Docker copy-up disabled. Warm launches
check the cache volume identity without scanning the payload. The supervisor retains the installed
donor's cache even while idle and removes this installation's superseded caches once no Docker
container, including stopped containers, references them.

Another Runtime could resolve the same release donor, verify and publish its `/opt/matara/v1` tree
once per artifact, mount it read-only at the same path, and apply the same probe and rejection
protocol using its own storage and process controls.

Runners use UID and GID 1000, all capabilities dropped, `no-new-privileges`, 2 GiB of memory and one CPU.
They receive named volumes and have no host mounts or Docker socket. Their shared network lets them reach Matara
and the optional model proxy.

With `MATARA_DOCKER_COMPOSE_PROJECT` set, the usual Compose labels group runners as
`runner-<station name>` services in Docker Desktop and `docker compose ps -a`. Compose considers these
containers orphans because the services are absent from the Compose file. Stop matara-docker before
`docker compose down --remove-orphans` to remove the containers and network while retaining their volumes.

## Reconciliation

Every pass reads Docker first, then paginates the Floors and each Floor's runs under `/runtime/v1`, using a
runtime bearer token. It reconciles the containers and volumes and reports changes. When the Docker
snapshot fails, the pass still reads Floors and runs and logs the results. All writes and Docker actions
wait for a successful snapshot.

- Resolves the release donor and the Station image to local immutable image IDs. An item waits while a
  missing image is pulled in the background. A failed pull is reported as a start failure. Pulls can be retried
  after one minute, subject to the item's crash backoff.
- Starts items whose desired state is running when due, and leaves idle runners up. A launch uses
  `max(state.run + 1, desired_state.run)` for both the running report and the runner's generation.
  A missing state counts as run 0, so the first launch uses run 1 when the desired state starts at run 0.
- Replaces an up or paused runner when Matara raises `desired_state.run` above `state.run`. It keeps the logs and
  volumes and starts the replacement if the item is due.
- Checks the Station platform and runs a networkless, credentialless image probe. A definitive compatibility
  failure reports `image_incompatible` with a reason, and Matara holds the Work Item. A retry checks the image
  again. Item volumes stay available while held.
- Reports infrastructure launch failures and unexpected container exits as crashes, keeps the logs of an exited container, and
  removes it. Restart backoff starts at 10 seconds and doubles up to five minutes. Ten quiet minutes clear the
  crash count. Held items stay down until a retry. An exit while held, or after Matara has raised
  `desired_state.run` above `state.run`, does not count as a crash.
- Removes the runner and its volumes when the item's desired state is stopped, then reports stopped. It also removes
  resources for items or Floors that Matara no longer lists. If a Floor's run list cannot be read, its runners
  stay as they are.

## Development

`cargo fmt`, `cargo clippy -- -D warnings` and `cargo test` run locally. The tests cover the reconciliation
rules and whole passes against fake Matara, Docker and clock, including restarts.
