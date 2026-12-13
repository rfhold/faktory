# Project Tools and Bounds

All inputs reject unknown fields. Model IDs are kebab-case ASCII, at most 64 bytes. Revisions are exact 64-character lowercase SHA-256 identities. Files use strict relative printable-ASCII POSIX paths, at most 1024 bytes and 255 bytes per component; no absolute paths, backslashes, empty, dot, or parent components.

Non-edit tools accept exactly `{action, input}`. Place the action-specific fields in `input`; do not flatten them or add a filter. `edit` accepts its direct text-edit object without an envelope.

Historical immutable AGENTS.md bytes can name retired tools. Use current release/file resource links instead; never rewrite historical guidance or recalculate its stored revision.

```json
{"action":"model.glob","input":{"model_id":"part","revision":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","pattern":"**/*.py"}}
```

File templates use ordinary `{path}` expansion for the whole nested path as one encoded component. For example, `nested/a#b:c%.py` becomes `nested%2Fa%23b%3Ac%25.py`. Reserved expansion, raw separators, and lowercase percent-encoding aliases are not accepted.

| Interface | Input and behavior |
| --- | --- |
| `resources/read` `faktory://models` | Metadata collection with canonical model links. |
| Model `/open` resource | Desired revision, file hashes and immutable links, full generated AGENTS.md, entrypoint, requirements, locks; other bodies omitted. |
| Model `/project` resource | Complete desired canonical bundle, not last-good source. |
| Model `/files` and `/revisions/{revision}/files/{path}` resources | File index with immutable links; full bounded UTF-8 file text and actual revision metadata. The whole path, including `/`, occupies one encoded URI component using canonical uppercase percent encoding; follow returned links. |
| `query` action `model.glob` | `model_id`, ASCII `pattern` (1-1024 bytes), optional `revision`; at most 1000 paths. `*`, `?`, classes do not cross `/`; valid `**` recurses. |
| `query` action `model.grep` | `model_id`, Rust regex `pattern` (1-1024 UTF-8 bytes), optional ASCII `include` glob and `revision`; `limit` default 100, maximum 1000; matching text at most 2000 UTF-8 bytes per line. |
| `create` action `model.create` | `model_id`, `name` (1-200 UTF-8 bytes), `files`, `entrypoint`; optional `requirements` default [], `hints` default empty. No legacy source/dependencies fields. Existing IDs conflict. |
| `create` action `file.create` | `model_id`, `expected_revision`, `path`, `content`; existing paths are rejected, never replaced. |
| `edit` | Exactly `uri`, `expected_revision`, `edits` (1-256). Desired file or hints URI only; atomic text operations. |
| `destroy` action `file.destroy` | `model_id`, `expected_revision`, `path`; generated AGENTS.md and the entrypoint cannot be removed. |
| `destroy` action `model.destroy` | `model_id` and `expected_revision`; permanently deletes an unpublished model without queued or active renders. Confirm the exact model and revision first. Retrying the same revision resumes interrupted cleanup. The ID cannot be reused. |
| `execute` | `model.set-name(model_id,expected_revision,name)`, `file.rename(model_id,expected_revision,from,to)`, `entrypoint.set(model_id,expected_revision,path)`, `dependencies.set(model_id,expected_revision,requirements)`. |
| `execute` action `model.render.retry` | `model_id`; retries failed desired revision with stored exact lock closure, never re-resolves releases or changes revision identity. |

Creation accepts 1-256 caller files, each and combined normalized content at most 1048576 bytes. Entrypoint is an existing nonempty `.py` file. At most 64 direct requirements; each range is exactly `>=MAJOR.MINOR.PATCH,<NEXT_MAJOR.0.0`, stable versions only. The server resolves highest compatible releases on creation or explicit `dependencies.set`; callers never supply locks. Packages import through `faktory_models.m_<model_id_with_hyphens_replaced_by_underscores>`, never `faktory_model`. Cross-model imports require a direct requirement; transitive-only imports are invalid. No external package installer or hostile-code sandbox exists.

Each text edit is `{operation:"replace",old_text,new_text}` or `{operation:"insert",text,placement,anchor?}`. Replace requires a nonempty unique match, counting overlaps. Insert requires nonempty text. Start/end placements reject anchors; before/after require a nonempty unique anchor. Edits run in array order, reject no-ops, and commit as one revision with one render. Generic file edits cannot target AGENTS.md or immutable revision URIs. Edit `/hints` for the user body, including empty hints. Hints allow headings level two or lower, not top-level headings. Name-only execution does not schedule source rendering.

