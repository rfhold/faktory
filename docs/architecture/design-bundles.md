# Multipart Design Bundles

## Status and Authority

This document defines the implemented first-milestone multipart design-bundle contract. Direct CadQuery values remain supported through the documented one-output normalization. Repository state does not prove a preview or production deployment.

This document defines result normalization, output identity, roles, primary selection, artifact eligibility, and exclusions. [`storage-rendering.md`](storage-rendering.md) defines immutable keys and atomic revision advancement. [`protocol.md`](protocol.md) defines MCP and signed print access.

## Python Result API

The fixed renderer runtime provides the versioned source API `faktory_design.v1`:

```python
from faktory_design.v1 import Design, Output

result = Design(
    outputs=(
        Output(
            output_id="assembly",
            role="assembly",
            geometry=complete_assembly,
            primary=True,
        ),
        Output(
            output_id="bracket",
            role="part",
            geometry=bracket,
        ),
    )
)
```

`Design(outputs)` contains 1 through 64 `Output` entries. Each entry has `output_id`, `role`, `geometry`, `primary`, `printable`, and an optional `drawing` (default `None`). Both booleans default to false. `printable=True` includes the output in the print set, independent of its role or primary status. It records author intent and does not certify printability. The API rejects unknown fields.

`output_id` is stable source-defined identity within the design. It contains at most 64 ASCII bytes and matches `^[a-z0-9]+(-[a-z0-9]+)*$`. IDs are unique, and declaration order is significant for deterministic manifests and API summaries. A design has exactly one primary output.

`role` accepts only `assembly`, `part`, or `tool`. The role describes the output's design purpose. It does not alter render rules or grant manufacturing semantics. `geometry` accepts one CadQuery `Workplane`, `Shape`, or `Assembly`.

The top-level project variable remains `result`. A direct CadQuery `Assembly`, `Workplane`, or `Shape` remains valid. Faktory normalizes an `Assembly` to one primary output with ID `primary` and role `assembly`. It normalizes a `Workplane` or `Shape` to one primary output with ID `primary` and role `part`. This compatibility form has the same all-or-nothing behavior as an explicit `Design`.

Output IDs, roles, order, and primary selection come from evaluated source. They do not alter canonical project revision identity. Project files, entrypoint, direct requirements, and exact model-release locks remain the complete identity inputs. Source must produce the same design bundle for the same revision and lock closure. Nondeterministic artifact bytes can cause an immutable-write conflict and fail the render.

## Dimensioned drawings

An output can request one orthographic `Drawing`. Faktory projects the output's geometry, arranges dimension lines and labels, and renders the Night style. `Overall` measures a model axis. `Linear` measures between two model-space points along one axis in the projection plane. The points use millimetres regardless of display units. Derive feature points from the parameters that create the feature. Faktory does not infer which edges the author intended to measure.

The outline uses the same visible CAD edges as the technical projection. Dimensions use solid bounds and author-supplied points. The face fill uses a separate mesh and is omitted above 40,000 triangles. Millimetre labels show up to three decimal places. Inch labels use reduced fractions for multiples of 1/64 inch and otherwise show up to four decimal places.

Each drawing requires at least one dimension or annotation. The six principal views accept up to 12 dimensions and 12 annotations. `Drawing("iso", [], annotations=...)` accepts up to 12 annotations and no dimensions. The isometric camera looks from `(1, -1, 1)` with `(1, 1, 0)` to its right.

`Label(text, anchor)` and `Arrow(start, end)` use finite model-space `(x, y, z)` tuples in millimetres. The renderer projects these points with the same camera as the visible edges. It places labels in side columns and draws arrows over the geometry. The author chooses visible anchors. Hidden edges stay hidden, but annotations remain visible at any depth. Labels use the sheet alphabet and fit at most two lines of 240 pixels each. Arrows need at least eight pixels of length in the 1200 × 900 projection.

`Lens(text, anchor, zoom=4)` magnifies the visible edges around a projected point in a circular side detail. The source ring and detail use the same camera. The integer zoom (2–16) is relative to the main figure. Up to two lenses count toward the annotation limit. An empty detail or an overcrowded side column fails the drawing. Move the anchor closer to a visible edge, reduce zoom, or split the view.

