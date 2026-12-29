# Testing

## Local Checks

Run from the repository root:

```bash
cargo +1.96.0 fmt --all -- --check
cargo +1.96.0 check --workspace --all-targets
cargo +1.96.0 clippy --workspace --all-targets -- -D warnings
cargo +1.96.0 test --workspace --locked
pnpm install --frozen-lockfile
pnpm run visual-renderer:build
pnpm run visual-renderer:typecheck
pnpm run visual-renderer:test
uv sync --frozen
uv run python -m unittest discover
python3 -m unittest discover .tekton -p '*_test.py'
(cd infra/pulumi && bun install --frozen-lockfile && bun run build && bun run test)
docker compose config --quiet
git diff --check
```

Relative documentation links must resolve locally. The Pulumi tests inspect declarations with mocks and do not contact Kubernetes, Authentik, Ceph, or PostgreSQL.

## Focused Telemetry Checks

Use focused checks while changing telemetry, then run the full sequence above before acceptance:

```bash
cargo +1.96.0 test --locked -p faktory-server observability
cargo +1.96.0 test --locked -p faktory-server profiling
cargo +1.96.0 test --locked -p faktory-server telemetry
cargo +1.96.0 test --locked -p faktory-server dropped_request_is_finalized_as_cancelled
cd infra/pulumi
bun run build
bun run test
cd ../..
```

Backend tests must cover endpoint pairing, fixed resource identity, target and level allowlists, credential-free profiler origins, stable low-cardinality profile tags, bounded shutdown, HTTP method and route classification, probe exclusion, status and outcome mapping, and cancellation counter balancing. Negative tests must show that raw paths, queries, IDs, headers, bodies, source, credentials, tokens, object data, renderer output, and arbitrary error text cannot enter server signals.

Pulumi declaration tests must cover two ObjectBucketClaims, generated credentials, separate storage classes, Barman policy, retention, hostname, data protection, telemetry, external ports, immutable images, and secret-free stack files. They must also cover one AMD64 visual worker, probes, port 8081, server URL wiring, and no public route. Security checks must cover UID/GID 65532, read-only root, no privilege escalation, dropped capabilities, disabled service-account tokens, 256 MiB memory-backed `/tmp`, worker-only `Unconfined` seccomp, server `RuntimeDefault`, server-only ingress, and empty worker egress.

