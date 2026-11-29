# matara-docker

Runs a [Matara](https://github.com/arig-si/matara) Floor's Stations as Docker containers on one machine. Matara says what should happen;
matara-docker makes runners run and reports what the infrastructure does (`actual`); each runner owns its
session and reports it itself. matara-docker never says what a session is doing. The vocabulary (Floor, Station,
Revision, ...) is in Matara's [Concepts](https://github.com/arig-si/matara#concepts).

Every few seconds it lists the Floors, and for each Floor:

1. makes sure the identities exist ([ADR-0024](https://github.com/arig-si/matara/blob/main/docs/adr/0024-infrastructure-identities.md)), with the admin credential it is given;
2. runs one [floor-services](https://github.com/arig-si/matara-floor-services) container for the Floor, on that Floor's own identity;
3. reads `GET /floors/{id}/runs` and starts a runner container for each item wanted `running`, leaves idle
   runners running, replaces a runner when Matara asks for a new run (`wanted.run`), removes a runner when
   Matara wants it `stopped` or no longer lists it;
4. reports `actual`: `running` (with the next `run`, before the container is made), `crashed` (with one more
   crash), `waiting` for `image`, `stopped`.

Each pass reads Docker first, then Matara, so a runner that exits on a cancel is seen together with the cancel.
matara-docker never calls floor-services.
It keeps nothing it cannot rebuild from Matara and Docker: everything it makes carries labels, and on start it
adopts what is there.

## Configuration (env)

| Variable | |
|---|---|
| `MATARA_URL` | Matara as containers on the network reach it, e.g. `http://matara:8080` (required) |
| `MATARA_TOKEN_FILE` | a file with an admin token of Matara (required) |
| `MATARA_DOCKER_NETWORK` | the Docker network of the stack; every container joins it (required) |
| `MATARA_DOCKER_RUNNER_IMAGE` | the runner image when the Revision names none (required) |
| `MATARA_DOCKER_FLOOR_SERVICES_IMAGE` | the floor-services image (required) |
| `MATARA_DOCKER_INSTANCE` | this install's name, unique on the machine (required, no default): the `matara.instance` label, the one thing it finds its containers by |
| `MATARA_DOCKER_COMPOSE_PROJECT` | optional: list everything under this compose project (see below); also the prefix of names (else the instance) |
| `MATARA_DOCKER_STATE_DIR` | default `/var/lib/matara-docker`: where minted tokens are kept |
| `MATARA_DOCKER_POLL_SECONDS` | default 5 |
| `WALGIT_URL`, `WALGIT_TOKEN_FILE` | optional, together: given to floor-services for git |
| `MODEL_PROXY_URL`, `MODEL_PROXY_KEY_FILE` | optional, together: given to runners (the key as env: [matarunner](https://github.com/arig-si/matarunner) has no key-file setting) |
| `MATARA_DOCKER_LOG` | log filter, default `info` |
| `DOCKER_HOST` | default the local socket |

## What it creates

In Matara, with the admin token. The admin token is used for these setup acts only, and to list the Floors until
the first grant gives matara-docker its own `runs` token; from then on it lists Floors as itself.

- Service Account `<instance> runs` (viewer), granted every Floor to `runs`; one token `read, runs:report`. matara-docker
  reads the runs lists and reports `actual` with it.
- Service Account `<instance> floor-services <floor id>` (viewer) per Floor, granted that Floor to `serves`; one token
  `read, stations:serve`, handed to that Floor's floor-services only. floor-services gets the Station Worker tokens
  (24 h) itself; runners hold no Matara credential.

Accounts are found by name and grants read before they are put. A token is minted only when the stored one is
missing, refused, or no longer live in Matara's list of the account's tokens (checked at start and every 10
minutes, with the admin token, never with the token itself); the account's other tokens are revoked first, so
restarts never pile them up. A new floor-services token replaces the floor-services container.

Tokens on disk: `$MATARA_DOCKER_STATE_DIR/tokens/<key>`, folder 0700, files 0600, never logged. Mount a volume
there. Losing it costs a new mint and nothing else. floor-services gets its token (and the walgit token) as files
copied into its container before start, `/run/matara/`, owned by its user (10001), mode 0400; not in its env.

In Docker, all labelled `matara.instance=<instance>`, `matara.role`, `matara.floor`, `matara.work-item`, `matara.spec`
(a hash of everything it was started with), `matara.image` and `matara.image-id`:

Only containers and volumes with its own `matara.instance` are ever listed, changed or removed, so two installs
on one machine leave each other alone.

Names are for people: `<prefix>-fs-<floor name>-<last 6 of the Floor id>` and
`<prefix>-run-<station name>-<last 8 of the item id>`, names lowercased to letters, digits and `-`, cut to 32;
volumes are the runner's name with `-work` and `-home`. Identity is in the labels only. Runners reach
floor-services by a network alias made of ids, `<instance>-fs-<floor id>`, so a Floor rename replaces
floor-services under its new name without cutting off running runners. A start reuses the item's volumes that
are already there (by their `-work` / `-home` ending), whatever their name.

- `<prefix>-fs-...`: floor-services, restart policy `on-failure`: Docker restarts it after a failure with
  its own backoff and keeps its logs. Replaced when its spec changed (a new token, a rebuilt image) or it stopped
  for good (its last log lines are copied into matara-docker's log first).
- `<prefix>-run-...`: a runner, with volumes `...-work` on `/work` and `...-home` on `/home/matarunner` (`MATARUNNER_HOME` is `/home/matarunner/.matarunner`). User `1000:1000` set on the container
  (a Floor's own image may leave its user as root; a runner never runs as root), all capabilities dropped,
  `no-new-privileges`, 2 GiB, 1 CPU, no host paths, no socket. A running runner is not replaced when its spec
  changes; the next start uses the new one.

Volumes stay across crashes and holds, and are removed with the container once Matara wants the item `stopped`
(then `stopped` is reported), or when Matara no longer lists the item or its Floor.

## In a compose project

With `MATARA_DOCKER_COMPOSE_PROJECT` set, containers also carry `com.docker.compose.project`, `.service`
(`floor-services-<floor name>`, `runner-<station name>`), `.container-number` `1`, `.oneoff` `False` and
`.config-hash` (its spec hash: `docker compose ps` lists only containers with one), and volumes carry
`com.docker.compose.project` and `.volume`. Docker Desktop and `docker compose -p <project> ps -a` then show them
with the stack. Seen with compose v2.40.3:

- `compose up` leaves them as they are (same containers) and warns of orphans: they are services the file does
  not declare, so it never compares their hash.
- `compose down` leaves them running, warns of orphans, and cannot remove the network ("still in use").
- `compose down --remove-orphans` removes them and the network; their volumes stay. The CLI's `down` should stop
  matara-docker and pass `--remove-orphans`; the next `up` and matara-docker start them again from Matara.

## Upgrading from a version with other names

Nothing to do. Old containers carry the same `matara.instance`, role, Floor and item labels, so they are adopted:
a running runner is left running under its old name; floor-services is replaced (its spec changed); a runner
started again later keeps the item's old volumes (found by label and `-work` / `-home`); all of them are removed
with the item as usual. Nothing is left behind and no running item loses its work.

## Images

The runner image is `runtime.docker.image` of the item's Floor Revision when set, else
`MATARA_DOCKER_RUNNER_IMAGE`: one image for the Floor. An image in the local daemon is used as it is (a plain
`docker build -t <name>` is enough), and is never pulled. A missing image is pulled in the background (no pass
waits on it) and the item is reported `waiting` for `image`; if the pull fails, `waiting` for `image` with the
reason, not crashed, and the pull is tried again after a minute. Each
container is started from the image id it was checked against, recorded in `matara.image-id`.

## Rules (`src/decide.rs`)

- A container that exits while its item is not wanted `stopped` is a crash: its last log lines are copied into
  matara-docker's log, it is reported `crashed` with one more crash, then removed. Never counted twice: a crash
  Matara already has is not reported again.
- A start reports `running` with the next `run` first (so the runner reads its run); a start that then fails is
  reported `crashed` with the error, so it backs off like any crash.
- No start before 10 s after a crash, doubling to 5 min; read from Matara's `actual`, so it holds across restarts.
  Ten minutes running clears the count.
- A held item (`wanted.reason` `held_gave_up`, `held_crashes`, `held_not_responding`) is never started; Matara
  holds after 3 crashes.
- Matara asks for a new run by raising `wanted.run` above the item's `actual.run`. A runner container that is up
  or paused is then replaced: its last log lines are kept, it is removed (the volumes stay), and, when the item is
  wanted `running` and not held or backing off, started again at once. Nothing is reported for the removal and
  no crash is counted. A start's run is one past `actual.run`, and at least `wanted.run`.
- A runner that exits while Matara holds its item is done, not crashed: removed, not counted.
- Only news is reported. Nothing is touched while Matara or Docker cannot be read; a Floor whose runs list cannot
  be read keeps its runners as they are.

## Runner liveness

matara-docker does not judge whether the runner inside a container is alive. Matara does ([ADR-0026](https://github.com/arig-si/matara/blob/main/docs/adr/0026-matara-judges-whether-runners-respond.md) in matara):
each runner sends it a heartbeat, and when one goes silent Matara records that it is not responding and asks for
a new run by raising `wanted.run`. matara-docker replaces the runner because Matara asked, not because of
anything it saw. After 3 such restarts in a row Matara holds the item (`held_not_responding`); the runner is
then removed and not started again until a retry.

Its own rules watch only containers:

- A runner container that is running is left running, however long, busy or idle.
- A runner container that exits is a crash (or done, while its item is held).
- A missing image is a wait for the image.
- A paused runner container is left paused. Matara finds its runner silent and asks for a new run.
- A paused floor-services container is unpaused each pass it is seen paused: matara-docker never pauses one, and
  the Floor's runners need it. A failed unpause is logged and tried again on the next pass.

Not in this version: capacity limits, pausing idle runners.

## Known gap: one network for every Floor

Every container joins the one stack network, so a runner can reach every Floor's floor-services (and walgit and
Matara). Each floor-services still acts only with its own Floor's identity, and walgit asks for its token, but the
network does not keep Floors apart. A network per Floor (its runners and its floor-services) needs the model proxy
on every such network, which means matara-docker attaching a container it does not own; left until the stack
(the [`matara` CLI](https://github.com/arig-si/matara-cli)'s compose file) can give each Floor its network, or the proxy moves behind floor-services.

## Running it against a compose stack

The stack's network must have a known name. matara-docker needs the Docker socket; whoever holds it holds the
machine, so it is the only container that gets it.

```
docker build -t matara-docker .
docker run -d --name matara-docker --network <stack network> \
  -v /var/run/docker.sock:/var/run/docker.sock -v matara-docker:/var/lib/matara-docker \
  -v ./secrets/admin-token:/run/secrets/admin-token:ro \
  -e MATARA_URL=http://matara:8080 -e MATARA_TOKEN_FILE=/run/secrets/admin-token -e MATARA_DOCKER_INSTANCE=local \
  -e MATARA_DOCKER_NETWORK=<stack network> -e MATARA_DOCKER_RUNNER_IMAGE=matarunner \
  -e MATARA_DOCKER_FLOOR_SERVICES_IMAGE=matara-floor-services \
  matara-docker
```

Stopping matara-docker leaves its containers running; the next start adopts them.

## Development

`cargo test` runs the rules' unit tests and the scenarios (`src/scenarios.rs`): whole passes against a fake Matara,
Docker and clock, with restarts in between. The env given to floor-services and runners is checked against the
names their configs read (pinned in `src/spec.rs`); point `FLOOR_SERVICES_CONFIG_RS` and `MATARUNNER_CONFIG_RS` at
their `src/config.rs` to check the pinned lists against the sources.
