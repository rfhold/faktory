# Access and Authentication

## Status

Explicit disabled and production authentication paths are implemented. The output-aware artifact routes reuse the same boundary under the approved multipart contract. Compose sets exact `FAKTORY_AUTH_MODE=disabled` and contains no identity provider. Pulumi declares the production Authentik application/provider and externally supplied secrets. No Authentik resource, OAuth client, session key, credential, or route has been created externally.

## Browser Access

In production, Authentik authenticates browser users. The Faktory server owns the resulting browser session and applies it to the static SPA, gRPC-web, and HTTP geometry requests. Browser clients do not send Authentik access tokens directly to application APIs.

Production requires HTTPS for the public URL and OIDC issuer. Userinfo, query strings, and fragments remain invalid. Missing `FAKTORY_AUTH_MODE` selects production rather than disabled mode, and missing or invalid production settings fail startup.

Disabled mode is accepted only through exact `FAKTORY_AUTH_MODE=disabled`. It applies no browser middleware or interceptor to the SPA, gRPC-web, or artifact routes, and serves MCP without OAuth or bearer authentication. Compose publishes this unauthenticated service on `0.0.0.0:8080` for `http://172.16.1.40:8080`. Use it only on a trusted private network, and restrict TCP 8080 with the host firewall. Garage remains loopback-only, and the visual renderer remains unexposed.

Every authenticated web user may list models, inspect render state, and retrieve every current-successful output's GLB, preview, and on-demand STL. The STL route uses the same browser-session middleware as other artifact routes; an MCP bearer token is not a browser session. Users may also list shared views, mutate them, and select a default view. Views target only the primary output and remain shared model state rather than per-user preferences.

## MCP Access

In production, the Faktory service is the hosted OAuth authorization server for MCP clients and uses Authentik for interactive user authentication. Authentik registers the strict browser callback `/oidc/callback` and hosted MCP resource-owner callback `/oauth/oidc/callback`. The shared resource-owner flow derives its login route as `/oauth/oidc/login` and resumes the owned `/oauth/authorize` endpoint after authentication. Dynamic client registration is enabled, including loopback redirect URIs required by local CLI clients such as OpenCode. MCP access tokens are Faktory-issued and resource-bound; browser sessions and Authentik tokens are not accepted as MCP bearer tokens. Disabled mode bypasses the hosted OAuth flow and redirect validation for local Compose. Absolute callback, authorization, and protected-resource metadata URLs still derive from `FAKTORY_PUBLIC_BASE_URL`, which Compose sets to `http://172.16.1.40:8080`.

Client ID Metadata Documents (CIMD), dynamic client registration, and loopback redirects use separate policy switches. `FAKTORY_OAUTH_ALLOW_CIMD` defaults to `false`; DCR or loopback support does not enable CIMD. The Pulumi program explicitly enables all three policies for its hosted preview and production declarations.

When CIMD is enabled, Faktory can retrieve a client metadata document from an HTTPS URL supplied as the OAuth `client_id`. The shared hardened fetcher disables redirects, applies time and response-size bounds, pins requests to approved DNS results, and rejects non-public destinations by default. `FAKTORY_OAUTH_CIMD_TRUSTED_PRIVATE_ORIGINS` can name a bounded comma-separated set of credential-free HTTPS root origins. Only exact listed origins can resolve to private addresses. Pulumi's optional `mcpOAuthCimdTrustedPrivateOrigins` list maps to that environment variable through the app Secret; an absent or empty list keeps the default deny policy. Validation limits the list to 16 entries, 512 bytes per parsed origin, and 4096 total bytes, matching the runtime bounds. It rejects wildcards, credentials, and non-origin URLs. The production stack declares only `https://waltr.holdenitdown.net`; preview declares only `https://preview-waltr.holdenitdown.net`. This exception does not grant trust to private networks generally or change OIDC identity mapping. These declarations and runtime controls do not prove live metadata retrieval.

Pulumi creates one 256-bit OAuth wrapping key for each configured version. The keyring names one active version and retains older versions for encrypted database records. Version identifiers use unique DNS labels. The configuration accepts from 1 through 32 versions. Pulumi stores key material as secret state and projects it only through the `faktory-oauth-wrapping-keys` Secret. A secret-derived checksum rolls the server pod after a keyring change. The runtime rejects a keyring that cannot decrypt required OAuth signing state.

