# Architecture

These documents define repository-implemented MVP behavior and identify implementation status where needed. They provide no evidence of a preview or production deployment.

| Document | Covers |
| --- | --- |
| [Overview](overview.md) | Components, request flows, trust boundaries, and exclusions. |
| [Protocol](protocol.md) | MCP tools and resources, signed print links, view concurrency, and internal visual RPC. |
| [MCP Skills](mcp-skills.md) | Embedded public workflows, complete raw-byte manifests, and unchanged transport/access boundaries. |
| [Model projects and dependencies](model-projects-dependencies.md) | V2 bundles, model releases, exact dependency closure, MCP operations, and compatible rollout. |
| [Multipart design bundles](design-bundles.md) | Versioned Python results, named outputs, primary selection, compatibility, and exclusions. |
| [Storage and rendering](storage-rendering.md) | Garage keys, render recipes, project revision state, and render caches. |
| [Access and authentication](access-authentication.md) | Hosted MCP OAuth, signed print access, visual-worker isolation, and data boundaries. |
| [Observability](observability.md) | Server logs, OTLP traces and metrics, and Pyroscope profiling. |
