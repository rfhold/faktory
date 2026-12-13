# Architecture Overview

## Status

Faktory serves model and render operations through MCP. Artifacts is the sole model UI. The headless service preserves v2 projects, exact stored revisions, immutable model releases, and both render workers. It needs no model migration. Preview and production declarations include object buckets, database backups, and telemetry destinations.

## MVP Components

| Component | Responsibility |
| --- | --- |
| Rust server | Own model metadata, view mutations, render coordination, MCP, OAuth, and signed print links. |
| Artifacts | Provide the model UI through MCP resources and tools, plus signed downloads for printable outputs. |
| Garage | Persist model metadata, immutable v2 projects, model releases, revision artifacts, rollout and migration state, recipe-versioned shaded images, and named-view JSON objects. |
| CadQuery renderer | Materialize one trusted project and its exact model dependency closure, execute the root entrypoint, and produce each declared output. |
| Visual renderer | Render primary-only canonical and named-view shaded PNGs through isolated Node, Playwright, Chromium, and a Three.js recipe. |
| Authentik | Authenticate users for hosted MCP OAuth. |
| Hosted MCP OAuth | Authorize production MCP clients with resource-bound access tokens. |
| Telemetry integrations | Emit bounded server logs, traces, metrics, and optional CPU profiles. |

The MVP runs one server replica and one AMD64 visual-renderer replica. This avoids distributed render ownership. Availability and horizontal scaling are not MVP guarantees.

## Data Flow

1. An MCP principal creates a model or applies file, entrypoint, dependency, or hint edits through MCP; production uses hosted OAuth, while disabled mode admits unauthenticated local access.
2. The server normalizes the project, resolves declared direct model releases, validates the exact transitive closure, regenerates `AGENTS.md`, hashes the canonical bundle, writes an immutable project revision, and records it as desired.
3. The CadQuery renderer evaluates the entrypoint, normalizes its result, and produces each declared output's GLB, preview, facts, and technical projections.
4. The server rasterizes every technical set and sends only the primary GLB for seven canonical shaded PNGs.
5. The server advances the current successful revision only after the manifest and every required artifact persist. It stores all output summaries and reports `READY`.
6. On any output failure, the server preserves the complete prior successful design bundle and reports `FAILED` for the desired revision.
7. MCP clients read model metadata and available artifacts through MCP resources.
8. MCP clients manage shared named views through MCP tools. The visual renderer renders one exact saved view on request.

MCP supplies signed print links for outputs that declare `printable: true` in the current successful revision. The export uses the exact project and dependency closure. Later requests use the immutable recipe-versioned cache. STL failure leaves the successful render intact. [`design-bundles.md`](design-bundles.md) defines the format and printability limits.

## Exclusions

The MVP excludes release mutation, release yanking, prerelease versions, external dependency installation, CQGI parameters, hostile-code sandboxing, and multi-replica rendering. It also excludes structured server constraints, partial output success, 3MF export, printability guarantees, and per-output named views. The fixed renderer runtime and Python standard library remain available to trusted code. The visual renderer supports AMD64 only.

[`model-projects-dependencies.md`](model-projects-dependencies.md) defines project identity, model releases, exact dependency closure, MCP file operations, and compatible rollout. [`design-bundles.md`](design-bundles.md) defines multipart results. [`storage-rendering.md`](storage-rendering.md) defines replacement rendering.