Pipeline tests cover signed stable tags, trusted signers, `origin/main` ancestry, Cargo workspace version equality, and Gitleaks. Verify independent native AMD64 and ARM64 server builds and the separate AMD64-only visual-renderer build. Preview must publish indexes from verified immutable build results. Release must precheck and promote both full-SHA indexes without a rebuild. Both pipelines must return the complete immutable map in `published-images` without a deployment task. Inspect the [delivery contract](../operations/deployment-releases.md#delivery-declarations) for platform, runtime identity, and retry rules.

Publication pipelines run no packaged functional tests. Optional local visual checks exercise the AMD64 image with the Chromium sandbox enabled. The verifier checks seven colored canonical PNGs and safe `422` rejection of a GLB with an external reference.

Native renderer checks use the uv environment from `pyproject.toml` and `uv.lock`. Optional local packaged CadQuery checks use a native fixture and a runtime image for the host architecture. Invoke `/opt/faktory/env/bin/python -m renderer` with a project root, relative Python entrypoint, and empty materialized-model root. Choose an explicit multipart `Design`. Validate `outputs.json`, each output's worker artifacts and GLB frame, and the absence of server-owned shaded output. See [CONTRIBUTING.md](../../CONTRIBUTING.md) for pinned lock regeneration and a host-architecture smoke check using the four-output bench example. These checks do not gate publication or deployment or exercise remote AMD64 and ARM64 builds.

The Compose lifecycle in [CONTRIBUTING.md](../../CONTRIBUTING.md) exercises fresh-volume Garage initialization and server probes under exact disabled authentication mode. Local telemetry uses stdout. The isolated AMD64 visual renderer has no published port. Compose bypasses OAuth redirect validation and does not validate hosted MCP OAuth, TLS, OTLP export, Pyroscope, or Authentik.

## Required Protocol Coverage

For [MCP Skills](../architecture/mcp-skills.md), run `cargo +1.96.0 test --locked -p faktory-server mcp`. Tests must assert the exact tool inventory and deterministic complete input-schema digest. They cover resource/templates and Skill capabilities without directory reading, three skills and all six raw files, raw-byte size/digest, frontmatter agreement, exact get/read results, unknown/traversal URIs, invalid cursors, and bearer/scope/Origin rejection. Preserve binary resource images, semantic query images, and domain invariants. These in-memory tests use a deterministic authorizer; they do not prove deployed OAuth or external identity-provider behavior.

MCP tests cover authentication failures, complete model fields, view etag conflicts, default-view removal, finite camera values, and quaternion validation. Model metadata tests verify `updated_at`, ordered `current_successful_outputs`, and optional `current_successful_facts`. Exactly one output summary is primary and matches those facts. Empty summaries and absent primary facts represent no successful geometry.

## Required Storage and Render Coverage

Adapter and renderer tests must cover exact S3 keys, lowercase project digests, immutable v2 bundle writes, accepted result forms, invalid or absent `result`, GLB validation, bounded execution, restart reconciliation, and conditional view writes. Canonicalization fixtures must cover exact `faktory-project-v2` JSON and final LF, upload-order independence, strict ASCII paths, strict UTF-8 content, BOM and newline normalization, deterministic byte order, duplicate paths, every path rejection, file and byte limits, explicit entrypoint validation, and revision changes for every identity-bearing field.

Exact-key coverage must include project, model-release, rollout, manifest, and every `outputs/{output_id}` artifact path from [`../architecture/storage-rendering.md`](../architecture/storage-rendering.md). Tests must prove that only the primary path has canonical shaded and named-view objects. Tests must reject pre-cutover fixed-key artifacts after migration `0002`.

STL tests must cover the exact optional `exports/stl-v1/model.stl` key, cache hit without re-export, immutable writes, selected non-primary outputs, and current-successful gates. They must verify last-good access after failed replacement, concurrent miss deduplication, bounded admission independent of the normal render queue, revision races, and no render-state mutation on export failure. Native worker tests must cover exact project and dependency inputs, assembly placements, valid positive-volume solids, 0.1 mm and 0.1 rad tessellation, binary structure and 64 MiB limits, invalid output selection, and temporary-file cleanup. These checks do not establish printability.

Project MCP tests must prove the removal of singular `source` and old ordinary read/edit/stripped-patch tool schemas. Grouped tools require exactly `{action,input}`; action-specific fields belong in `input`. Reject flat arguments, unknown envelope/input fields, null input, and unsupported filters. `edit` remains direct. Model creation requires `model_id`, `name`, `files`, and `entrypoint` inside its input; optional requirements and hints retain empty defaults. Project resources return complete desired metadata, file contents, requirements, locks, and generated AGENTS.md. Preserve whole-project revision guards, rollback, protected sections, and name-only execution without rendering.

Historical locked-project fixtures must retain original canonical bytes and digests through readiness, immutable resource reads, and release closure validation. Exact historical guidance validation must reject forged or mixed guidance and noncanonical hints. Canonical no-op text edits and unchanged entrypoint or dependency updates preserve revision, timestamp, stored bytes, etags, and object inventory. Admission can reserve capacity. Rejection must release that capacity without a render. Substantive edits generate resource instructions and preserve historical objects. URI tests must expand advertised `{path}` templates with nested paths and reserved `#`, `/`, `:`, and `%` characters. The expanded URIs must resolve.

Workspace inputs reject unknown top-level and nested fields. Open resources retain desired-revision identity, metadata, entrypoint, requirements, locks, complete AGENTS.md, file hashes and canonical links, without other bodies. File resources preserve desired and exact revisions, empty content, final-newline presence, and revision metadata. Glob tests cover ASCII syntax, literal separators, component-local wildcards, recursive `**`, 1,024-byte patterns, canonical order, a 1,000-path cap, and truncation. Grep tests cover regex rejection, include globs, canonical order, one-based lines, result limits, and 2,000-byte UTF-8-safe line truncation. Runtime tests enforce the 1,024-byte regex limit independently of JSON Schema character counts.

Retained test-only stripped-patch and line-read helpers preserve primitive regression coverage, not public MCP interfaces. Public text edits cover the exact replace/insert schema, ordered transactions, unique overlapping matches, bounds, protected AGENTS.md, stale revisions, no-ops, and rollback. Successful source changes schedule one render; failed edits schedule none.

Model-release tests must cover stable SemVer parsing, global per-model monotonic publication, byte-identical idempotence, immutable version conflicts, READY revision checks, required package layout, release hashes, and prerelease or build rejection. List and get tests must cover exact metadata, complete closure identities, content-hash file indexes, omitted file bodies, and exact source or docs reads through exact immutable file resources. Namespace tests must cover exact hyphen replacement, the unconditional `m_` prefix, leading digits, keywords, root-package imports, and no `faktory_model` import alias. Tests must prove that only the root entrypoint executes automatically.

Dependency tests must cover exact same-major ranges, 64 direct requirements, highest-compatible direct locks, project revision and release hashes, transitive traversal, own-package imports, and explicit major adoption. They must reject cycles, self-dependencies, undeclared cross-model imports, release or revision conflicts, missing or corrupt releases, 65 unique dependency models, depth nine, and normalized dependency package source above 64 MiB. Deduplication tests must count one shared exact node once and exclude root and non-package files from the source-size sum. Tests must not imply protection against dynamic malicious imports or reject fixed-runtime and standard-library imports.

Rollout tests must prove durable publication intent, same-major minor and patch adoption, no automatic major adoption, deterministic `AGENTS.md` regeneration, per-consumer idempotence, restart resume, concurrent consumer re-evaluation, failed-render advancement, and ordinary last-good preservation. Retry tests must prove that no dependency is re-resolved.

Migration tests must preserve `0001-model-project-bundles` in ordered registration and run `0002-model-dependency-cutover` afterward. They must cover unknown or newer ledgers and old-binary fail-closed behavior. Restart tests must stop after every list, page, delete, empty verification, and ledger write boundary. Tests must prove complete deletion under `models/`, `libraries/`, `system/library-rollouts/`, and obsolete migration `items/` and `backup/` subtrees. They must prove that every completion ledger remains, every target prefix is empty before `0002` completes, and no conversion, backup, alias, rollback, render, or external call occurs.

Post-cutover multipart tests must prove that each successful revision has `outputs.json`. Revisions without it must fail closed. Migration tests own deletion of all pre-cutover revisions.

Renderer tests must validate the `faktory_design.v1` API and direct legacy CadQuery values. Explicit-design tests must cover 1 and 64 outputs, declaration order, all three roles, each accepted geometry type, and exactly one primary. Boundary and negative tests must cover 0 and 65 outputs, duplicate IDs, the 64-byte ID limit, every ID syntax rejection, unknown fields, invalid roles, unsupported geometry, and zero or multiple primary outputs. Legacy normalization must map `Assembly` to primary `assembly` and `Workplane` or `Shape` to primary `part`, always with ID `primary`.

Renderer tests must validate each output's total compound and assembly component volume in cubic millimetres. Overlap fixtures must prove that components count independently without a boolean union. Tests must validate source-coordinate axis-aligned x/y/z dimensions in millimetres before glTF export.

Renderer tests must validate each output's non-empty, well-formed preview SVG and GLB, fixed projection names, and seven technical projections. Tests must enforce the exact and adjacent per-GLB and aggregate worker-bundle boundaries from [`../architecture/design-bundles.md`](../architecture/design-bundles.md) without oversized fixtures. Python coverage must accept 64 outputs with deterministic manifest order and reject aggregate overflow before atomic publication; Rust must independently reject aggregate overflow before rasterization or complete result construction. Technical orientation fixtures must verify each exact camera direction and screen-right vector through the explicit `gp_Ax2` basis. Rust rasterization tests must validate signatures, exact 640x480 dimensions, deterministic bytes, opaque white background, the 512 KiB cap, and complete output construction. Missing, oversized, or malformed output and invalid facts must fail the complete design bundle before metadata advancement.

Visual-worker camera tests cover source-to-Three mapping, all canonical direction and screen-right pairs, and derived screen-up. They cover perspective framing and the 82 percent fill rule. Actual Chromium renders verify GLB colors and materials, lighting, opaque 640x480 output, and every canonical orientation. Cross-platform bytes can differ.

View-camera tests cover perspective and orthographic saved views. The orthographic worker camera uses the saved effective vertical span.

Visual RPC tests must reject a wrong method, content type, header count, base64 encoding, schema, recipe, camera, GLB, image name, order, MIME type, dimensions, alpha, and size. Validator tests must cover each exact and adjacent 64 MiB request, 16 KiB header, 2 MiB image, and 24 MiB response bound without requiring oversized fixtures. They must cover concurrency one, queue capacity eight, saturation, the complete fixed 60-second deadline, stable `504 render_timeout` mapping, browser or render rejection recovery, and malformed responses. Deterministic cancellation tests must prove that pending disconnects immediately free queue capacity and active disconnects close browser work, dispose harness data, release the slot, and admit the next request. Tests must also prove that late completion cannot write a second response or create an unhandled rejection. Route interception tests and the packaged Chromium verifier must prove that external GLB dependencies and outbound browser requests fail with safe bounded diagnostics.

Replacement tests must prove atomic current-success advancement only after the manifest, every declared output artifact, primary shaded set, summaries, and facts validate. Injected failure at every output and write boundary must preserve the complete prior bundle. No model record can expose mixed revisions, mixed output sets, or facts from another manifest. Pending and active replacements must preserve the same last-good data. A first-render failure must leave the manifest, summaries, artifacts, and facts unavailable while it exposes safe failure state. Tests must prove that no partial output success exists.

Manifest tests must cover exact `faktory-outputs-v1` bytes, final LF, declared order, finite non-negative facts, one primary, unknown-member rejection, and immutable collision behavior. Access tests must enforce current-success gates, immutable conflicts, recipe-version invalidation, and last-good behavior.

Named-view cache tests must key multipart identity by project revision, primary output ID, view ID, etag, and recipe. They must cover hit, miss, in-flight deduplication, corrupt bytes, worker failure, and immutable conflicts. Revision, primary-output, and etag races before storage or return must produce conflict. Tests must prove that stale cache objects never become selectable. They must reject `output_id` on `query` action `view.render` and expose no non-primary named-view path.

Draft tests run the real Python renderer. They cover a build without a stored revision, a failure with its project line, an all-or-nothing change, step resources, one saved revision, and change requests.

MCP tests must snapshot the exact tool names and action-specific schemas, the text-only edit schema, and resource/template discovery. Exercise resources through the actual Streamable HTTP router: canonical collection/item links, MIME types, binary PNG blobs, text revision metadata, exact release file links, URI encoding, invalid aliases/traversal, missing/corrupt state, and bearer/scope/origin gates. Stored-image reads must not render on cache miss; only `query` action `view.render` may render on demand and must preserve semantic image blocks.

Text edit tests cover all placements, empty files and hints, unique matches including overlaps, no-ops, missing/forbidden anchors, unknown fields, 256-edit and byte bounds, generated AGENTS.md protection, normalization, ordered atomic failure, concurrent revision conflicts, one render per commit, and cancellation after spawned commit. Create must never upsert; file/view removal keeps guards and no model/release deletion is introduced. Image tests retain primary-only shaded behavior, every technical output, desired/rendered staleness, safe errors, saved-camera conversion, cache behavior, and identity races.

Timestamp tests must prove that accepted model creates, project edits, compatible model-release rollout revisions, and name edits change `updated_at`. Render-state transitions and view mutations must preserve it.

## Required Access Coverage

Disabled-mode checks cover `/health`, `/ready`, unauthenticated MCP, and signature enforcement at both print routes. Confirm that an absent `FAKTORY_AUTH_MODE` selects production and that invalid production configuration fails closed.

For hosted MCP integration, verify OAuth discovery, authorization-code security, `/oauth/oidc/callback`, and resource-bound Faktory access tokens. Verify rejection of Authentik access tokens at MCP routes. Exercise project creation and edits, exact file reads, and immutable release publication and reads.

Signed print coverage includes single STL and ZIP attachments, printable-output selection, expiry, invalid signatures, stale revisions, and last-good access. Cover save-page signature verification, no-store responses, and the attachment status codes in the [print protocol](../architecture/protocol.md#print-links). MCP provides links, and STL bytes travel through the signed attachment route.

Confidentiality tests must exclude private source, credentials, artifact bytes, and storage internals from server signals. Exact project source appears only in authorized MCP results. Open and release metadata omit indexed file bodies. Worker, export, rollout, and migration errors must preserve that boundary.

Inspect both runtime images for hardening. The visual worker excludes the Rust server and CadQuery environment. Launch checks verify `chromiumSandbox: true` and absence of `--no-sandbox`. Declaration tests verify the worker-only seccomp exception.

## Evidence Boundary

Source inspection, focused unit tests, the full local suite, mocked Pulumi declaration tests, Compose integration, pipeline execution, and deployed verification are separate evidence layers. Passing one layer must not be described as evidence for another. Repository checks and declarations prove neither pipeline execution nor live collector ingestion, backup completion, restoration, authentication, storage, routing, rendering, model mutation, preview operation, or production operation. Every live check requires explicit target authority.
