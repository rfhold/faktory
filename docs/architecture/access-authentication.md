# Access and Authentication

## Status

Compose sets exact `FAKTORY_AUTH_MODE=disabled` and contains no identity provider. Pulumi declares the Authentik application and provider for hosted MCP OAuth. The declarations do not prove live authentication.

Production requires HTTPS for the public URL and OIDC issuer. Userinfo, query strings, and fragments remain invalid. Missing `FAKTORY_AUTH_MODE` selects production rather than disabled mode, and missing or invalid production settings fail startup.

Exact `FAKTORY_AUTH_MODE=disabled` serves MCP without OAuth or bearer authentication. Compose publishes this unauthenticated service on `0.0.0.0:8080` for `http://172.16.1.40:8080`. Use it only on a trusted private network. Restrict TCP 8080 with the host firewall. Garage remains loopback-only. The visual renderer has no host port.

## MCP Access

Faktory hosts the production OAuth authorization server for MCP clients and uses Authentik for interactive user sign-in. The Authentik application and provider retain their identity and register `/oauth/oidc/callback`. The resource-owner flow starts at `/oauth/oidc/login` and resumes `/oauth/authorize` after authentication. Hosted deployments enable dynamic client registration and loopback redirects for CLI clients such as OpenCode.

Faktory issues resource-bound MCP access tokens and rejects Authentik access tokens at the MCP boundary. Disabled mode bypasses hosted OAuth and redirect validation. Absolute callback, authorization, and protected-resource metadata URLs derive from `FAKTORY_PUBLIC_BASE_URL`.

Client ID Metadata Documents (CIMD), dynamic client registration, and loopback redirects use separate policy switches. `FAKTORY_OAUTH_ALLOW_CIMD` defaults to `false`; DCR or loopback support does not enable CIMD. The Pulumi program explicitly enables all three policies for its hosted preview and production declarations.

When CIMD is enabled, Faktory can retrieve a client metadata document from an HTTPS URL supplied as the OAuth `client_id`. The shared hardened fetcher disables redirects, applies time and response-size bounds, pins requests to approved DNS results, and rejects non-public destinations by default. `FAKTORY_OAUTH_CIMD_TRUSTED_PRIVATE_ORIGINS` can name a bounded comma-separated set of credential-free HTTPS root origins. Only exact listed origins can resolve to private addresses. Pulumi's optional `mcpOAuthCimdTrustedPrivateOrigins` list maps to that environment variable through the app Secret; an absent or empty list keeps the default deny policy. Validation limits the list to 16 entries, 512 bytes per parsed origin, and 4096 total bytes, matching the runtime bounds. It rejects wildcards, credentials, and non-origin URLs. The production stack declares only `https://waltr.holdenitdown.net`; preview declares only `https://preview-waltr.holdenitdown.net`. This exception does not grant trust to private networks generally or change OIDC identity mapping. These declarations and runtime controls do not prove live metadata retrieval.

Pulumi creates one 256-bit OAuth wrapping key for each configured version. The keyring names one active version and retains older versions for encrypted database records. Version identifiers use unique DNS labels. The configuration accepts from 1 through 32 versions. Pulumi stores key material as secret state and projects it only through the `faktory-oauth-wrapping-keys` Secret. A secret-derived checksum rolls the server pod after a keyring change. The runtime rejects a keyring that cannot decrypt required OAuth signing state.

The `faktory:use` scope grants access to model projects, immutable releases, model outputs, and shared views. The MVP defines no narrower source-author or publisher role. Project files, dependencies, generated guidance, requirements, locks, and project docs remain MCP-only. MCP resources and tools expose canonical objects. They expose no arbitrary object keys, filesystem paths, renderer commands, storage credentials, or STL bytes. [`protocol.md`](protocol.md) defines resource and tool results. [`model-projects-dependencies.md`](model-projects-dependencies.md) defines project, dependency, and release semantics.

Dimensioned drawings, instruction sheets and instruction PDFs use the same MCP authorization as GLBs. Only an immutable published version grants access to its historical render through the release resource.

## Print access

MCP clients with `faktory:use` can request a [print link](protocol.md#print-links).
The server derives the URL from `FAKTORY_PUBLIC_BASE_URL`. Anyone with the URL can start a download for five minutes.
The server signs the model, exact revision, single output or complete set, and expiry with a process-local HMAC-SHA256 key.
A restart invalidates prior links. The download route requires a valid signature even in disabled mode.
Both `/print` and `/print/save` require the signature. An OAuth token alone grants no print access. The server excludes the query string from request spans.
Only explicit `printable: true` outputs qualify. The server checks the current successful revision at issue, download, and response time.

## Visual Renderer Boundary

The visual renderer contains Node, Playwright, Chromium, and the render harness. It contains no Faktory authentication path, Rust server, or CadQuery runtime. The service exposes unauthenticated RPC only inside the cluster. A strict NetworkPolicy admits port 8081 only from the Faktory server pod and denies all worker egress. The worker therefore relies on network isolation for caller authentication.

For each job, the worker holds the GLB in memory behind a random loopback-only harness URL. It does not persist the model. Browser interception permits only the job page, model URL, and harness asset. It blocks all external requests, and a GLB with external dependencies fails.

Chromium retains its own sandbox. The launch config enables `chromiumSandbox` and does not pass `--no-sandbox`. The worker pod alone uses outer seccomp `Unconfined`. Kubernetes `RuntimeDefault` and a narrower tested profile deny syscalls or `chroot` that Chromium needs for its sandbox. This exception does not disable the Chromium sandbox and does not apply to the Faktory server pod, which retains `RuntimeDefault`.

The worker runs as non-root UID and GID 65532. Its pod disables service-account token mounts, prevents privilege escalation, drops all capabilities, uses a read-only root filesystem, and mounts a 256 MiB memory-backed `/tmp`. The declaration starts one replica on AMD64. It excludes the Debian node `jupiter`, where the default containerd AppArmor profile denies the `userns_create` operation that the Chromium sandbox needs. Native ARM64 worker behavior remains unknown and unsupported.

## Data Safety

Credentials, project or dependency source, AGENTS content, requirements, locks, project docs, and artifact bytes never enter server signals.
Authorization codes, tokens, object-store internals, and raw renderer output follow the same restriction.
Only authorized MCP resources and search tools return project source text.
The model `/open` resource and model-release metadata results omit indexed file bodies.
File resources and bounded search tools return only requested content.
Authorized binary image resources and semantic `query` image results provide the only intentional PNG responses.
Render, export, rollout, and migration failures expose only safe bounded summaries.
