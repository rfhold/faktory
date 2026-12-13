# Faktory

Forge Any Kind of Thing; Our Resources Yield.

Faktory stores CadQuery model source, renders GLB geometry and images, and manages shared camera views through MCP. Artifacts provides the model UI.

The server image includes the CadQuery renderer. A separate visual-renderer image produces shaded PNGs. Hosted MCP uses Faktory OAuth with Authentik for user sign-in. MCP clients request signed STL and ZIP download links.

Start with the [documentation index](docs/README.md) or the [MCP and print protocol](docs/architecture/protocol.md).
See [CONTRIBUTING.md](CONTRIBUTING.md) for validation and local Compose commands. Use the unauthenticated Compose environment only on a trusted private network.

The [project website](website/) uses Cloudflare Workers Static Assets at `faktory.rholden.dev`.
From `website/`, run `pnpm install --frozen-lockfile`, then `pnpm dev` for a local preview or `pnpm build` for a production build.
`pnpm run deploy` uses the Cloudflare CLI (`cf`) to publish the site.
