# mise-buildx

A small, single-binary Rust CLI that executes [`mise`](https://mise.jdx.dev/) tasks and one-shot commands on a Docker Buildx builder — giving you persistent BuildKit caches, BuildKit secret forwarding, and automatic extraction of declared task `outputs` back to your local workspace. Like a lightweight Earthly/Dagger without learning a new build DSL if your repo already uses `mise`.

## Install

With `mise` (prebuilt binaries from GitHub Releases):

```sh
mise use -g github:Microwave-WYB/mise-buildx
```

Or build from source with Cargo:

```sh
cargo install --git https://github.com/Microwave-WYB/mise-buildx
```

## Quick Start

```sh
# 1. Generate a commented mise-buildx.toml template
mise-buildx init

# 2. (Optional) Pin your personal builder outside Git
printf 'builder = "my-remote-builder"\n' > mise-buildx.local.toml

# 3. Preview generated Dockerfile, resolved outputs, and docker command
mise-buildx run --dry-run build

# 4. Run a mise task remotely
mise-buildx run build -- --release

# 5. Or run a one-shot command remotely (no task definition required)
mise-buildx exec -- cargo test -p my-crate
```

## CLI

- `mise-buildx init [--force]` — writes a commented `mise-buildx.toml` template in the project root (or updates `.mise-buildx.toml` if that variant is already in use).
- `mise-buildx doctor [--builder <name>]` — inspects the selected builder's `org.mobyproject.buildkit.worker.network` label and warns when it is `host` (shared loopback across concurrent builds). `run`/`exec` also perform this check before building and warn without failing.
- `mise-buildx exec [OPTIONS] -- <command> [<args>...]` (alias `x`) — runs a one-shot command via `mise exec -- ...` without defining a task. Supports `--builder`, `--force`, `--no-cache`, `--outputs <path>`, `--progress`, and `--dry-run`.
- `mise-buildx run [OPTIONS] <task> [-- <task-args>...]`
  - `--builder <name>` — overrides `BUILDX_BUILDER` and `mise-buildx.local.toml`'s `builder` (omits `--builder` if unset so Docker uses its active default).
  - `--force` — injects a unique `ARG MISE_BUILDX_NONCE` before `RUN` and passes `mise run --force`, re-running the task while **preserving** warm BuildKit cache mounts.
  - `--no-cache` — adds `--no-cache-filter=mise_buildx_runner` for a true cold rebuild (note: BuildKit also invalidates cache mounts on filtered stages).
  - `--outputs <path>` — repeatable extra repo-relative output paths or globs merged with `mise`'s declared `outputs` (never filtered by `ignore_outputs`).
  - `--ignore-outputs <pattern>` — repeatable glob patterns merged with `ignore_outputs` in config to skip noisy automatically discovered outputs.
  - `--progress <auto|plain|tty>` — Buildx progress output mode (default `plain`).
  - `--dry-run` — prints resolved outputs, exact `docker buildx build` command, and generated Dockerfile without invoking Docker.

## Configuration (`mise-buildx.toml` or `.mise-buildx.toml`)

Both `mise-buildx.toml` and `.mise-buildx.toml` are supported (and gitignored `mise-buildx.local.toml` or `.mise-buildx.local.toml` for machine-specific overrides like `builder = "..."`). Having both dot and non-dot variants present simultaneously is rejected with an error.

Config primitives:

1. **`[image]`** — `from` (defaults to `"debian:trixie-slim"` with checksum-verified pinned `mise` auto-installed) **or** `dockerfile` (project-provided base Dockerfile, optional `target`, optional `dockerignore`). If neither `image.dockerignore` nor a root `.dockerignore` exists, `mise-buildx` warns before uploading the full workspace.
2. **`[caches.<name>]`** — BuildKit cache mount:
   - `target` — absolute container path (required)
   - `env` — optional env var name; when set, emits `ENV <var>="<target>"` in the build container (unless overridden in `[env]` or by `mise.toml`'s `[env]`)
   - `scope` — `"shared"` (default) or `"workspace"` (appends an FNV-1a 64-bit hash of the workspace root path, or explicit `MISE_BUILDX_WORKSPACE_KEY` / `workspace_key` when set)
   - `sharing` — `"shared"` (default), `"locked"`, or `"private"` (use `"private"` for concurrent CI/sandbox runs sharing one workspace cache without serializing or creating throwaway cache IDs)
   - `mise`'s `MISE_DATA_DIR` (`/opt/mise-data`) is cached automatically unless overridden: root `mise` config/lock files are copied first so `mise install --include-task-tools` (config tools plus task-level `tools = {...}` declared in those files) runs in its own cached, `sharing=locked` layer (skipping install completely on source-only edits), while `COPY . .` + `mise run`/`exec` mount `MISE_DATA_DIR` with `sharing=shared` so concurrent builds run in parallel. `MISE_CACHE_DIR` stays ephemeral so stale task-cache metadata does not collide with BuildKit layer caching. With a root lockfile (`mise.lock`, or the one mise writes next to the root config, e.g. `.config/mise.lock`) the install runs `--locked` unless `[env]` sets `MISE_LOCKED = "0"`. Tools declared only in file-task headers (`mise-tasks/`, `.mise/tasks/`) are not visible to the install step and still install on demand.
   - **Local mise overrides never reach the build**: `mise.local.toml` (also `.mise.local.toml`, `mise/config.local.toml`, `.mise/config.local.toml`, `mise.local.lock`, in any directory) is left out of the install step and excluded from `COPY . .`, so a machine-specific pin (e.g. a `mise link`ed dev tool) cannot break the remote build.
   - **mise monorepos** (`monorepo_root = true` with `[monorepo].config_roots`): the config and lock files of every config root that exists (`*` matches one directory level, as in mise) are copied with the root's, and the install step adds `--monorepo`, so tools pinned by sub-packages (for example `python/mise.toml`, including their tasks' `tools`) are installed in that locked layer instead of on demand under the shared mount during `mise run`. The cost is deliberate: an edit to any config root's mise file (tasks included) re-runs the install step for every task in the repo (a quick check against the cached `MISE_DATA_DIR` unless a tool version changed), and the cache holds every config root's tools, not only those the task needs. With a root lockfile the install runs `--locked`, so per-root lockfiles (mise's default unless `[monorepo] lockfile = true`) must be current, or the build fails at install.
3. **`[env]`** — non-secret `KEY = "VALUE"` map injected into the build container.
4. **`[secrets.<id>]`** — BuildKit secrets (never baked into image layers):
   - `{ env = "VAR_NAME" }` — forwards host env var `VAR_NAME` and mounts it directly into `RUN` via `--mount=type=secret,id=<id>,env=VAR_NAME`.
   - `{ file = "path", target = "/..." }` — forwards host file `path` and mounts it at `target` (optional; defaults to `/run/secrets/<id>`).
5. **`ignore_outputs = [...]`** — optional top-level list of glob patterns (e.g. `["**/node_modules", "**/node_modules/**", "**/.venv", "**/.venv/**"]`) skipped during automatic `mise` output discovery.

## How Outputs Work

Before building, `mise-buildx` runs `mise tasks info --json <task>` and recursively traverses `depends` and `depends_post` (resolving relative dependency names against `dirname(task.source)` and `outputs` against `task.dir`, skipping unrendered Tera templates containing `{{` with a stderr warning, filtering via `ignore_outputs`, and rejecting paths escaping the repo root).

- **No outputs**: runs `--target mise_buildx_runner --output type=cacheonly` (no local file extraction and no Buildx "No output specified" warning).
- **With outputs**: expands each pattern inside the container (`bash -O globstar -O nullglob`), fails loudly if any pattern matches zero files, copies matches into a `scratch` artifact stage, and extracts them back via `--output type=local,dest=.`.

## Buildx Deployment Requirements

- Docker with `docker buildx` (BuildKit v0.10+).
- For artifact extraction (`--output type=local,dest=.`) and persistent remote caches, use a `docker-container` or `remote` Buildx builder. **Always pass `--oci-worker-net=bridge`** so each `RUN` gets its own network namespace with NAT; otherwise BuildKit's default `auto` can select `host` and make every concurrent build share the buildkitd container's `127.0.0.1` loopback:
  ```sh
  docker buildx create --name my-builder --driver docker-container \
    --buildkitd-flags '--oci-worker-net=bridge' --config buildkitd.toml --bootstrap
  ```
  With `host`, fixed localhost ports collide across concurrent builds (for example sccache's default `127.0.0.1:4226`, causing cross-build `Failed to write dep-info` or missing `.rlib` artifacts). Bridge mode reports `org.mobyproject.buildkit.worker.network: cni` on BuildKit v0.35 (not `host`); verify with `docker buildx inspect my-builder | grep worker.network` or `mise-buildx doctor --builder my-builder`. `mise-buildx run`/`exec` also warn (without failing) before building when the selected builder reports `host`.
- **sccache on an already-host-network builder:** add `SCCACHE_SERVER_UDS = "/tmp/sccache.sock"` under `[env]` (also commented in `mise-buildx init`'s template) so each `RUN` uses a per-container Unix socket instead of the shared loopback port. Prefer bridge mode for full isolation of sccache, dev servers, mock servers, and debug ports.
- For remote builders over SSH/TCP, create a Docker context (`docker context create ...`) and attach a `docker-container` builder to it.
- Keep `.dockerignore` tidy (exclude `.git`, `target/`, `node_modules/`, etc.) so build context transfer stays fast.
- **Recommended BuildKit GC (`buildkitd.toml`)**: BuildKit's `[[worker.oci.gcpolicy]]` entries override worker-level limits, and policies with `keepDuration` will not prune recently used caches even under disk pressure. Always finish with an **unconditional catch-all policy (no `keepDuration`)** specifying `reservedSpace`, `maxUsedSpace`, and `minFreeSpace` so active builds cannot fill the host disk:
  ```toml
  [worker.oci]
  enabled = true
  gc = true

  # Keep hot cache mounts and local source transfers for 14 days up to 100 GB
  [[worker.oci.gcpolicy]]
  filters = ["type==exec.cachemount", "type==source.local"]
  keepDuration = "336h"
  reservedSpace = "100GB"
  maxUsedSpace = "100GB"
  minFreeSpace = "80GB"

  # Keep other build layers up to 30 days within a 150 GB cap
  [[worker.oci.gcpolicy]]
  all = true
  keepDuration = "720h"
  reservedSpace = "20GB"
  maxUsedSpace = "150GB"
  minFreeSpace = "80GB"

  # Hard ceiling (no keepDuration): always prune above 150 GB or below 80 GB free
  [[worker.oci.gcpolicy]]
  all = true
  reservedSpace = "20GB"
  maxUsedSpace = "150GB"
  minFreeSpace = "80GB"
  ```
  Tune the GB numbers to fit your builder's disk and cache working set (e.g. `200GB`/`300GB` on a 500 GB Docker volume).

## License

MIT
