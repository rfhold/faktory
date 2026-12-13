# Protocol

## Authority

[`proto/faktory/v1/faktory.proto`](../../proto/faktory/v1/faktory.proto) is authoritative for the versioned wire schema. Committed Rust bindings live in [`crates/faktory-proto`](../../crates/faktory-proto/). Buf generates browser TypeScript descriptors under `proto/gen/ts`; the Solid app uses them with `@connectrpc/connect-web`.

The repository implements the multipart protobuf, route, and model-dependency protocol behavior below. Repository state does not prove a preview or production deployment.

## Service

`faktory.v1.FaktoryService` provides unary `ListModels`, `GetModel`, `ListViews`, `PutView`, `DeleteView`, and `SetDefaultView`, plus server-streaming `WatchModels`. Production requires an authenticated browser session at the gRPC-web boundary. Explicit disabled mode admits the same calls without credentials. Compose exposes that mode at `http://172.16.1.40:8080` on a trusted private network; its public-base-derived absolute URLs use the same origin.

MCP remains outside the protobuf service contract. The resource-first interface in [`model-projects-dependencies.md`](model-projects-dependencies.md) registers `create`, text-only `edit`, `destroy`, `execute`, and exceptional `query`. Model, project, open, file, release, view, and stored-image reads use `faktory://` resources and templates. Source files remain MCP-only except selected sanitized companion presentation. All input objects reject unknown fields; singular `source` fields remain absent.

Stored canonical projections use `/images/{output_id}/{style}/{projection}` resources. Projection is isometric, front, back, left, right, top, or bottom; style is technical or shaded. Technical reads accept every current-successful output. Shaded reads accept only the primary. Missing outputs or images return not found. Resource reads return one bounded 640x480 `image/png` blob and separate JSON metadata without image bytes. Metadata includes selected output identity, dimensions, desired/rendered revisions, render state, MIME type, and `stale`; shaded metadata includes recipe `three-v2`. Pending or failed desired revisions retain the last-good image.

Saved views expose metadata and existing cached-image resources. A resource miss never renders. `query` action `view.render` accepts exactly `model_id` and `view_id` plus the action discriminator. It returns text, one semantic MCP PNG image block, structured metadata, and `isError: false`. Saved views render the primary only. The server rechecks successful revision and view etag before storage and return; concurrent changes fail safely. No per-output saved-view input exists.

Missing resources and invalid URI targets return MCP resource-not-found errors. Corrupt or unavailable stored state returns safe protocol errors without source or object-store detail. Tool operations retain safe structured invalid-argument, not-found, conflict, unavailable, and invalid-state errors. Worker failure or saturation makes on-demand work retryable. [`storage-rendering.md`](storage-rendering.md) owns caches and render advancement. Protobuf records remain metadata-only.

`Model.desired_source_revision` retains its protobuf name but contains the lowercase canonical project SHA-256 selected by the latest accepted project creation, project edit, or compatible model-release rollout. `current_successful_source_revision` identifies the project revision whose output manifest, artifacts, and facts remain available. They differ during a render and after a failed replacement, except that an explicit same-project rerender keeps them equal while work is pending. `render_state` describes work for the desired revision; `render_error` is empty except for a safe, bounded failure summary.

`Model.current_successful_facts` remains the primary output's facts for wire compatibility. The field is absent when no successful geometry exists. The schema adds `OutputRole` with `OUTPUT_ROLE_UNSPECIFIED`, `OUTPUT_ROLE_ASSEMBLY`, `OUTPUT_ROLE_PART`, and `OUTPUT_ROLE_TOOL`. A populated summary never uses `OUTPUT_ROLE_UNSPECIFIED`. `ModelOutputSummary` contains `output_id`, `role`, `primary`, and `facts`. A repeated `Model.current_successful_outputs` field contains every output in manifest order. It is empty when no successful geometry exists. Exactly one summary is primary, and its facts equal `current_successful_facts`.

Migration `0002-model-dependency-cutover` deletes revisions without an output manifest. Post-cutover successful revisions always provide explicit output summaries. `Model.updated_at` retains its current mutation semantics. List, get, snapshot, and change responses carry these fields in complete `Model` records.

## Watch Ordering

Every successful `WatchModels` stream sends exactly one `initial_snapshot` as its first message. That snapshot is authoritative at the stream's synchronization point and replaces the client's model collection. Every later message is `model_changed` and upserts the complete included model record. Model deletion is absent from the MVP, so no deletion event exists.

Clients must reject a stream whose first event is not `initial_snapshot`. Reconnection starts a new stream and replaces local state from its new snapshot; clients must not merge an old connection's pending events into the new snapshot.

## Named Views

A named view stores an ID, display name, target XYZ, rotation quaternion XYZW, projection, camera distance, vertical field of view in degrees, orthographic scale, and opaque etag. Rotation quaternions must be finite and non-zero and are normalized by the server. Numeric camera fields must be finite and positive where applicable. Perspective views use distance and field of view; orthographic views use distance and orthographic scale.

For orthographic views, `orthographic_scale` means the effective visible vertical span. The browser computes it as `(top - bottom) / zoom`. Applying a stored orthographic view resets camera zoom to `1`. Resize preserves the effective span. A perspective-to-orthographic toggle preserves the perspective footprint `2 * distance * tan(vertical_fov / 2)`. The reverse toggle derives distance from the same footprint. This bidirectional conversion prevents scale drift. A view saved by an older client can contain a scale that lost zoom information; the current client cannot reconstruct that old zoom.