Each drawing requires a passive SVG up to 4 MiB and a server-rendered PNG up to 2 MiB. Both use a 1200 × 900 canvas. See the [authoring example](../../skills/edit-model-projects/references/tools.md#dimensioned-drawings) for a right elevation. The [MCP contract](protocol.md#dimensioned-drawings) describes discovery and retrieval.

## Instruction sheets

`Design(outputs, instructions=sheet)` accepts a portrait `Sheet` or an ordered list or tuple of one to eight sheets. Each combines drawings from the design with a description, table and numbered steps. The primary output summary appends `"instructions":true` and, only for multiple sheets, `"instruction_pages":N`. Without instructions both fields are absent. Each instruction SVG counts toward the aggregate worker limit and has an 8 MiB cap. The server produces a PNG per page with a 4 MiB cap. Every page must succeed together. See the [MCP links](protocol.md#instruction-sheets).

## Required Artifact Set

Every declared output must produce all of these revision artifacts:

- one GLB, capped at 64 MiB;
- one preview SVG;
- one geometry facts object;
- seven technical PNG projections.

The canonical Python-worker bundle is capped at 192 MiB in aggregate before server rasterization. The aggregate includes the compact `outputs.json` bytes and, for every declared output, `model.glb`, `preview.svg`, `facts.json`, all seven technical projection SVGs, and any declared `drawing.svg` and `instructions.svg`. It is independent of, and does not replace, the 64 MiB limit on each GLB or any existing per-file validation. Unexpected files are outside the manifest, do not count toward the aggregate, and are never stored.

The Python worker sums only regular expected files with checked accumulation after the complete temporary bundle exists. It rejects and removes an over-limit temporary bundle before atomic publication. Rust independently sums the same exact expected files with checked accumulation after manifest validation and rejects an over-limit bundle before rasterization, shaded rendering, or complete in-memory output construction. Failures expose only safe generic renderer errors.

The production server declares a disk-backed 512 MiB `/tmp`. After the 192 MiB output allowance, the rest covers the 16 MiB canonical project, at most 64 MiB of deduplicated dependency package source, temporary metadata, filesystem overhead, and atomic worker publication. Local Compose instead declares a memory-backed `/tmp` tmpfs with `size=512m`; this capacity limit does not guarantee available memory. Default render concurrency remains one. The aggregate worker cap plus bounded technical and shaded images keeps the validated Rust result within the server's 2 GiB memory limit.

Each facts object contains total volume in cubic millimetres and source-coordinate axis-aligned x/y/z dimensions in millimetres. Assembly and compound volume retains the current component-sum behavior, so overlaps can count independently.

Only the primary output receives seven canonical shaded projections. Named-view renders also use only the primary output. Non-primary outputs have no canonical shaded set and no named-view render cache in this milestone.

MCP clients can request a signed binary STL download for a current-successful output that declares `printable: true`. STL is an optional on-demand export. It does not determine output identity. On a cache miss, the server runs `python -m renderer export-stl <project_root> <entrypoint> <dependency_root> <output_file> <output_id>` against the exact project and locked dependency closure. The renderer selects the requested output and tessellates its placed geometry with absolute 0.1 mm linear and 0.1 rad angular deflection. The export accepts valid positive-volume solids. The Python worker applies a 64 MiB `RLIMIT_FSIZE` during the STL write, then validates the binary file before publication; Rust validates the exported file and bytes again. Binary structure checks do not prove a watertight mesh, dimensional fitness, or printability. Export failure does not fail the revision or change its render state. See [`storage-rendering.md`](storage-rendering.md) for cache semantics and [`protocol.md`](protocol.md) for download behavior.

The complete immutable manifest is `outputs.json` with this canonical logical shape:

```json
{"format":"faktory-outputs-v1","outputs":[{"output_id":"assembly","role":"assembly","primary":true,"printable":false,"facts":{"volume_cubic_millimeters":1200.0,"size_millimeters":{"x":20.0,"y":10.0,"z":6.0}}}]}
```

The manifest contains exactly `format` and `outputs`. The worker emits `output_id`, `role`, `primary`, `printable`, and `facts`, in that order. Earlier manifests omit `printable` and contribute no print set entries. Outputs with drawings append `"drawing":true`. Each facts object contains exactly `volume_cubic_millimeters` and `size_millimeters`; size contains exactly `x`, `y`, and `z`. All values must pass the current finite, non-negative geometry validation. The stored manifest bytes use UTF-8 JSON without insignificant whitespace and end with one LF.

## Atomicity and Compatibility

All declared outputs are required. Faktory validates the manifest, aggregate worker-bundle capacity, every output's required artifacts, and the primary shaded set before any metadata advance. A missing, invalid, duplicate, oversized, or failed output fails the complete desired revision. Faktory does not publish a partial output set.

The current successful revision advances once after every immutable write succeeds. Its manifest, output summaries, primary facts alias, artifacts, and named-view basis advance together. A failure preserves the complete prior current-successful bundle. A first-render failure exposes no output manifest or artifacts.

The model-dependency cutover deletes every revision created before the v2 project contract. Every post-cutover successful revision contains `outputs.json`. The multipart manifest and output semantics otherwise remain unchanged.

## Source-Level Design Semantics

Projects and released model packages can expose ordinary Python helpers for constraints, interfaces, mating, placement, and output construction. These APIs remain source-level behavior under exact project revisions and model-release locks. Faktory does not persist or interpret them as structured server constraints.

The [`constraint_bench` example](../../renderer/examples/constraint_bench/) demonstrates this source-level pattern. One frozen, validated interface specification supplies the nominal leg dimensions, fit clearance, and guide-bushing offset. The part generators derive the base slots from the leg cross-section and fit clearance, then derive the router-template opening from those slots and the guide-bushing offset. The primary bench assembly reuses one leg geometry at four placements; the design exposes one leg output and no quantity metadata. It emits the router template as a fabrication tool with role `tool` and does not emit construction references or keepout geometry. The values are illustrative inputs, not manufacturing guidance, and Faktory does not interpret their relationships.

Concrete hardware definitions belong in exact immutable model releases. A change that affects physical geometry, fit, clearance, or mating interfaces requires a new major release. Minor and patch releases must remain physically and API compatible with every earlier release in that major. Faktory cannot infer compatibility from Python source; the publisher must choose the correct major version. Consumers adopt a new major through an explicit `dependencies.set` range change.

## Exclusions

This milestone adds no structured persisted constraints, server-side constraint solver, optional output failure, partial success, 3MF export, printability validation, or per-output named views. It adds no new project identity input, source exposure, untrusted-code sandbox, or mutable artifact semantics.
