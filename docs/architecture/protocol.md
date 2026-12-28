# Protocol

## Authority

Faktory serves Streamable HTTP MCP at `/mcp`. [`access-authentication.md`](access-authentication.md) defines local access and hosted OAuth. The server also exposes `GET /health` for liveness and `GET /ready` for readiness.

The MCP facade in [`crates/faktory-server/src/mcp/`](../../crates/faktory-server/src/mcp/) defines the public tool schemas and resource results. Print links use the separate signed HTTP endpoints below.

## Service

The interface registers one named tool per action, the grouped tools `create`, `destroy`, `execute`, and `query`, and text-only `edit`. Model, project, open, file, release, view, and stored-image reads use `faktory://` resources and templates. Source files remain MCP-only. All input objects reject unknown fields. The interface has no singular `source` field.

Stored canonical projections use `/images/{output_id}/{style}/{projection}` resources. Projection is isometric, front, back, left, right, top, or bottom; style is technical or shaded. Technical reads accept every current-successful output. Shaded reads accept only the primary. Missing outputs or images return not found. Resource reads return one bounded 640x480 `image/png` blob and separate JSON metadata without image bytes. Metadata includes selected output identity, dimensions, desired/rendered revisions, render state, MIME type, and `stale`; shaded metadata includes recipe `three-v2`. Pending or failed desired revisions retain the last-good image.

Saved views expose metadata and existing cached-image resources. A resource miss never renders. `query` action `view.render` accepts exactly `model_id` and `view_id` plus the action discriminator. It returns text, one semantic MCP PNG image block, structured metadata, and `isError: false`. Saved views render the primary only. The server rechecks successful revision and view etag before storage and return; concurrent changes fail safely. No per-output saved-view input exists.

Missing resources and invalid URI targets return MCP resource-not-found errors. Corrupt or unavailable stored state returns safe protocol errors without source or object-store detail. Tool operations retain safe structured invalid-argument, not-found, conflict, unavailable, and invalid-state errors. Worker failure or saturation makes on-demand work retryable. [`storage-rendering.md`](storage-rendering.md) defines caches and render advancement.

`desired_source_revision` contains the canonical project SHA-256 for the latest accepted creation, project edit, or compatible model-release rollout. `current_successful_source_revision` identifies the revision whose output manifest, artifacts, and facts remain available. The values can differ while a replacement renders or after it fails. A rerender of the same project keeps the two revisions equal. `render_state` describes work for the desired revision. `render_error` is empty except for a safe, bounded failure summary.

`current_successful_outputs` lists output summaries in manifest order. Each summary contains `output_id`, `role`, `primary`, and `facts`. Exactly one summary is primary. Its facts match `current_successful_facts`. Before the first success, the output list is empty and primary facts are absent.

## Live Events

The server advertises MCP events with push delivery. `faktory.changed` covers every change. `model.changed`, `work.changed`, and `request.changed` cover one kind. An optional `model_id` argument limits the stream.

Each payload contains `kind`, `model_id`, and a resource `uri`, with `state`, `revision`, `step`, or `note` when they apply. Notices contain no project source.

The server keeps 512 recent notices in memory. A client can resume from its last cursor. A truncated start means that the client missed notices and must read the resources again. A stream lasts five minutes, sends a heartbeat every 15 seconds, and shares a limit of 32 streams.

## Named Views

A named view stores an ID, display name, target XYZ, rotation quaternion XYZW, projection, camera distance, vertical field of view in degrees, orthographic scale, and opaque etag. Rotation quaternions must be finite and non-zero and are normalized by the server. Numeric camera fields must be finite and positive where applicable. Perspective views use distance and field of view; orthographic views use distance and orthographic scale.

For orthographic views, `orthographic_scale` means the effective visible vertical span `(top - bottom) / zoom`. It does not encode a separate zoom value. The perspective footprint at the target is `2 * distance * tan(vertical_fov / 2)`.