`PutView` creates a view when `view.id` and `expected_etag` are absent. It updates a current view when both are present and the etag matches. The server assigns opaque UUID view IDs and replacement etags; clients must not interpret them. `DeleteView` requires the current etag. A mismatch returns gRPC `ABORTED`; missing models or views return `NOT_FOUND`; invalid fields return `INVALID_ARGUMENT`.

`SetDefaultView` selects an existing view for the model. Deleting the default view clears `default_view_id`. All authenticated web users share the same views and may mutate them.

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
For sandboxed viewers, open `/print/save` in a separate tab with the same signed query as `/print`. The no-store page starts the attachment request and provides a retry link. The attachment endpoint checks the grant and current revision on every request.
Read either resource with `resources/read` for JSON `{url, filename}`:

- `faktory://models/{model_id}/revisions/{revision}/outputs/{output_id}/print`
- `faktory://models/{model_id}/revisions/{revision}/print-set`

The `query` tool accepts `{"action":"model.print","input":{"model_id":"part","revision":"<current_successful_source_revision>","output_id":"left"}}` for the same result.
Omit `output_id` for the complete ZIP. The server accepts only the exact current successful revision.

`GET /print?token=…` returns a `model/stl` or `application/zip` attachment with `Cache-Control: private, no-store`.
Single files and ZIP entries use `{model_id}-{output_id}.stl`. The archive uses `{model_id}-print-set.zip`.
Invalid or expired links return `403`. Obsolete selections return `404`. Oversize sets return `413`.
Export failures follow the STL status codes below.

## Artifact HTTP

Project files, dependency source, generated guidance, requirements, locks, geometry, preview, projection, and companion content never travel in protobuf messages.
Source reads use authorized MCP resources and bounded search results, except selected sanitized companion presentation through authenticated HTTP.
Output summaries, facts, and `updated_at` travel in complete `Model` records.
Projection PNGs travel only in MCP binary resources or semantic query image results, never through browser artifact URLs.

`GET /artifacts/{model_id}/{revision}/companion` returns the six-field `faktory-companion-v1` JSON payload for the current-successful revision.
It returns `404` for absence or obsolete revisions and `422` for invalid presentation with a constant safe error.
Authenticated no-store `GET /runtime-config` returns `{"companion_origin":string|null}` from runtime environment configuration.
[The companion specification](spec/companion.md) owns exact fields, limits, render independence, and frame transport.

The server exposes `GET /artifacts/{model_id}/{revision}/outputs/{output_id}/model.glb`, `GET /artifacts/{model_id}/{revision}/outputs/{output_id}/preview.svg`, and `GET /artifacts/{model_id}/{revision}/outputs/{output_id}/model.stl`. These browser routes serve any declared current-successful output. The current routes, `GET /artifacts/{model_id}/{revision}/model.glb` and `GET /artifacts/{model_id}/{revision}/preview.svg`, remain stable aliases for the primary output. No primary STL alias, 3MF route, or MCP binary STL result exists.

Production requires a browser session. Explicit disabled mode requires no credentials. Each route serves an artifact only when `revision` matches the model's current successful revision. This gate includes the retained last-good revision after a failed replacement. A model without a successful render returns `404`. A request for any other revision or an output absent from that revision also returns `404`.

Successful responses use `model/gltf-binary` or `image/svg+xml` as appropriate. They use `Cache-Control: private, no-cache` and an entity tag derived from the project revision and selected output ID. Alias and output-aware routes for the primary return equivalent bytes and validators. All routes support conditional requests. GLB responses also support single-range requests.

STL success returns `200` with binary `model/stl`, `Content-Disposition: attachment` with filename `{model_id}-{output_id}.stl`, `X-Content-Type-Options: nosniff`, `Cache-Control: private, no-cache`, and the format-specific `"stl-v1:{revision}:{output_id}"` ETag. A matching `If-None-Match` returns `304` after cache lookup or export; STL does not implement GLB range handling. An absent model, non-current revision, or unknown output returns `404`. Export geometry rejection returns `422`, timeout returns `504`, and unavailable capacity, worker, invalid cached bytes, or storage returns `503`. A failed STL export does not change the model's render state.

The model page offers a download link for the selected output and current-successful revision. Its HTML `download` filename includes the revision; the HTTP attachment filename does not. The page shows an unavailable state before the first successful render.

## Internal Visual Renderer RPC

The server calls `POST /v1/render` on the private visual-renderer service. The request body uses `application/octet-stream` and contains the primary GLB of at most 64 MiB. Exactly one `X-Faktory-Render-Spec` header carries strict JSON as URL-safe, unpadded base64. The header has a 16 KiB limit. A canonical spec names `kind: canonical` and recipe `three-v2`. A view spec supplies `kind: view`, the recipe, and one complete bounded finite camera.

The response contains either all seven ordered canonical images or one image named `view`. The server and worker enforce recipe identity, names, order, `image/png`, opaque 640x480 pixels, 2 MiB per image, and 24 MiB total response size. The worker permits one active render and a queue of eight. Saturation returns `503`.

The worker starts a fixed 60-second deadline before queue admission and body consumption. The deadline covers queue wait, GLB receipt and validation, browser setup, model load, every frame, PNG validation, and response construction. Expiry removes pending work or requests closure of active browser context work, disposes private harness data, releases queue capacity, and returns `504` with `render_timeout` while the client connection remains available. Context cleanup has a bounded one-second grace period after cancellation. Failure to close within that grace marks the browser unavailable, starts browser shutdown, and makes readiness fail. Client disconnect follows the same cancellation and cleanup path without a second response. Browser failure preserves the persistent process when it remains connected; a disconnected browser makes readiness fail. The internal request carries no authorization header, follows no redirects, and relies on the network boundary in [`access-authentication.md`](access-authentication.md).
