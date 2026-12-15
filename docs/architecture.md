# `adjutant-kit` Architecture Specification

## 1. Purpose & Public Boundary

`adjutant-kit` provides a shared, strictly domain-agnostic foundation for companion applications that capture live network/device traffic, manage local account state, run local or remote compute jobs (CPU, GPU, or hybrid), and coordinate autonomous control planes.

Because this repository is **public and MIT-licensed**, every crate, trait, configuration schema, test fixture, and protocol type in `adjutant-kit` must remain 100% free of downstream application names, target hosts, private keys, or domain-specific mechanics. Downstream plugins supply domain identifiers (`PluginId`), endpoints, decoders, and compute kernels through typed traits and Cargo features.

---

## 2. Crate Architecture (7 Core Crates + Umbrella Facade)

| Wave | Crate | Scope & Layering |
| --- | --- | --- |
| Wave 1 | `adjkit-core` | **Pure / sync / HTTP-free.** `AppIdentity`, `PluginId`, `AccountId`, `SourceIdentity`, `ExecutionTarget`, `BuildInfo`, scoped `SettingDescriptor` registry, cross-platform `data_dir` bootstrap & atomic I/O, `AccountStore`, `RedactionPolicy` & fail-closed privacy scanner. |
| Wave 1 | `adjkit-obs` | **Observability & diagnostics.** Unified `tracing` setup with mandatory redacting writer, daily JSON log rotation, age/size retention sweep, fail-closed in-memory diagnostics zip builder, and opt-out anonymized telemetry spooler/uploader. |
| Wave 2 | `adjkit-net` | **Capture & transport.** `SourceIdentity`-tagged exchange bus, hardened `hudsucker` MITM proxy core, CA certificate store, PAC host registry, OS proxy guard, ADB/emulator discovery & auto/pinned attach watchers, per-instance listener attribution, and scrubbed JSONL session recorder. |
| Wave 3 | `adjkit-server` | **Local companion backend.** `axum 0.8` HTTP/SSE host, plugin router composition, `same_origin_api` localhost guard, SSE broadcast bus, embedded SPA asset helper, and split-version Ed25519 self-updater. |
| Wave 3 | `adjkit-remote` | **Hosted multi-app server.** Namespaced `/v1/apps/{app_id}/...` service providing downloads, signed manifests & data packs, rate-limited telemetry ingestion, and opt-in token/quota-gated remote compute offload. |
| Wave 4 | `adjkit-compute` | **Compute scheduling & offload.** Process-wide `ComputeCoordinator` (shared `rayon` CPU budget + leased/evictable `wgpu` device), transport-agnostic `ComputeExecutor` (`LocalCpu`, `LocalGpu`, `LocalHybrid`, `Remote`), and unified plain-language `JobEvent` / `JobProgress` streaming. |
| Wave 4 | `adjkit-control` | **Autonomous control plane.** Generic instance registry, execution lanes, idempotent commands/runs, source-to-instance fencing generation checks, and redacted evidence bundles. |
| Umbrella | `adjutant-kit` | Feature-gated facade re-exporting enabled `adjkit-*` crates behind clean feature flags. |

---

## 3. Plugin & Packaging Model

### Compiled-in Feature Plugins & Thin vs. Fat Clients
Because Rust does not provide a stable ABI for dynamically loaded `cdylib` plugins sharing async runtimes and GPU contexts, plugins are composed at compile time via additive Cargo features:

- **Plugin selection**: `plugin-<name>` gates routes, UI views, protocol DTOs, and account/capture adapters for a given downstream plugin.
- **Local compute separation**: `plugin-<name>-local-compute` (and workspace-wide `gpu`, `live-proxy`, `ui-embed`, `updater`, `telemetry`) enables heavy simulation/solver engines and `wgpu` kernels. Thin client builds omit `*-local-compute` and delegate compute jobs over `Remote` RPC while keeping binary size small and licensing clean.
- **Host composition**: Individual binaries enable a single plugin and keep root `/` aliasing for backwards compatibility. Combined multi-plugin binaries run in a **single process on a single HTTP port** with namespaced plugin routes (`/api/plugins/<plugin_id>/*`) alongside shared system routes (`/api/system/*`), routed over a single host-matched MITM proxy plus per-device Android listeners.

