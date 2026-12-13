# Index

| Path | Info |
| --- | --- |
| [crates/faktory-server/](crates/faktory-server/) | MCP, hosted OAuth, signed print routes, storage, and render coordination. |
| [docs/](docs/) | Architecture, operations, and quality contracts. |
| [skills/](skills/) | Compile-time public MCP workflow assets; distinct from generated project AGENTS.md. |
| [apps/visual-renderer/](apps/visual-renderer/) | Isolated Chromium worker for shaded views and projections. |
| [compose.yaml](compose.yaml) | Deterministic local Faktory, Garage, and PostgreSQL integration topology. |
| [Dockerfile](Dockerfile) | Server image with CadQuery and a separate visual-renderer image. |
| [infra/pulumi/](infra/pulumi/) | Preview Kubernetes, PostgreSQL, Authentik, and networking declarations. |
| [.tekton/](.tekton/) | Preview and release image publication and Pulumi delivery pipelines. |
| [Cargo.toml](Cargo.toml) | Rust 1.96, edition 2024 workspace policy and shared dependencies. |
| [pyproject.toml](pyproject.toml) | Python and CadQuery renderer environment contract. |
| [renderer/environment.yml](renderer/environment.yml) | Production-image conda input; committed explicit locks are under `renderer/conda/`. |
| [CONTRIBUTING.md](CONTRIBUTING.md) | Local generation and validation commands. |

# Hints

- Read [docs/README.md](docs/README.md) before changing behavior or contracts.
- Artifacts provides the model UI. Follow [the protocol contract](docs/architecture/protocol.md) for MCP and signed print links.
- Preserve stored project and release bytes. Project and dependency source remain MCP-only.
- Follow [the model-project contract](docs/architecture/model-projects-dependencies.md) for v2 projects, model releases, and MCP tools. Follow [the object-store migration contract](docs/operations/object-store-migrations.md) for the destructive cutover.
- Preserve Rust 1.96 and edition 2024. The Cargo workspace version defines the service release version.
- Keep uv authoritative for native renderer development and tests; image builds consume the committed conda explicit lock matching BuildKit `TARGETARCH`.
- Keep planned behavior distinct from implemented and deployed behavior in documentation.
- Do not add secrets, credentials, generated model artifacts, or local object-store data.
- Use `agentic-documentation` for documentation changes and `planning-changes` before runtime, storage, rendering, authentication, MCP, or delivery behavior changes.