[`Model Projects and Dependencies`](model-projects-dependencies.md#resource-first-mcp-interface) documents the view actions and etag guards. The server assigns opaque view IDs and replacement etags. `view.set-default` selects a current view for the model. Removal of the default view clears `default_view_id`. Views are shared model state.

## MCP Geometry

The model metadata resource includes `glb_outputs`, an array of `output_id`, `uri`, and `mimeType` records. The array is empty before the first successful render.
`resources/read` on `faktory://models/{model_id}/revisions/{revision}/outputs/{output_id}/model.glb` returns one standard binary resource with MIME type `model/gltf-binary` and a base64 `blob`.
The resource serves stored GLB bytes up to 64 MiB before base64 encoding. A read never starts a render or an export.
The revision URI serves only the current successful revision. If a replacement render fails, the last successful revision remains readable.
`faktory://models/{model_id}/releases/{version}/outputs` lists a published release's `project_revision` and `glb_outputs`, with a `primary` flag for each output.
Each link uses `faktory://models/{model_id}/releases/{version}/outputs/{output_id}/model.glb` and serves the exact published revision after the current render advances.
Missing outputs, unknown releases, and historical revisions requested through the revision URI return the resource-not-found error.

### Dimensioned drawings

Both the model metadata and the published release output index include `drawing_outputs`.
Each annotated output contributes two links with `output_id`, `uri`, and `mimeType`.
The links use the same directory and revision rules as `model.glb`:

| File | MCP MIME type | Contents |
| --- | --- | --- |
| `drawing.svg` | `image/svg+xml` | Vector drawing with outlined labels |
| `drawing.png` | `image/png` | 1200 × 900 preview of the same drawing |

`resources/read` returns the stored bytes as a base64 `blob`. Clients display the result without calculating dimensions or placing labels. The array is empty when no drawings are available.

### Instruction sheets

The model metadata and release output index expose `instruction_outputs` in page order. Each page has two primary-output links with a one-based `page` number: `instructions.svg` (`image/svg+xml`) and `instructions.png` (`image/png`) for page 1, then `instructions-2.svg` and `instructions-2.png` through page 8 as declared. An empty list means no instructions. Each 1200 × 1600 portrait page follows the binary read and revision rules for dimensioned drawings.

`instruction_pdf` is `null` without instructions. Otherwise it contains `output_id`, `mimeType: "application/pdf"` and a `uri` ending in `/outputs/{output_id}/instructions.pdf`. Read that URI with `resources/read` for the complete document as a base64 `blob` (64 MiB maximum before encoding). Faktory converts the stored vector sheets in order and adds selectable text for the built-in lettering. The release URI uses the published revision even after another render succeeds.

## Print links

`faktory://models/{model_id}` lists printable outputs in `print_outputs` as `{output_id, uri}` objects in manifest order.
`print_set_uri` points to the complete ZIP or holds `null` when the list is empty.
Read either resource with `resources/read` for JSON `{url, filename}`:

- `faktory://models/{model_id}/revisions/{revision}/outputs/{output_id}/print`
- `faktory://models/{model_id}/revisions/{revision}/print-set`

The `query` tool accepts `{"action":"model.print","input":{"model_id":"part","revision":"<current_successful_source_revision>","output_id":"left"}}` for the same result.
Omit `output_id` for the complete ZIP. The server accepts only the exact current successful revision.

`GET /print?token=…` returns a `model/stl` or `application/zip` attachment with `Cache-Control: private, no-store`.
Single files and ZIP entries use `{model_id}-{output_id}.stl`. The archive uses `{model_id}-print-set.zip`.
For sandboxed viewers, open `GET /print/save` in a separate tab with the same signed query as `/print`. The no-store page verifies the signature and expiry, starts the attachment request, and provides a retry link. The attachment endpoint checks the grant and current revision on every request.

The download allows two concurrent requests and limits the combined raw STL size to 128 MiB.
Invalid or expired links return `403`. Obsolete selections return `404`. Oversize sets return `413`.
Export geometry rejection returns `422`, unavailable capacity or storage returns `503`, and timeouts return `504`. A failed STL export leaves the model's render state unchanged.

## Internal Visual Renderer RPC

The server calls `POST /v1/render` on the private visual-renderer service. The request body uses `application/octet-stream` and contains the primary GLB of at most 64 MiB. Exactly one `X-Faktory-Render-Spec` header carries strict JSON as URL-safe, unpadded base64. The header has a 16 KiB limit. A canonical spec names `kind: canonical` and recipe `three-v2`. A view spec supplies `kind: view`, the recipe, and one complete bounded finite camera.

The response contains either all seven ordered canonical images or one image named `view`. The server and worker enforce recipe identity, names, order, `image/png`, opaque 640x480 pixels, 2 MiB per image, and 24 MiB total response size. The worker permits one active render and a queue of eight. Saturation returns `503`.

The worker starts a fixed 60-second deadline before queue admission and body consumption. The deadline covers queue wait, GLB receipt and validation, browser setup, model load, every frame, PNG validation, and response construction. Expiry removes pending work or requests closure of active browser context work, disposes private harness data, releases queue capacity, and returns `504` with `render_timeout` while the client connection remains available. Context cleanup has a bounded one-second grace period after cancellation. Failure to close within that grace marks the browser unavailable, starts browser shutdown, and makes readiness fail. Client disconnect follows the same cancellation and cleanup path without a second response. Browser failure preserves the persistent process when it remains connected; a disconnected browser makes readiness fail. The internal request carries no authorization header, follows no redirects, and relies on the network boundary in [`access-authentication.md`](access-authentication.md).