---

## 4. Split-Version Updater & Data Packs

Release manifests served by `adjkit-remote` and verified via Ed25519 signatures in `adjkit-server` separate core host versioning from per-plugin and data-pack versioning:

```json
{
  "schema_version": 1,
  "core_version": "0.1.0",
  "plugins": {
    "example-plugin": {
      "version": "0.1.0",
      "data_packs": {
        "default": { "version": "100", "sha256": "...", "url": "..." }
      }
    }
  }
}
```

- **Gating rule**:
  - A change to `core_version` **always** triggers a client update prompt/flow.
  - A change to a plugin's `version` triggers an update **only if that plugin is compiled/enabled** in the running client; updates to disabled plugins are ignored.
  - Data packs update independently per active plugin/region using atomic swap + snapshot pruning.

---

## 5. Scoped Settings & Account Management

### Self-Describing Settings (`adjkit-core::settings`)
Every setting is described once via `SettingDescriptor`:
- **Scope**: `SettingScope::Global` (owned by kit core, readable by all plugins via `GlobalSettingsView`) or `SettingScope::Plugin(PluginId)` (owned by a specific plugin).
- **Tier**: `SettingTier::Basic` or `SettingTier::Advanced`.
- **Clarity guarantee**: Every descriptor carries a human-readable `label`, a concise one-line `summary`, and a detailed `explanation` that demystifies technical jargon and trade-offs. `SettingsRegistry` enforces non-empty `explanation` strings on all `Advanced` settings.
- **Transport independence**: UIs (web SPAs, future desktop GUIs, and CLIs) can render settings dynamically from the serialized descriptor list without duplicating help copy or bounds validation.

### Multi-Account Registry (`adjkit-core::accounts`)
`AccountStore` manages multiple `AccountProfile` entries across plugins under `<data_dir>/accounts/registry.json`, isolating per-account mutable state under `<data_dir>/plugins/<plugin_id>/accounts/<account_id>`. External account keys are hashed via SHA-256 (`hash_external_account_key`) before appearing in diagnostics or directory names.

---

## 6. Observability & Privacy Guarantees

1. **Redaction-first `RedactionPolicy` (`adjkit-core::redact`)**:
   - Built-in defaults scrub `Authorization`, `Bearer <token>`, `Cookie:`, `Set-Cookie:`, sensitive query parameters, and OS home-directory paths (`/home/<user>`, `/Users/<user>`, `C:\Users\<user>` -> `<HOME>`), plus extensible per-plugin `deny_substrings`, `deny_key_parts`, and exact runtime secret literals.
   - `scan_for_violations` operates **fail-closed** on raw bytes and parsed JSON trees.
2. **Unified `tracing` pipeline (`adjkit-obs::logging`)**:
   - Every log line written to stderr or daily rolling JSON files (`<data_dir>/logs/<prefix>.YYYY-MM-DD`) passes through `RedactingMakeWriter`.
   - Startup retention sweeps delete files older than `retention_days` (default `7`) and enforce `max_total_bytes` (default `50 MiB`).
3. **Fail-closed Diagnostics Zip & Opt-out Telemetry (`adjkit-obs`)**:
   - `DiagnosticsBuilder` assembles deflate-compressed zip archives in memory and scans every entry via `RedactionPolicy::scan_for_violations`; any violation aborts bundle creation with `PrivacyViolation`.
   - `TelemetrySpool` validates every `TelemetryEvent` against size limits and `RedactionPolicy` before appending to `<data_dir>/telemetry/spool.jsonl`. `TelemetryUploader` (behind `telemetry-http`) strictly honors opt-out settings.

---

## 7. Capture & Source Identity (Wave 2 — `adjkit-net`)

`adjkit-net` unifies capture across desktop proxies and mobile/emulator attachments into a single **`SourceIdentity`-tagged exchange envelope stream**:

- **Desktop MITM & PAC**: Hardened `hudsucker` CONNECT/PAC proxy with per-install CA store (`CertStore`), allowlisted `PacHostRegistry`, and cross-platform OS proxy cleanup guard (`SystemProxyGuard`).
- **Android / Emulator Attribution**: Hardened ADB discovery and auto/pinned attach watchers bind dedicated local listener ports per device/emulator instance so traffic from concurrent instances running the same target application is deterministically attributed via `SourceIdentity { source_kind, listener_id, plugin_id, device_id, account_key, fencing_generation, sequence }` *before* higher-level parsing.
- **Session Recording**: Scrubbed JSONL exchange recorder for deterministic offline replay and bug reproduction.

