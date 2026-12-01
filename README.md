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
docker pull ghcr.io/arig-si/matara-docker:0.2.0
```

To build it locally, clone this repository and run
`docker build -t ghcr.io/arig-si/matara-docker:0.2.0 .` from the checkout.

Issue a runtime token with `bin/runtime-token OWNER_EMAIL FILE` in Matara's
release environment with database access. Keep a private copy of the token file
on the Docker host.
[Matara startup and token setup](https://github.com/arig-si/matara#run-matara-with-docker-compose)

Set `MATARA_URL` to the address that containers use to reach Matara,
`MATARA_DOCKER_NETWORK` to the existing network name, and
`MATARA_DOCKER_RUNNER_IMAGE` to the base runner image you want to use. Set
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
  ghcr.io/arig-si/matara-docker:0.2.0
```

To use a Station-specific image, supply your own image in the Floor Revision's
`runtime.docker.image` setting for that Station. The stack supplies a base
runner image and each Station can override it. [matarunner](https://github.com/arig-si/matarunner)

Stopping matara-docker leaves its runners running.

## Configuration

| Variable | Value |
|---|---|
| `MATARA_URL` | Matara's base URL as the supervisor and runners reach it, e.g. `https://matara.example.com` (required) |
| `MATARA_TOKEN_FILE` | File containing a Matara runtime token (required) |
| `MATARA_DOCKER_NETWORK` | Docker network the runners join (required) |
| `MATARA_DOCKER_RUNNER_IMAGE` | Base runner image you supply when the Revision names no image (required) |
| `MATARA_DOCKER_INSTANCE` | Unique name for this install on the machine, used for the `matara.instance` label (required) |
| `MATARA_DOCKER_COMPOSE_PROJECT` | Optional Compose project for labels and name prefixes |
| `MATARA_DOCKER_POLL_SECONDS` | Pass interval in seconds, default 5 |
| `MODEL_PROXY_URL`, `MODEL_PROXY_KEY_FILE` | Optional pair. The runner receives the URL and key as environment variables |
| `MATARA_DOCKER_LOG` | Log filter, default `info` |
| `DOCKER_HOST` | Local Docker socket URL, default `unix:///var/run/docker.sock` |

On each launch attempt, matara-docker reports the launch generation as running, sends that same
positive integer as the JSON `run` field when minting the runner token, and copies the token into
the new container at `/run/matara/token` before start. The file is owned by
UID 1000 with mode 0400. The private `MATARUNNER_RUNNER_TOKEN_FILE` setting gives the runner the
file path. The runner receives Matara's base URL, the launch generation, the supplying Station ID,
and the Work Item ID through `MATARA_URL`, `MATARA_RUN`, `MATARA_STATION_ID`, and
`MATARA_WORK_ITEM_ID`, respectively.

## Docker resources

Containers carry the `matara.instance`, `matara.role`, `matara.floor`, `matara.work-item`, `matara.spec`,
`matara.image` and `matara.image-id` labels. Volumes carry the instance, Floor and item labels. Each
install lists and manages only resources with its own instance label.

Runner names use `<prefix>-run-<station name>-<last 8 of the item id>`. The prefix is the Compose project
when set, otherwise the instance. The Station part uses lowercase letters, digits and hyphens, with a
32-character limit. The named volumes end in `-work` and `-home` and mount at `/work` and `/home/matarunner`.
A restart adopts a running container under its existing name and reuses its item's volumes by label and suffix.

Runners use UID and GID 1000, all capabilities dropped, `no-new-privileges`, 2 GiB of memory and one CPU.
They receive named volumes and have no host mounts or Docker socket. Their shared network lets them reach Matara
and the optional model proxy.

With `MATARA_DOCKER_COMPOSE_PROJECT` set, the usual Compose labels group runners as
`runner-<station name>` services in Docker Desktop and `docker compose ps -a`. Compose considers these
containers orphans because the services are absent from the Compose file. Stop matara-docker before
`docker compose down --remove-orphans` to remove the containers and network while retaining their volumes.

## Reconciliation

Every pass reads Docker first, then paginates the Floors and each Floor's runs under `/rest/v1`, using a
runtime bearer token. It reconciles the containers and volumes, reports changes, and sends a Floor heartbeat
with `{"runners":[]}`. When the Docker snapshot fails, the pass still reads Floors and runs and logs the
results. All writes and Docker actions wait for a successful snapshot.

- Uses the run's Revision image override (`runtime.docker.image`) or the configured default. A local image
  is used as-is. An item waits while its missing image is pulled in the background. A failed pull is reported
  as a start failure. Pulls can be retried after one minute, subject to the item's crash backoff. The next start
  uses the checked image ID.
- Starts items wanted running when due, and leaves idle runners up. A launch uses
  `max(actual.run + 1, wanted.run)` for both the running report and the runner's generation.
  Missing Actual counts as run 0, so the first launch uses run 1 when Wanted starts at run 0.
- Replaces an up or paused runner when Matara raises `wanted.run` above `actual.run`. It keeps the logs and
  volumes and starts the replacement if the item is due.
- Reports a failed launch or unexpected container exit as a crash, keeps the logs of an exited container, and
  removes it. Restart backoff starts at 10 seconds and doubles up to five minutes. Ten quiet minutes clear the
  crash count. Held items stay down until a retry, and an exit while held does not count as a crash.
- Removes the runner and its volumes when the item is wanted stopped, then reports stopped. It also removes
  resources for items or Floors that Matara no longer lists. If a Floor's run list cannot be read, its runners
  stay as they are.

## Development

`cargo fmt`, `cargo clippy -- -D warnings` and `cargo test` run locally. The tests cover the reconciliation
rules and whole passes against fake Matara, Docker and clock, including restarts.
