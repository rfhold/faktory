# Runtime and Recovery

## Status

The repository implements the model-dependency cutover, model-release rollout recovery, and multipart recovery rules. Preview and production stacks declare the isolated visual-renderer workload, artifact and backup buckets, database backups, and telemetry targets. Repository implementation and declarations do not prove that a production bucket, backup, collector, Authentik resource, route, pipeline run, preview deployment, or production deployment exists.

## Topology

The MVP has one Rust server replica, one bounded in-process render queue, and one isolated AMD64 visual-renderer replica. Production uses external Ceph S3, Authentik, PostgreSQL, and ingress dependencies. The server requires `FAKTORY_VISUAL_RENDERER_URL` in production. Its default visual request timeout is 70 seconds.

If model deletion reports a storage error after the catalog entry disappears, retry `model.destroy` with the same model ID and expected revision to finish cleanup. The deletion marker reserves the ID. Use a server version that understands deletion markers when recovering this bucket.

Compose substitutes single-node Garage and local PostgreSQL services. It also builds one AMD64 visual renderer and configures its internal URL. Compose sets `FAKTORY_AUTH_MODE=disabled`, publishes Faktory on `0.0.0.0:8080`, and sets `FAKTORY_PUBLIC_BASE_URL=http://172.16.1.40:8080`. The service accepts unauthenticated LAN traffic, so use it only on a trusted private network and restrict TCP 8080 with the host firewall. Garage stays on loopback. PostgreSQL and the worker have no host ports. Disabled mode bypasses OAuth redirect validation, but generated absolute URLs use the configured public base. The single server replica remains a correctness constraint. Do not scale it without designs for render leases and metadata concurrency.

Preview builds Linux AMD64 and ARM64 server images from committed conda-forge explicit locks.
It also builds the AMD64-only visual renderer and publishes full-SHA indexes for both images after image identity checks.
Release promotes those exact indexes without a rebuild. Local packaged functional tests remain separate.
The visual-renderer workload selects AMD64 nodes; native ARM64 visual-renderer behavior remains unknown and unsupported.
[`deployment-releases.md`](deployment-releases.md) owns deployment and release behavior.

## Startup Reconciliation

At startup, the server runs every ordered object-store migration to completion before repository validation or render reconciliation. [`object-store-migrations.md`](object-store-migrations.md) defines irreversible migration `0002-model-dependency-cutover`. It deletes all current product data and preserves completion ledgers. A migration failure keeps readiness false and queues no render work.

Startup reconciliation validates model graphs and skips invalid models. `GET /ready` checks production authentication dependencies, the repository degradation flag, and bucket availability. It never lists models or reads model objects. A successful probe does not certify individual models.

After migrations complete, the server accepts only v2 projects. It enumerates authoritative model metadata. Every model in `PENDING` or `RENDERING` returns to `PENDING` and enters the queue once. This rule includes an explicit same-project rerender whose desired and current-successful revisions match. A `FAILED` desired revision does not retry automatically. Operators can use render retry, or an MCP project edit can create new work. Durable compatible model-release rollout records also resume idempotently and can create new desired project revisions.

After the queued renders, startup redraws old sheets. `SHEET_STYLE` in `crates/faktory-server/src/model.rs` numbers the look of drawings and instruction sheets. A current or released revision without a complete set in that style runs through the renderer once, one model at a time. The new sheets go to `sheets/{style}/` beside the originals, and `sheets/{style}/complete.json` makes the set visible. The model's render state, geometry, and original sheets never change. A failed redraw keeps the sheets in use and runs again at the next start. Raise `SHEET_STYLE` with every change to how sheets look.

Missing desired project bundles, missing or corrupt exact releases, invalid dependency closure, and invalid metadata make the affected model unhealthy. Diagnostics remain safe. A current revision is unhealthy if it lacks its manifest, any required artifact, output summaries, or matching facts. Reconciliation must not delete objects, resolve dependencies, change locks, or advance the current-successful revision.

## Failure Handling

- Any output render failure preserves the complete last-successful manifest, output artifacts, summaries, and facts. It reports `FAILED` for the desired revision.
- Process restart may interrupt rendering; startup reconciliation retries only interrupted pending work.
- Garage unavailability prevents authoritative mutation and artifact retrieval. The server advances success only after every required artifact write.
- Visual-renderer unavailability, timeout, crash, malformed output, or saturation fails the desired project render. Restart alone does not retry a `FAILED` revision.
- An operator can call `execute` action `model.render.retry` for a failed desired revision after worker recovery. A project edit can also create new work.
- `execute` action `model.render.retry` reuses the exact desired project and model-release lock closure. It never resolves a newly published release.
- Compatible model-release rollout resumes from its durable record after interruption. It re-evaluates concurrently edited models and never overwrites a newer desired project.
- A visual-renderer crash can leave only worker-local temporary data. The read-only root and memory-backed `/tmp` make that data disposable.
- A failed primary named-view render leaves no selectable cache entry. Retry the same `query` action `view.render` after worker recovery.
- A view or revision race can leave an unreachable immutable cache object. Current identity checks prevent its return; no cache cleanup operation exists.
- A release closure failure leaves the affected desired revision unavailable for execution and preserves current-successful outputs.
- View etag conflicts are user-visible concurrency conflicts, not automatic overwrite opportunities.

## Backup and Restore Boundary

CloudNativePG declarations send gzip-compressed base backups and WAL to the backup bucket under `database`; the immediate and scheduled policy is defined in [`deployment-releases.md`](deployment-releases.md). The artifact bucket is separate and is not copied by the database backup declaration. A complete recovery therefore needs a usable database backup and the artifact bucket contents that its records reference.

OAuth signing records in PostgreSQL depend on the retained wrapping keys in the `faktory-oauth-wrapping-keys` Secret. Treat the database and every referenced key version as one recovery unit. A restored database cannot use an encrypted signing record if its wrapping-key version is absent. Follow [`oauth-wrapping-key-rotation-recovery.md`](oauth-wrapping-key-rotation-recovery.md) for staged rotation and paired recovery.

No automatic restore resource or disaster-recovery workflow is declared. Before an authorized restore, identify the target stack, verify the selected database recovery point and artifact availability through target-specific evidence, preserve the current resources, and prepare a reviewed CloudNativePG recovery declaration. Do not infer recoverability from retention settings or mock tests. Restore, bucket mutation, and destructive replacement require explicit target authorization and a rollback boundary.

## External Action Boundary

Compose startup is explicitly a local operation. It initializes development-only bucket and database state but no identity or OAuth state. The committed Compose services include the visual renderer. They set `FAKTORY_DEPLOYMENT_ENVIRONMENT=local` and omit OTLP and Pyroscope endpoints, so telemetry remains stdout-only. Production bucket creation, credential creation, Authentik configuration, OAuth registration, deployment, migration, restore, model mutation, model release, render execution, and live verification each require separate target-specific authorization. Repository documentation and manifests grant no authority to perform those external actions.