Canonical UTF-8 normalization removes one leading BOM, normalizes LF, and preserves final-newline presence. Hashes cover the canonical bundle including generated AGENTS.md, requirements, and locks. Never hand-recalculate or override a server revision. Closure bounds are 64 dependency models, eight edges deep, and 64 MiB materialized package source; cycles, self-dependencies, conflicting identities, missing or corrupt releases fail.

Generated AGENTS.md is limited to 1048576 bytes, and the complete final canonical bundle to 16777216 bytes. Caller-owned empty files are valid except for the entrypoint. Paths and exact file identity are case-sensitive and are validated, not rewritten; no symlink, directory, or device entries are supported.

## Dimensioned Drawings

Use the same millimetre values for geometry and measurement points. This right elevation looks along negative X, with Y across the page and Z up.

```python
import cadquery as cq
from faktory_design.v1 import Design, Drawing, Linear, Output, Overall

inch = 25.4
w, h = 4.5 * inch, 8 * inch
leg = (cq.Workplane("XY").box(1.5 * inch, 12 * inch, 16 * inch)
       .faces(">X").workplane().rect(w, h).cutThruAll())
detail = Drawing("right", [
    Overall("y"), Overall("z"),
    Linear((0, -w/2, 0), (0, w/2, 0)),
    Linear((0, 0, -h/2), (0, 0, h/2)),
], units="in")
result = Design((Output("leg", "part", leg, primary=True, drawing=detail),))
```

Choose `front`, `back`, `left`, `right`, `top`, or `bottom`. Supply up to twelve dimensions, at most six per visible axis. Use `Overall` for the projected part extents. For `Linear`, vary one visible axis between endpoints within the projected bounds. Choose `units="mm"` or `units="in"` for labels. Faktory places the dimensions and renders the drawing.

Read the model resource after rendering. Check that the current successful revision matches your edit. Follow the output's `image/png` link in `drawing_outputs` and check the projection, sizes, and label spacing. Use the `image/svg+xml` link for the vector original. For a published version, read its `/releases/{version}/outputs` index instead.

## Annotated Views and Print Sets

Use `iso` for an isometric view without dimensions. Principal views accept both dimensions and annotations. Supply at least one dimension or annotation. Use up to twelve annotations per drawing.

```python
import cadquery as cq
from faktory_design.v1 import Arrow, Design, Drawing, Label, Lens, Output, Sheet

plate = cq.Workplane().box(40, 20, 4)
lift = 30
exploded = plate.union(plate.translate((0, 0, lift)))
view = Drawing("iso", [], annotations=[
    Lens("Upper plate", anchor=(20, -10, lift + 2), zoom=4),
    Label("Base", anchor=(-20, -10, 2)),
    Arrow(start=(0, 0, lift - 2), end=(0, 0, 2)),
])
result = Design([
    Output("exploded", "assembly", exploded, primary=True, drawing=view),
    Output("plate", "part", plate, printable=True),
], instructions=Sheet("Stack two plates", drawings=[("exploded", "Fit")]))
```

Choose visible points on the placed geometry in millimetres. The renderer omits hidden edges but always displays annotations. Keep each label short enough for two lines. Check each arrow direction in the PNG. An arrow needs at least eight pixels of projected length.

Use up to two `Lens` annotations to enlarge small features. Pick an anchor on a visible edge and an integer `zoom` from 2 to 16 (default 4). The ring marks the magnified area. Reduce zoom if the detail misses the feature. Leave space in the side columns for the enlarged circles and their captions.

Set `printable=True` on each output that belongs in the print set. The default is `False`. Omit the flag on exploded views and reference geometry.

## Instruction Sheets

Attach a `Sheet` to the design. Reference one or two distinct outputs that already declare drawings. Use the model parameters for cut sizes and offsets. The optional table accepts 2–6 columns and 2–8 rows, including the header. Use at most six numbered steps. Keep text short: the renderer rejects unsupported glyphs and content that overflows one page.

