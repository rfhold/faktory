# Contributing

Read [the documentation index](docs/README.md) and the nearest contract before you change behavior.

Preserve v2 bundles, immutable model releases, exact transitive closure, and compatible rollout. [Model Projects and Dependencies](docs/architecture/model-projects-dependencies.md) defines these contracts. The headless service uses the same stored projects and releases and needs no model migration. [Object-Store Migrations](docs/operations/object-store-migrations.md) describes the earlier v2 cutover and its retained completion ledgers.

[Multipart Design Bundles](docs/architecture/design-bundles.md) defines model results and output selection. Preserve exact revisions and locks, source confidentiality, current-only artifact gates, retained-last-good behavior, and all-output atomicity. Direct CadQuery result types remain valid.

[Access and Authentication](docs/architecture/access-authentication.md) defines hosted MCP OAuth and signed print access. Preserve the Authentik provider identity, `/oauth/oidc/callback`, and historical SQL migration text and checksums.

## Toolchains

- Rust `1.96.0` with edition 2024.
- Node.js with pnpm `10.34.3`.
- Chromium for visual renderer browser tests. The production worker image installs its pinned Playwright Chromium build.
- Python `>=3.12,<3.13` managed by uv for native renderer development and tests.
- conda-lock `3.0.4` and micromamba `2.3.3` for the production image's Linux AMD64 and ARM64 renderer environments.
- Bun `1.3.5` for Pulumi declaration tests.
- Docker Engine with Docker Compose v2 or later for the integration environment.

## Validate