Any authenticated MCP principal can create, discover, read, and edit model projects under the `faktory:use` scope. The same principal can read and publish immutable model releases. The principal can read one selected output's GLB or technical projection per resource call. Shaded projection and saved-view inspection remain primary-only. The MVP defines no narrower source-author or publisher role. Project source, dependency source, generated guidance, requirements, locks, and project docs remain MCP-only except selected sanitized companion presentation. MCP resources and tools expose canonical objects, not server filesystem paths or a second storage model. They expose no arbitrary object keys, Python execution arguments, renderer commands, storage credentials, STL bytes, or storage-internal metadata. GLB bytes appear only in authorized MCP binary resources and browser artifact responses. PNG bytes appear only in authorized binary resources or semantic query results. Browser artifact URLs and browser sessions do not apply to MCP. [`protocol.md`](protocol.md) defines resource/tool results and errors. [`model-projects-dependencies.md`](model-projects-dependencies.md) defines project, dependency, and release semantics.

Dimensioned drawings, instruction sheets and instruction PDFs use the same MCP authorization as GLBs. Only an immutable published version grants access to its historical render through the release resource.

## Print access

MCP clients with `faktory:use` can request a [print link](protocol.md#print-links).
The server derives the URL from `FAKTORY_PUBLIC_BASE_URL`. Anyone with the URL can start a download for five minutes.
The server signs the model, exact revision, single output or complete set, and expiry with a process-local HMAC-SHA256 key.
A restart invalidates prior links. The download route requires a valid signature even in disabled mode.
Neither browser cookies nor OAuth tokens grant access to this route. The server excludes the query string from request spans.
Only explicit `printable: true` outputs qualify. The server checks the current successful revision at issue, download, and response time.

## Visual Renderer Boundary

The visual renderer contains Node, Playwright, Chromium, and the render harness. It contains no SPA, Faktory authentication path, Rust server, or CadQuery runtime. The service exposes unauthenticated RPC only inside the cluster. A strict NetworkPolicy admits port 8081 only from the Faktory server pod and denies all worker egress. The worker therefore relies on network isolation for caller authentication.

For each job, the worker holds the GLB in memory behind a random loopback-only harness URL. It does not persist the model. Browser interception permits only the job page, model URL, and harness asset. It blocks all external requests, and a GLB with external dependencies fails.

Chromium retains its own sandbox. The launch config enables `chromiumSandbox` and does not pass `--no-sandbox`. The worker pod alone uses outer seccomp `Unconfined`. Kubernetes `RuntimeDefault` and a narrower tested profile deny syscalls or `chroot` that Chromium needs for its sandbox. This exception does not disable the Chromium sandbox and does not apply to the Faktory server pod, which retains `RuntimeDefault`.

The worker runs as non-root UID and GID 65532. Its pod disables service-account token mounts, prevents privilege escalation, drops all capabilities, uses a read-only root filesystem, and mounts a 256 MiB memory-backed `/tmp`. The declaration starts one replica on AMD64. Native ARM64 worker behavior remains unknown and unsupported.

## Data Safety

### Companion Exception

The authenticated browser also retrieves selected sanitized companion presentation for the current-successful revision.
[The companion specification](spec/companion.md) defines the exact namespace and six-field payload.
All other source, guidance, requirements, locks, and project documentation retain the MCP-only boundary.
The browser fetches the payload from Faktory, not the separate static host.
The host serves trusted static bytes without credentials, private HTTP content, persistence, or telemetry.
The opaque iframe receives content through a nonce- and revision-bound `MessageChannel`.
[Companion host operation](../operations/companion-host.md) defines separate cookie-domain and local-port precautions.

Credentials, project or dependency source, AGENTS content, requirements, locks, project docs, companion content, and artifact bytes never enter server signals or browser diagnostics.
Session identifiers, authorization codes, tokens, object-store internals, and raw renderer output follow the same restriction.
Authorized browser artifact routes intentionally deliver GLB, SVG, STL, and selected sanitized companion presentation.
Only authorized MCP resources and search tools return other project source text.
The model `/open` resource and model-release metadata results omit indexed file bodies.
File resources and bounded search tools return only requested content.
Authorized binary image resources and semantic `query` image results provide the only intentional PNG responses.
Render, export, companion, rollout, and migration failures expose only safe bounded summaries.

Browser Faro telemetry is the explicit exception to this strict server-signal contract. Its accepted collection and privacy boundary are defined in [`observability.md`](observability.md); the server exclusions above must not be used to imply that standard Faro collection is globally sanitized.