```python
from faktory_design.v1 import Sheet

sheet = Sheet(
    title="Shelf bench",
    description="All dimensions in inches. Use the same stock for all four boards.",
    drawings=[("left-leg", "Leg detail"), ("assembly", "Front elevation")],
    table=[("Part", "Qty", "Size"), ("Top", "1", "48 x 12"),
           ("Leg", "2", "12 x 16"), ("Shelf", "1", "36 x 4.5")],
    steps=[("Cut", "Cut a centered opening through each leg."),
           ("Fit", "Rest the shelf on both sills. Check that the ends sit flush."),
           ("Fasten", "Drive screws through the top into both legs."),
           ("Finish", "Fill the screw holes and sand flush.")],
)
result = Design(outputs, instructions=sheet)
```

For multiple pages use `Design(outputs, instructions=[parts_sheet, assembly_sheet])`. Supply one to eight sheets in reading order. Each page starts its own numbered steps. Check the successful revision. Read `instruction_outputs` from the model or the exact release output index. Group links by `page` and inspect each PNG. Check the labels, table values and step order against the model. Each SVG link returns one complete vector page.

## Companion Author Guidance

Companions serve general CAD projects, not only woodworking.
Create optional `companion/index.html`, `companion/style.css`, and UTF-8 `.svg` or `.json` files below `companion/assets/`.
Use normal `file.create`, text `edit`, and `file.destroy` operations with the current desired revision guard.
Every accepted companion edit changes the canonical project revision and schedules CAD work.
No special tool, uploaded browser file, authored script, or geometry-bounds inference exists.

Use native passive HTML and local CSS for a free-form layout.
Do not include events, forms, frames, external links, remote resources, `meta`, or `base`.
Passive `@page` and `@media print` CSS rules support print layout.
Inline SVG supports diagrams; asset IDs use `assets/name.svg` or `assets/name.json`.
Keep Python, dependencies, guidance, credentials, and secrets outside the selected companion namespace.
The browser receives only this sanitized presentation from the current-successful revision, not generic project source.

Minimal non-woodworking `companion/index.html`:

```html
<article>
  <h1>Sensor bracket</h1>
  <fk-callout>Confirm cable clearance before installation.</fk-callout>
  <fk-measurement label="Mount spacing" value="40" unit="mm"></fk-measurement>
  <details><summary>Inspection</summary><p>Check that the cable clears the bracket edge.</p></details>
</article>
```

Optional kit version `1` components also include `fk-tabs`, `fk-steps`, `fk-asset`, and `fk-cut-layout`.
Tab panels use `data-tab`; steps use direct child `section` elements.
Assets use `data-companion-asset` with a local asset ID.
Native HTML remains valid without kit-specific layout.

Optional explicit board example:

```html
<fk-cut-layout data-companion-asset="assets/cuts.json"></fk-cut-layout>
```

`companion/assets/cuts.json`:

```json
{"kind":"board","input":{"units":"mm","kerf":3,"stock":[{"id":"board","length":2400,"count":2}],"parts":[{"id":"leg","length":700,"count":4}]}}
```

Sheet requests use `kind:"sheet"` with `units`, `kerf`, `stock`, and `parts` in `input`.
Stock entries use `id,width,height,count,grain`; parts also require boolean `rotate`.
Grain is `none`, `x`, or `y`.
Use explicit millimetres and quantities; never derive cut lengths from bounding boxes.
Supply net stock after trim and miter lengths between outside points.
No separate trim or miter field exists.
The deterministic board and guillotine heuristics validate placements and report stock use, waste, and cut complexity.
They do not promise global optimality or safe machine cut order.

The companion namespace has a 524288-byte input budget, 1048576-byte compiled output limit, and at most 64 assets.
Parsed documents have at most 16384 nodes and depth 64.
SVG preflight applies these bounds before recursive parsing and rejects DTDs and entity declarations.
Runtime documents allow at most 16 cut widgets and 128 asset references.
An aggregate runtime budget allows 16384 nodes and 1048576 charged bytes across source, styles, assets, components, widgets, and cached clones.
Duplicate references reuse layout and SVG blob caches; each clone still consumes the budget.
All caller files still share the project's 1048576-byte normalized content limit.
Invalid companions leave successful geometry intact.
Pending or failed replacements retain last-good presentation and a stale warning.
The trusted parent prints through an explicit user action; authors cannot supply print scripts.