---

## 8. Local & Remote Backend + Unified GUI Seam (Wave 3 — `adjkit-server` & `adjkit-remote`)

- **Standardized Stack**: `axum 0.8`, `tokio`, `clap 4` derive for CLI flags, `reqwest 0.12` (rustls), and `same_origin_api` middleware (rejecting cross-origin `/api/*` writes without wildcard CORS, with explicit dev-origin opt-in).
- **Transport-Agnostic Seam**: Backends expose typed `Command` / `Snapshot` / `JobEvent` streams over local HTTP + SSE. Existing Svelte 5 SPAs remain independent in early waves, while this clean seam allows a unified desktop GUI shell (such as Tauri + Svelte 5) to replace standalone per-app web pages later without re-architecting the Rust core.
- **Multi-App Remote Service (`adjkit-remote`)**: Namespaced `/v1/apps/{app_id}/...` endpoints serve public IP-rate-limited downloads, signed manifests/data packs, and telemetry ingestion, while compute offload endpoints (`/v1/apps/{app_id}/compute/...`) are opt-in and protected by bearer tokens plus per-client concurrency and wall-clock quotas.

---

## 9. Compute Scheduling, Offload & Control Plane (Wave 4 — `adjkit-compute` & `adjkit-control`)

### Shared Local Compute Scheduling (`ComputeCoordinator`)
When multiple compute-capable plugins coexist in one process, global `OnceLock` thread pools and GPU singletons would contend for cores and VRAM. `ComputeCoordinator` manages:
- A shared `rayon` CPU worker budget.
- An exclusively leased or evictable `wgpu` GPU adapter/device registry supporting `ExecutionTarget::LocalCpu`, `LocalGpu { device_index }`, `LocalHybrid { cpu, gpu_count }`, and `Remote { endpoint_id }`.

### Thin-Client Remote Offload (`ComputeExecutor`)
Requesters submit only compact typed job inputs plus `(plugin_id, protocol_version, game_data_version)`. The remote server owns and caches authoritative master-data snapshots and returns structured `IncompatibleVersion` or `MissingGameData` errors on mismatch so clients can prompt for updates or fall back to local execution when compiled in.

### Plain-Language Unified Job Streaming
All local and remote compute jobs emit one lifecycle over SSE / RPC:

`queued` → `started` → throttled `progress` → `finished` | `stopped` | `cancelled` | `failed`

Each `JobProgress` sample carries plain-language UI fields (`stage_label`, `status_summary`, optional `progress_fraction`, optional `eta_ms`, active `execution_target`, `best_result_summary`) alongside optional structured `advanced_metrics` where each metric carries a label, formatted value, and human-readable tooltip explanation.

### Autonomous Control Plane (`adjkit-control`)
Provides reusable instance management, serialized command/action lanes, idempotency receipts, monotonic source-to-instance fencing checks, and structured evidence bundle generation for autonomous workflows.

---

## 10. Four-Wave Rollout & Mainline Consumption

1. **Wave 1 (`adjkit-core` + `adjkit-obs`)**: Foundation identities, settings, data dir, account registry, redaction, unified logging, diagnostics, telemetry.
2. **Wave 2 (`adjkit-net`)**: Unified capture bus, hardened `hudsucker` proxy, CA/PAC/proxy guards, hardened ADB multi-instance listeners, JSONL recorder.
3. **Wave 3 (`adjkit-server` + `adjkit-remote`)**: `axum` host, router composition, split-version Ed25519 updater, multi-app remote collector/distributor.
4. **Wave 4 (`adjkit-compute` + `adjkit-control`)**: `ComputeCoordinator`, local/remote `ComputeExecutor`, unified `JobEvent` streaming, autonomous control-plane primitives.

Downstream workspaces track `branch = "main"` via Git dependencies in `Cargo.toml` and use gitignored local `[patch]` entries in `.cargo/config.toml` when co-developing against a local checkout of `adjutant-kit`.
