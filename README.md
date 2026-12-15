# adjutant-kit

A modular, MIT-licensed Rust toolkit for building local and remote companion app backends, capture/proxy pipelines, privacy-first observability, CPU/GPU compute scheduling and offload, and autonomous control planes.

## Crate Map

| Crate | Status | Responsibility |
| --- | --- | --- |
| `adjkit-core` | Wave 1 (Implemented) | Identity types, build provenance, scoped `SettingDescriptor` registry, cross-platform `data_dir` bootstrap & atomic I/O, `AccountStore`, and privacy redaction |
| `adjkit-obs` | Wave 1 (Implemented) | Redacting `tracing` logging pipeline with daily JSON rotation & retention sweep, fail-closed diagnostics zip builder, and opt-out telemetry spooler/uploader |
| `adjkit-net` | Wave 2 (Planned) | `SourceIdentity`-tagged exchange bus, MITM capture proxy, CA store, PAC registry, OS proxy guard, ADB/emulator attach watchers, JSONL recorder |
| `adjkit-server` | Wave 3 (Planned) | Local `axum` HTTP/SSE host, plugin router composition, same-origin guard, embedded SPA assets, split-version Ed25519 self-updater |
| `adjkit-remote` | Wave 3 (Planned) | Hosted multi-app server for downloads, signed manifests/data packs, rate-limited telemetry ingest, and token/quota-gated compute RPC |
| `adjkit-compute` | Wave 4 (Planned) | Process-wide `ComputeCoordinator` (shared CPU + leased GPU) and local/remote `ComputeExecutor` RPC with unified `JobEvent` streaming |
| `adjkit-control` | Wave 4 (Planned) | Generic autonomous control-plane primitives (instances, lanes, commands/runs, source fencing, evidence bundles) |
| `adjutant-kit` | Wave 1 (Implemented) | Feature-gated umbrella facade re-exporting enabled `adjkit-*` crates |

See [docs/architecture.md](docs/architecture.md) for the complete architecture specification and rollout roadmap.

## Consuming Downstream (Mainline + Local Checkout Override)

Downstream workspaces should depend on `main` via Git so isolated release builds, clean CI clones, and Docker containers work without sibling directory assumptions:

```toml
[dependencies]
adjkit-core = { git = "https://github.com/siddiqua1/adjutant-kit.git", branch = "main" }
adjkit-obs = { git = "https://github.com/siddiqua1/adjutant-kit.git", branch = "main" }
```

When iterating across local checkouts on your workstation, add a gitignored `.cargo/config.toml` (or `.cargo/config.local.toml`) patch in the downstream repo so Cargo compiles directly against your local working tree:

```toml
[patch."https://github.com/siddiqua1/adjutant-kit.git"]
adjkit-core = { path = "../adjutant-kit/crates/adjkit-core" }
adjkit-obs = { path = "../adjutant-kit/crates/adjkit-obs" }
adjutant-kit = { path = "../adjutant-kit/crates/adjutant-kit" }
```

## Verification

Run the full local check gate before committing:

```bash
./scripts/check.sh
```
