---
title: Local Stack
sidebar:
  order: 1
---

Run the complete Talon development environment when you need Sightline, Postgres-backed state, Pub/Sub dispatch, and manifest bootstrap.

## Local topology

Running the Docker Compose stack starts:

- Sightline UI on `http://localhost:3000`
- gateway with native gRPC and gRPC-Web on `http://localhost:50051`
- worker execution
- Postgres and the Pub/Sub emulator
- manifest and API-key bootstrap jobs

The browser talks to Sightline and the gateway's gRPC-Web surface. Backend integrations use the gateway's native gRPC service. When a client submits a session message, the gateway persists it and publishes dispatch work; the worker executes the turn and persists messages and step events for the gateway and UI to read.

The bootstrap job applies `manifests/default`, so the stack begins with `Namespace/default`, `Template/default`, and `Agent/default/main`.

## Run the full local stack

Use Docker Compose when you want the full local stack, including Sightline, Postgres, the Pub/Sub emulator, and bootstrap jobs.

### Prerequisites

- **[Docker](https://www.docker.com/)** and Docker Compose
- **[Git](https://git-scm.com/)**
- **[Rust](https://www.rust-lang.org/tools/install)** toolchain for host-side `talon-cli`
- **[OpenAI](https://platform.openai.com/api-keys)** API key

### 1. Configure the provider

From the repository root:

```bash
cp .env.example .env
```

Edit `.env` and set:

```bash
OPENAI_API_KEY=your-real-api-key
```

### 2. Start the stack

If you already have a PostgreSQL 15 Compose volume, follow
[the PostgreSQL 19 migration steps](#upgrade-existing-postgresql-15-data) first.

From the repository root:

```bash
scripts/build-images.sh
docker compose up -d
```

The helper builds `rules_oci` targets in a native Linux container and loads their
images into Docker. It supports macOS and Linux, uses a persistent Bazel cache,
and reads the source checkout without host build outputs or credentials. It
needs Docker and Git; compilers and Bazel are installed inside the builder.

On a Linux development machine with Bazel and its native prerequisites already
installed, you can instead run `bazel run //dockerfiles:runtime_image` and
`bazel run //dockerfiles:ui_image`, then `docker compose up -d`.

This starts the local compose stack and brings up:

- the gateway
- the worker
- Sightline UI
- Postgres
- the Pub/Sub emulator
- a shared `talon-objects` volume for local object storage
- the default namespace and agent bootstrap

### 3. Export the local API key

```bash
export TALON_API_KEY="$(docker compose run --rm --no-deps init-api-key 'cat /data/talon/auth/api-key')"
```

`talon-cli` reads `TALON_API_KEY` automatically. For shorter commands:

```bash
talon() {
  cargo run --bin talon-cli -- --gateway http://localhost:50051 "$@"
}
```

### 4. Verify the default agent

The `init-manifests` job applies `manifests/default`, which creates `Namespace/default`, `Template/default`, and `Agent/default/main`.

```bash
talon get agent main --namespace default
```

If you need to reapply the bootstrap resources:

```bash
talon apply -f manifests/default
```

### 5. Send a prompt

```bash
talon session prompt \
  --namespace default \
  --agent main \
  --stream \
  "Explain what Talon is in two bullets."
```

### 6. Inspect in Sightline

Open `http://localhost:3000` and connect to `http://localhost:50051`.

Use the API key from the bootstrap step when the auth modal asks for credentials.

## Upgrade existing PostgreSQL 15 data

The Compose stack uses PostgreSQL 19 and mounts its volume at `/var/lib/postgresql`.
The image stores the cluster in `19/docker` beneath that mount. An existing
PostgreSQL 15 volume cannot be upgraded by changing the image tag or moving its
files: the new image refuses to start with the old cluster. Fresh installations
can use the normal startup steps above.

To migrate the default local `talon` database, first keep the PostgreSQL 15
container running and stop its writers. Save the dump outside the checkout:

```bash
docker compose stop gateway worker init-api-key init-manifests
docker compose exec -T postgres pg_dump -U talon -d talon --format=custom > "$HOME/talon-postgres15.dump"
docker compose stop
```

After updating the checkout, add the following to `docker-compose.override.yaml`
(merge it into any existing override). Compose loads this file automatically.
It selects a new volume, leaving the original `pgdata` volume available for
rollback:

```yaml
services:
  postgres:
    volumes:
      - pgdata19:/var/lib/postgresql
volumes:
  pgdata19:
```

Initialize the new database, restore the dump, and verify it before starting
Talon again:

```bash
docker compose up -d --wait postgres
docker compose exec -T postgres pg_restore -U talon -d talon --no-owner --exit-on-error < "$HOME/talon-postgres15.dump"
docker compose exec -T postgres psql -U talon -d talon -c '\dt'
docker compose up -d
```

These commands cover the default local database and its `talon` owner. Migrate
any additional databases or custom roles separately. Keep the override, dump,
and original volume until you have verified your data and application behavior.
To roll back, stop the stack, restore the PostgreSQL 15 checkout and volume
configuration, and start the old cluster; writes made to PostgreSQL 19 after
the migration will not be present there. Do not run `docker compose down -v`
during this process.

## SQLite and `talon-node` development

The Docker Compose stack uses Postgres and the Pub/Sub emulator. For the smallest local runtime, use `talon-node` with SQLite and a local Unix socket broker, as shown in the [Quickstart](../build/quickstart).

If you want to run Talon directly on a single machine without Postgres, configure:

- `control_plane.database.driver: sqlite`
- `control_plane.database.data_dir: <local directory>`
- `control_plane.message_broker.driver: local_socket`
- `control_plane.object_store.driver: local`, or the YAML alias `storage.objects.driver: local`
- `TALON_SCHEDULER_DRIVER=local_sqlite`

Keep the SQLite database on a local filesystem and run the gateway and worker on the same host.

For a complete command-by-command walkthrough, see the draft wiki note
[Local Single-Host Development Without Docker](./single-host-development).

## Useful endpoints

- Gateway edge: `http://localhost:50051`
- Sightline UI: `http://localhost:3000`
- pgAdmin database UI: `http://localhost:5050`

## Common tasks

- Inspect the [gateway service reference](../reference/generated/gateway-service) when adding or consuming API surface
- Use Sightline to verify sessions, schedules, namespaces, and tool activity
- Use the CLI for admin flows that are easier from the terminal than the UI

## Useful runtime ports

- `3000`: Sightline UI
- `50051`: gateway (native gRPC and gRPC-Web)
- `5050`: pgAdmin, when the `pgadmin` service is running

## Docs workflow

- Hand-written docs live in `docs/`.
- Generated reference pages live in `docs/05-reference/generated/`.
- If you change the gateway or schema protos, regenerate the reference pages with `pnpm --filter @impalasys/talon-docs generate:reference`.
- Use the docs markdown itself as the source of truth for this open-source repository.
