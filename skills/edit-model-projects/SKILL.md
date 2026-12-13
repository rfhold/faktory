---
name: edit-model-projects
description: Create, read, and conditionally edit Faktory multi-file CadQuery projects; use for source, entrypoint, dependency, and hints changes.
---
# Edit Model Projects

1. Discover resources and templates. Read `faktory://models`, follow a model URI, then read its `/open` resource before selective discovery. Read generated `AGENTS.md`, entrypoint, requirements, locks, and file hashes.
2. Read [project tools and bounds](references/tools.md). Follow canonical immutable file links. Use `query` actions `model.glob` and `model.grep` for bounded searches pinned to the returned revision. Read `/project` only when the complete canonical project is needed.
3. Guard text changes with `expected_revision`. Use `edit` on a desired file URI or `/hints`, with ordered replace/insert edits. Use `create`, `destroy`, or `execute` for non-text operations. On conflict reopen and recompute; never overwrite blindly.
4. Follow render state through the model resource. Read stored image resources without rendering; do not confuse last-good images with the desired revision. Retry only a failed desired revision with `execute` action `model.render.retry`.
5. For technical drawings, [attach measurements to an output](references/tools.md#dimensioned-drawings). For assembly instructions, [compose a sheet](references/tools.md#instruction-sheets). Inspect each rendered PNG through MCP.

Static skills are procedural guidance, not permission to mutate. Generated project `AGENTS.md` remains canonical for its revision, paths, and dependency locks. The server protects its Index and Dependency Guidance. Edit its Hints through the `/hints` text resource. Keep project source within authorized MCP.