Run the [local checks](docs/quality/testing.md#local-checks) before you push. The preview and release pipelines retain the pinned Gitleaks scan and image identity checks. Local suites and packaged renderer checks provide separate functional evidence.

## Releases

The release version comes from `[workspace.package].version` in `Cargo.toml`. A release requires an annotated, signed `vX.Y.Z` tag and successful preview publication for the exact `origin/main` commit. The release pipeline promotes the server and visual-renderer indexes without a rebuild. Both pipelines report immutable digests for Homelab deployment after cutover. Follow [Deployment and Releases](docs/operations/deployment-releases.md) for signer, promotion, retry, and rollback rules.

## Renderer Environments

`pyproject.toml` and `uv.lock` remain authoritative for native development and tests. The production image instead installs the conda-forge packages in the committed explicit locks under `renderer/conda/`; each package URL includes a checksum, and the Docker build does not solve dependencies.

Regenerate both image locks from the repository root with the pinned conda-lock version:

```bash
uvx --from conda-lock==3.0.4 conda-lock lock \
  --file renderer/environment.yml \
  --kind explicit \
  --platform linux-64 \
  --platform linux-aarch64 \
  --filename-template 'renderer/conda/conda-{platform}.lock' \
  --without-cuda
```

Review all changed package URLs and checksums before committing regenerated locks. BuildKit maps `TARGETARCH=amd64` to `conda-linux-64.lock` and `TARGETARCH=arm64` to `conda-linux-aarch64.lock`; other architectures fail before installation.

To exercise the same packaged renderer contract locally for the host architecture, build the runtime image and override its server entrypoint:

```bash
docker build --target runtime --tag faktory-renderer-verify:local .
docker run --rm --entrypoint /bin/sh faktory-renderer-verify:local -c '
set -eu
output_dir="$(mktemp -d /tmp/faktory-render-XXXXXX)"
trap '\''rm -rf "$output_dir"'\'' EXIT
mkdir "$output_dir/models"
/opt/faktory/env/bin/python -m renderer \
  /opt/faktory/renderer/examples/constraint_bench \
  main.py \
  "$output_dir/models" \
  "$output_dir/bundle"
/opt/faktory/env/bin/python -c '\''
import json
import struct
import sys
from pathlib import Path

root = Path(sys.argv[1])
manifest = json.loads((root / "outputs.json").read_text(encoding="utf-8"))
if [output["output_id"] for output in manifest["outputs"]] != [
    "bench", "base", "leg", "router-template"
]:
    raise SystemExit("invalid output manifest")
content = (root / "outputs" / "bench" / "model.glb").read_bytes()
if len(content) < 12:
    raise SystemExit("GLB header is truncated")
magic, version, declared_size = struct.unpack("<4sII", content[:12])
if magic != b"glTF" or version != 2 or declared_size != len(content):
    raise SystemExit("invalid GLB header")
'\'' "$output_dir/bundle"
'
```

This local command renders the constraint-derived bench example and validates its four-output manifest and primary GLB. It validates only the architecture executed by the local Docker engine. It does not replace the pipeline's native AMD64 and ARM64 tasks or prove either remote task has run.

## Local Compose Integration

Compose initializes Garage and Faktory PostgreSQL from named volumes. It also starts one AMD64 visual renderer on internal service port `8081`. The worker has no host port.

Faktory uses `FAKTORY_VISUAL_RENDERER_URL=http://visual-renderer:8081` and `FAKTORY_VISUAL_RENDER_TIMEOUT_SECONDS=70`. Faktory waits for the worker readiness check before startup.

Faktory runs with exact `FAKTORY_AUTH_MODE=disabled`. Local MCP at `/mcp` needs no bearer token. The print routes still require a valid signature. The Faktory image build selects the native Linux AMD64 or ARM64 renderer lock automatically.

All fixed Compose credentials are local-development-only. Compose publishes Faktory on every host interface at `0.0.0.0:8080`, with canonical public base URL `http://172.16.1.40:8080`. Use this unauthenticated service only on a trusted private network, and restrict TCP 8080 with the host firewall. Garage remains bound to loopback, and the visual renderer has no host port. Exact `FAKTORY_AUTH_MODE=disabled` bypasses OAuth and redirect validation; generated absolute, callback, authorization, and resource URLs still use the configured public base. No sign-in or MCP OAuth flow runs locally:

```bash
docker compose build
docker compose up --remove-orphans --wait --wait-timeout 180
curl --fail http://172.16.1.40:8080/health
curl --fail http://172.16.1.40:8080/ready
```

On upgrade, `up --remove-orphans` stops and removes old service containers without deleting the named volumes. Use `docker compose logs faktory visual-renderer garage garage-init postgres` to inspect startup failures. Run `down --volumes --remove-orphans` only to discard all local application and storage state.

Tests and checks prove local source and declaration consistency. Compose exercises only explicit disabled authentication mode; it does not exercise or prove production Authentik, hosted MCP OAuth, Ceph, ingress, TLS, or deployed behavior. When `FAKTORY_AUTH_MODE` is absent, the server defaults to production authentication and fails closed if its required production configuration is missing or invalid.

## Visual Renderer Worker

The visual renderer supports only Linux AMD64. Its package checks run through the workspace commands in [the local checks](docs/quality/testing.md#local-checks).

Build and verify the dedicated image from the repository root:

```bash
docker build --platform linux/amd64 --target visual-renderer-runtime --tag faktory-visual-renderer:local .
docker run --rm --detach --name faktory-visual-renderer-verify \
  --platform linux/amd64 \
  --user 65532:65532 \
  --read-only \
  --tmpfs /tmp:rw,nosuid,nodev,noexec,size=256m \
  --cpus 1 \
  --memory 1g \
  --cap-drop ALL \
  --security-opt no-new-privileges \
  --security-opt seccomp=unconfined \
  --volume "$PWD/.tekton/verify-visual-renderer.mjs:/verify-visual-renderer.mjs:ro" \
  faktory-visual-renderer:local
docker exec faktory-visual-renderer-verify node /verify-visual-renderer.mjs
docker rm --force faktory-visual-renderer-verify
```

The verifier submits a colored GLB to `POST /v1/render`. It checks the seven canonical PNG images, dimensions, names, and visible color.

The worker runs as UID and GID `65532`. It has a read-only root filesystem, no capabilities, and no privilege escalation. Its memory-backed `/tmp` has a `256MiB` limit and no executable permission.

The outer worker container uses an unconfined seccomp profile because Chromium requires syscalls outside the default profile. Chromium keeps its own sandbox enabled. Faktory keeps the `RuntimeDefault` seccomp profile. Never disable the Chromium sandbox.

Preview and production expose the worker only through a ClusterIP Service. NetworkPolicy accepts port `8081` only from Faktory pods. The worker has no egress access, public route, ingress route, or authentication sidecar.
